//! Packets of the mirroring video connection: a 128-byte little-endian header and its payload.
//!
//! `[0..4]` payload size, `[4]` type, `[5]` 0x10 on keyframes, `[6..8]` subtype, `[8..16]` time
//! to show the frame, then the picture size on codec packets. Frames are H.264 NAL units with
//! 4-byte lengths, sealed with ChaCha20-Poly1305: the frame number is the nonce, the header the
//! additional data. The codec packet (avcC record) and heartbeats travel in the clear.

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};

pub(crate) const HEADER: usize = 128;
pub(crate) const TAG: usize = 16;
pub(crate) const FRAME: u8 = 0;
pub(crate) const CODEC: u8 = 1;
pub(crate) const HEARTBEAT: u8 = 2;

const SLICE_IDR: u8 = 5;
const SPS: u8 = 7;
const PPS: u8 = 8;

/// An access unit ready for the receiver.
pub(crate) struct Picture {
    /// Slices with 4-byte lengths: no parameter sets, delimiters, SEI or filler.
    pub payload: Vec<u8>,
    pub keyframe: bool,
    pub parameters: Option<Parameters>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Parameters {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

/// NAL units of an Annex B buffer, without start codes.
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &(_, begin))| {
            let end = starts.get(n + 1).map_or(data.len(), |&(next, _)| next);
            let mut unit = &data[begin..end];
            // Zero bytes before the next start code are not part of the unit.
            while let [rest @ .., 0] = unit {
                unit = rest;
            }
            unit
        })
        .filter(|unit| !unit.is_empty())
        .collect()
}

impl Picture {
    pub fn from_annexb(access_unit: &[u8]) -> Option<Self> {
        let (mut payload, mut keyframe) = (Vec::with_capacity(access_unit.len() + 16), false);
        let (mut sps, mut pps) = (None, None);
        for unit in nal_units(access_unit) {
            match unit[0] & 0x1F {
                SPS => sps = sps.or(Some(unit)),
                PPS => pps = pps.or(Some(unit)),
                kind @ 1..=SLICE_IDR => {
                    keyframe |= kind == SLICE_IDR;
                    payload.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                    payload.extend_from_slice(unit);
                }
                _ => {}
            }
        }
        (!payload.is_empty()).then(|| Self {
            payload,
            keyframe,
            parameters: sps.zip(pps).map(|(sps, pps)| Parameters {
                sps: sps.to_vec(),
                pps: pps.to_vec(),
            }),
        })
    }
}

/// Reads an SPS bit by bit, skipping emulation prevention bytes.
struct Bits {
    data: Vec<u8>,
    at: usize,
}

impl Bits {
    fn new(unit: &[u8]) -> Self {
        let (mut data, mut zeros) = (Vec::with_capacity(unit.len()), 0);
        for &byte in unit {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            data.push(byte);
        }
        Self { data, at: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = self.data.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0, |acc, _| Some((acc << 1) | self.bit()?))
    }

    fn unsigned(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1) as u32 + self.bits(zeros)?)
    }

    fn signed(&mut self) -> Option<i32> {
        let code = i64::from(self.unsigned()?);
        Some(if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        } as i32)
    }
}

impl Parameters {
    /// Picture size from the SPS (ITU-T H.264, 7.3.2.1.1).
    pub fn size(&self) -> Option<(u32, u32)> {
        let mut bits = Bits::new(self.sps.get(1..)?);
        let profile = bits.bits(8)?;
        bits.bits(16)?;
        bits.unsigned()?; // seq_parameter_set_id
        let mut chroma = 1;
        if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
            chroma = bits.unsigned()?;
            if chroma == 3 {
                bits.bit()?;
            }
            bits.unsigned()?;
            bits.unsigned()?;
            bits.bit()?;
            if bits.bit()? == 1 {
                for list in 0..if chroma == 3 { 12 } else { 8 } {
                    if bits.bit()? == 1 {
                        let (mut last, mut next) = (8i32, 8i32);
                        for _ in 0..if list < 6 { 16 } else { 64 } {
                            if next != 0 {
                                next = last.wrapping_add(bits.signed()?).rem_euclid(256);
                            }
                            if next != 0 {
                                last = next;
                            }
                        }
                    }
                }
            }
        }
        bits.unsigned()?;
        match bits.unsigned()? {
            0 => {
                bits.unsigned()?;
            }
            1 => {
                bits.bit()?;
                bits.signed()?;
                bits.signed()?;
                for _ in 0..bits.unsigned()?.min(255) {
                    bits.signed()?;
                }
            }
            _ => {}
        }
        bits.unsigned()?;
        bits.bit()?;
        let width = bits.unsigned()?.checked_add(1)?.checked_mul(16)?;
        let map_units = bits.unsigned()?.checked_add(1)?;
        let fields = 2 - bits.bit()?;
        let height = map_units.checked_mul(16 * fields)?;
        if fields == 2 {
            bits.bit()?;
        }
        bits.bit()?;
        if bits.bit()? == 0 {
            return Some((width, height));
        }
        let unit_x = if chroma == 1 || chroma == 2 { 2 } else { 1 };
        let unit_y = if chroma == 1 { 2 } else { 1 } * fields;
        let across = bits.unsigned()?.checked_add(bits.unsigned()?)?;
        let down = bits.unsigned()?.checked_add(bits.unsigned()?)?;
        Some((
            width.checked_sub(across.checked_mul(unit_x)?)?,
            height.checked_sub(down.checked_mul(unit_y)?)?,
        ))
    }

    /// AVCDecoderConfigurationRecord with 4-byte NAL lengths. The last four bytes are the ones
    /// AirPlay TVs were seen to accept, in place of the High profile extension.
    fn record(&self) -> Option<Vec<u8>> {
        let profile = self.sps.get(1..4)?;
        let mut out = vec![1];
        out.extend_from_slice(profile);
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&u16::try_from(self.sps.len()).ok()?.to_be_bytes());
        out.extend_from_slice(&self.sps);
        out.push(1);
        out.extend_from_slice(&u16::try_from(self.pps.len()).ok()?.to_be_bytes());
        out.extend_from_slice(&self.pps);
        out.extend_from_slice(&[2, 0, 0, 0]);
        Some(out)
    }

    /// Codec packet; `time` must be the one of the keyframe that follows.
    pub fn packet(&self, time: u64) -> Option<Vec<u8>> {
        let record = self.record()?;
        let (width, height) = self.size()?;
        let mut out = header(CODEC, record.len(), time).to_vec();
        out[6..8].copy_from_slice(&[0x16, 0x01]);
        for at in [16, 40, 56] {
            out[at..at + 4].copy_from_slice(&(width as f32).to_le_bytes());
            out[at + 4..at + 8].copy_from_slice(&(height as f32).to_le_bytes());
        }
        out.extend_from_slice(&record);
        Some(out)
    }
}

fn header(kind: u8, size: usize, time: u64) -> [u8; HEADER] {
    let mut out = [0u8; HEADER];
    out[..4].copy_from_slice(&(size as u32).to_le_bytes());
    out[4] = kind;
    out[8..16].copy_from_slice(&time.to_le_bytes());
    out
}

pub(crate) fn heartbeat() -> [u8; HEADER] {
    let mut out = header(HEARTBEAT, 0, 0);
    out[6] = 0x1E;
    out
}

pub(crate) fn nonce(counter: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..].copy_from_slice(&counter.to_le_bytes());
    Nonce::assume_unique_for_key(bytes)
}

/// Seals frames in the order they are sent.
pub(crate) struct Sealer {
    key: LessSafeKey,
    frames: u64,
}

impl Sealer {
    pub fn new(key: &[u8; 32]) -> Option<Self> {
        Some(Self {
            key: LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).ok()?),
            frames: 0,
        })
    }

    /// `timeline`: name of the clock `time` is on, 0 for the session clock.
    pub fn packet(&mut self, picture: &Picture, time: u64, timeline: u64) -> Option<Vec<u8>> {
        let mut head = header(FRAME, picture.payload.len() + TAG, time);
        head[5] = if picture.keyframe { 0x10 } else { 0 };
        head[40..48].copy_from_slice(&timeline.to_le_bytes());
        let mut out = Vec::with_capacity(HEADER + picture.payload.len() + TAG);
        out.extend_from_slice(&head);
        out.extend_from_slice(&picture.payload);
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce(self.frames), Aad::from(head), &mut out[HEADER..])
            .ok()?;
        out.extend_from_slice(tag.as_ref());
        self.frames += 1;
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_slices_and_finds_the_parameters() {
        let unit = [
            0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 1, 0x68, 4, 0, 0, 1, 0x06, 5,
            0, 0, 1, 0x65, 9, 8, 0, 0, 0, 1, 0x65, 7,
        ];
        let picture = Picture::from_annexb(&unit).unwrap();
        assert!(picture.keyframe);
        assert_eq!(
            picture.payload,
            [0, 0, 0, 3, 0x65, 9, 8, 0, 0, 0, 2, 0x65, 7]
        );
        let parameters = picture.parameters.unwrap();
        assert_eq!(parameters.sps, [0x67, 1, 2, 3]);
        assert_eq!(parameters.pps, [0x68, 4]);
        assert!(Picture::from_annexb(&[0, 0, 1, 0x09, 0xF0]).is_none());
        assert!(Picture::from_annexb(&[]).is_none());
    }

    /// SPS written by x264 (through FFmpeg) for pictures of a known size.
    #[test]
    fn reads_the_picture_size() {
        for (hex, size) in [
            (
                "67640028acb403c0113f2e0220000003002000000641e30654",
                (1920, 1080),
            ),
            (
                "6742c01fd9005005bb011000000300100000030320f1832480",
                (1280, 720),
            ),
        ] {
            let sps: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            for length in 0..sps.len() {
                let _ = Parameters {
                    sps: sps[..length].to_vec(),
                    pps: vec![0x68],
                }
                .packet(0);
            }
            let parameters = Parameters {
                sps,
                pps: vec![0x68, 1],
            };
            assert_eq!(parameters.size(), Some(size));
            let packet = parameters.packet(77).unwrap();
            assert_eq!(packet[4], CODEC);
            assert_eq!(packet[16..20], (size.0 as f32).to_le_bytes());
            assert_eq!(packet[8..16], 77u64.to_le_bytes());
        }
    }
}
