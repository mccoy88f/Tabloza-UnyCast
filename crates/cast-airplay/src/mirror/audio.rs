//! Sound of a mirroring session. The host pushes AAC; AirPlay screen audio is ALAC at 44.1 kHz,
//! 352 samples per RTP packet, sealed with ChaCha20-Poly1305. AAC frames are decoded, resampled
//! and written as uncompressed ALAC. Once a second a sync packet tells the receiver when a sample
//! must be heard, on the same clock as the pictures.

use super::clock;
use super::video::nonce;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, UnboundKey};
use std::collections::VecDeque;
use symphonia_codec_aac::AacDecoder;
use symphonia_core::audio::layouts::{CHANNEL_LAYOUT_MONO, CHANNEL_LAYOUT_STEREO};
use symphonia_core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::packet::PacketRef;
use symphonia_core::units::{Duration, Timestamp};

pub(crate) const RATE: u32 = 44_100;
pub(crate) const SAMPLES: usize = 352;
const SECOND: i64 = 1_000_000_000;

/// Distance from the clock at which the stream starts and stops being stretched, is filled or
/// cut, and is placed again from scratch.
const NUDGE_FROM: i64 = 3_000_000;
const NUDGE_UNTIL: i64 = 1_000_000;
const JUMP: i64 = 30_000_000;
const RESTART: i64 = 200_000_000;
const NUDGE: f64 = 0.001;

/// Packets kept for the receiver's resend requests, about two seconds.
const HISTORY: usize = 256;

type Sample = [f32; 2];

fn samples_to_ns(samples: u64) -> i64 {
    (i128::from(samples) * i128::from(SECOND) / i128::from(RATE)) as i64
}

/// Whole samples in a duration.
pub(crate) fn samples_in(duration: std::time::Duration) -> u32 {
    (duration.as_nanos() * u128::from(RATE) / 1_000_000_000) as u32
}

/// Decodes AAC-LC frames with their ADTS header.
struct Decoder {
    inner: AacDecoder,
    rate: u32,
    channels: usize,
    interleaved: Vec<f32>,
}

fn adts_format(frame: &[u8]) -> Option<(u32, usize)> {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    if frame.len() < 9 || frame[0] != 0xFF || frame[1] & 0xF6 != 0xF0 {
        return None;
    }
    let rate = *RATES.get(usize::from(frame[2] >> 2 & 0x0F))?;
    Some((rate, usize::from((frame[2] & 1) << 2 | frame[3] >> 6)))
}

impl Decoder {
    fn new(rate: u32, channels: usize) -> Option<Self> {
        let layout = match channels {
            1 => CHANNEL_LAYOUT_MONO,
            2 => CHANNEL_LAYOUT_STEREO,
            _ => return None,
        };
        let mut parameters = AudioCodecParameters::new();
        parameters
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(rate)
            .with_channels(layout);
        Some(Self {
            inner: AacDecoder::try_new(&parameters, &AudioDecoderOptions::default()).ok()?,
            rate,
            channels,
            interleaved: Vec::new(),
        })
    }

    /// Samples of one frame; silence when it cannot be decoded, so that time goes on.
    fn decode(&mut self, frame: &[u8]) -> Vec<Sample> {
        let header = if frame[1] & 1 == 1 { 7 } else { 9 };
        let packet = PacketRef::new(0, Timestamp::new(0), Duration::new(1024), &frame[header..]);
        match self.inner.decode_ref(&packet) {
            Ok(buffer) => buffer.copy_to_vec_interleaved(&mut self.interleaved),
            Err(_) => return vec![[0.0; 2]; 1024],
        }
        self.interleaved
            .chunks_exact(self.channels)
            .map(|frame| [frame[0], frame[self.channels - 1]])
            .collect()
    }
}

const TAPS: usize = 32;
const PHASES: usize = 256;

/// Windowed-sinc resampler to 44.1 kHz whose speed can be nudged to stay on the clock.
struct Resampler {
    kernel: Vec<[f32; TAPS]>,
    step: f64,
    history: Vec<Sample>,
    /// Position of the next output sample in `history`.
    position: f64,
}

impl Resampler {
    fn new(rate: u32) -> Self {
        let cutoff = (f64::from(RATE) / f64::from(rate)).min(1.0) * 0.95;
        let half = TAPS as f64 / 2.0;
        let kernel = (0..=PHASES)
            .map(|phase| {
                let offset = phase as f64 / PHASES as f64;
                let mut taps = [0f64; TAPS];
                for (n, tap) in taps.iter_mut().enumerate() {
                    let x = n as f64 - (half - 1.0) - offset;
                    let angle = std::f64::consts::PI * x * cutoff;
                    let sinc = if angle.abs() < 1e-9 {
                        1.0
                    } else {
                        angle.sin() / angle
                    };
                    let window = (std::f64::consts::PI * x / (2.0 * half))
                        .cos()
                        .max(0.0)
                        .powi(2);
                    *tap = sinc * window;
                }
                let sum: f64 = taps.iter().sum();
                taps.map(|tap| (tap / sum) as f32)
            })
            .collect();
        Self {
            kernel,
            step: f64::from(rate) / f64::from(RATE),
            history: vec![[0.0; 2]; TAPS / 2 - 1],
            position: (TAPS / 2 - 1) as f64,
        }
    }

    fn process(&mut self, input: &[Sample], speed: f64) -> Vec<Sample> {
        self.history.extend_from_slice(input);
        let step = self.step * speed;
        let mut out = Vec::with_capacity((input.len() as f64 / step) as usize + 2);
        while self.position as usize + TAPS / 2 < self.history.len() {
            let base = self.position as usize;
            let phase = (self.position - base as f64) * PHASES as f64;
            let index = (phase as usize).min(PHASES - 1);
            let blend = (phase - index as f64) as f32;
            let (low, high) = (&self.kernel[index], &self.kernel[index + 1]);
            let mut sum = [0f32; 2];
            for (n, sample) in self.history[base + 1 - TAPS / 2..][..TAPS]
                .iter()
                .enumerate()
            {
                let weight = low[n] + (high[n] - low[n]) * blend;
                sum[0] += sample[0] * weight;
                sum[1] += sample[1] * weight;
            }
            out.push(sum);
            self.position += step;
        }
        let used = (self.position as usize + 1).saturating_sub(TAPS / 2);
        self.history.drain(..used);
        self.position -= used as f64;
        out
    }
}

/// ALAC frame in its uncompressed form: a 23-bit header for a stereo pair, the 16-bit samples,
/// the 3-bit end tag, padding.
fn alac_frame(samples: &[Sample]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 4 + 4);
    // Element tag 1 (stereo), instance 0, no size, no shift, escape bit; the last bit of the
    // third byte already belongs to the samples.
    out.extend_from_slice(&[0x20, 0x00, 0x02]);
    let mut push = |value: u16| {
        let last = out.len() - 1;
        out[last] |= (value >> 15) as u8;
        out.push((value >> 7) as u8);
        out.push((value << 1) as u8);
    };
    for sample in samples {
        for channel in sample {
            push((channel.clamp(-1.0, 1.0) * 32767.0).round() as i16 as u16);
        }
    }
    // End tag 111: one bit in the current byte, two in the next.
    let last = out.len() - 1;
    out[last] |= 1;
    out.push(0xC0);
    out
}

/// Where the stream stands against the session clock.
struct Line {
    /// Session time of sample 0.
    start: i64,
    /// Samples produced so far.
    produced: u64,
    nudging: bool,
    /// Samples still to drop to get back on the clock.
    excess: usize,
}

/// What `Sound` wants sent: packets to the data port, syncs to the control port.
#[derive(Default)]
pub(crate) struct Outgoing {
    pub sync: Option<Sync>,
    pub packets: Vec<Vec<u8>>,
}

/// When a sample is heard: `heard` at `time` of the session clock, while `sent` is on its way.
pub(crate) struct Sync {
    first: bool,
    heard: u32,
    sent: u32,
    time: u64,
}

impl Sync {
    pub fn packet(&self, timeline: &clock::Timeline) -> Vec<u8> {
        let on_receiver_clock = timeline.id() != 0;
        let mut out = vec![if self.first { 0x90 } else { 0x80 }];
        out.extend_from_slice(&[if on_receiver_clock { 0xD7 } else { 0xD4 }, 0, 4]);
        out.extend_from_slice(&self.heard.to_be_bytes());
        if on_receiver_clock {
            // Nanoseconds of the receiver's clock and its name.
            out.extend_from_slice(&timeline.at(self.time).to_be_bytes());
            out.extend_from_slice(&self.heard.to_be_bytes());
            out.extend_from_slice(&timeline.id().to_be_bytes());
        } else {
            out.extend_from_slice(&clock::ntp(self.time).to_be_bytes());
            out.extend_from_slice(&self.sent.to_be_bytes());
        }
        out
    }
}

pub(crate) struct Sound {
    key: LessSafeKey,
    /// Samples between capture and playback.
    gap: u32,
    decoder: Option<Decoder>,
    resampler: Resampler,
    line: Option<Line>,
    pending: Vec<Sample>,
    /// Number of the next packet.
    index: u64,
    last_sync: Option<u64>,
    restarted: bool,
    history: VecDeque<Vec<u8>>,
}

impl Sound {
    pub fn new(key: &[u8; 32], gap: u32) -> Option<Self> {
        Some(Self {
            key: LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).ok()?),
            gap,
            decoder: None,
            resampler: Resampler::new(RATE),
            line: None,
            pending: Vec::new(),
            index: 0,
            last_sync: None,
            restarted: true,
            history: VecDeque::with_capacity(HISTORY),
        })
    }

    /// One AAC frame captured at `captured` on the session clock.
    pub fn push(&mut self, frame: &[u8], captured: u64) -> Outgoing {
        let Some((rate, channels)) = adts_format(frame) else {
            return Outgoing::default();
        };
        if self
            .decoder
            .as_ref()
            .is_none_or(|d| (d.rate, d.channels) != (rate, channels))
        {
            let Some(decoder) = Decoder::new(rate, channels) else {
                return Outgoing::default();
            };
            self.decoder = Some(decoder);
            self.resampler = Resampler::new(rate);
        }
        let Some(decoder) = self.decoder.as_mut() else {
            return Outgoing::default();
        };
        let input = decoder.decode(frame);
        self.place(&input, captured as i64);
        self.packets()
    }

    /// Resample a block and keep the stream on the clock.
    fn place(&mut self, input: &[Sample], captured: i64) {
        let line = self.line.get_or_insert(Line {
            start: captured,
            produced: 0,
            nudging: false,
            excess: 0,
        });
        // Positive: the stream is behind the clock and needs more samples.
        let error = captured - line.start - samples_to_ns(line.produced);
        let (mut fill, mut speed) = (0, 1.0);
        if error.abs() > RESTART {
            line.start += error;
            line.nudging = false;
            line.excess = 0;
            self.restarted = true;
        } else if line.excess > 0 {
            // Still dropping what a jump asked for.
        } else if error.abs() >= JUMP {
            let samples = (error.abs() * i64::from(RATE) / SECOND) as usize;
            if error > 0 {
                fill = samples;
            } else {
                line.excess = samples;
            }
        } else {
            line.nudging = error.abs()
                > if line.nudging {
                    NUDGE_UNTIL
                } else {
                    NUDGE_FROM
                };
            if line.nudging {
                speed = if error > 0 { 1.0 - NUDGE } else { 1.0 + NUDGE };
            }
        }
        let output = self.resampler.process(input, speed);
        let cut = line.excess.min(output.len());
        line.excess -= cut;
        let before = self.pending.len();
        self.pending.resize(before + fill, [0.0; 2]);
        self.pending.extend_from_slice(&output[cut..]);
        line.produced += (self.pending.len() - before) as u64;
    }

    fn packets(&mut self) -> Outgoing {
        let mut outgoing = Outgoing::default();
        let whole = self.pending.len() / SAMPLES * SAMPLES;
        if whole == 0 {
            return outgoing;
        }
        let first = self.index * SAMPLES as u64;
        if self.restarted
            || self
                .last_sync
                .is_none_or(|at| first - at >= u64::from(RATE))
        {
            outgoing.sync = self.sync(first);
            self.last_sync = Some(first);
        }
        let ready: Vec<Sample> = self.pending.drain(..whole).collect();
        for block in ready.chunks_exact(SAMPLES) {
            let Some(packet) = self.packet(block) else {
                break;
            };
            if self.history.len() == HISTORY {
                self.history.pop_front();
            }
            self.history.push_back(packet.clone());
            outgoing.packets.push(packet);
        }
        outgoing
    }

    /// Sample `rtp` is captured at its place on the line and heard `gap` samples later.
    fn sync(&self, rtp: u64) -> Option<Sync> {
        let time = self.line.as_ref()?.start + samples_to_ns(rtp);
        Some(Sync {
            first: self.restarted,
            heard: (rtp as u32).wrapping_sub(self.gap),
            sent: rtp as u32,
            time: u64::try_from(time).ok()?,
        })
    }

    fn packet(&mut self, samples: &[Sample]) -> Option<Vec<u8>> {
        let mut out = vec![0x80, if self.restarted { 0xE0 } else { 0x60 }];
        self.restarted = false;
        out.extend_from_slice(&(self.index as u16).to_be_bytes());
        out.extend_from_slice(&((self.index * SAMPLES as u64) as u32).to_be_bytes());
        out.extend_from_slice(&[0; 4]);
        let mut payload = alac_frame(samples);
        let additional: [u8; 8] = out[4..12].try_into().ok()?;
        self.key
            .seal_in_place_append_tag(nonce(self.index), Aad::from(additional), &mut payload)
            .ok()?;
        out.extend_from_slice(&payload);
        out.extend_from_slice(&self.index.to_le_bytes());
        self.index += 1;
        Some(out)
    }

    /// Answers to a request for lost packets (0xD5: first number and count).
    pub fn resend(&self, request: &[u8]) -> Vec<Vec<u8>> {
        if request.len() < 8 || request[1] & 0x7F != 0x55 {
            return Vec::new();
        }
        let first = u16::from_be_bytes([request[4], request[5]]);
        let count = usize::from(u16::from_be_bytes([request[6], request[7]])).min(HISTORY);
        (0..count as u16)
            .filter_map(|n| {
                let age = (self.index as u16).wrapping_sub(first.wrapping_add(n));
                let at = self.history.len().checked_sub(usize::from(age))?;
                let packet = self.history.get(at)?;
                let mut out = vec![0x80, 0xD6, packet[2], packet[3]];
                out.extend_from_slice(packet);
                Some(out)
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Reads `alac_frame` back; None if the header or the end tag are not the expected ones.
    pub(crate) fn read_alac(frame: &[u8]) -> Option<Vec<[i16; 2]>> {
        let bit = |at: usize| u32::from(frame[at / 8] >> (7 - at % 8) & 1);
        let bits = |at: usize, count: usize| (at..at + count).fold(0, |acc, i| acc << 1 | bit(i));
        let count = (frame.len() * 8 - 26) / 32;
        if bits(0, 23) != 1 << 20 | 1 || bits(23 + count * 32, 3) != 7 {
            return None;
        }
        Some(
            (0..count)
                .map(|n| [0, 16].map(|c| bits(23 + n * 32 + c, 16) as u16 as i16))
                .collect(),
        )
    }

    pub(crate) fn open(key: &[u8; 32], packet: &[u8]) -> Option<Vec<[i16; 2]>> {
        let (body, counter) = packet[12..].split_at(packet.len() - 20);
        let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).ok()?);
        let mut body = body.to_vec();
        let counter = u64::from_le_bytes(counter.try_into().ok()?);
        let plain = key
            .open_in_place(nonce(counter), Aad::from(&packet[4..12]), &mut body)
            .ok()?;
        read_alac(plain)
    }

    fn sound() -> Sound {
        Sound::new(&[5; 32], 11_025).unwrap()
    }

    #[test]
    fn writes_alac_frames_that_read_back() {
        let samples: Vec<Sample> = (0..SAMPLES)
            .map(|n| [(n as f32 / 60.0).sin(), -0.5 + n as f32 / 700.0])
            .collect();
        let frame = alac_frame(&samples);
        assert_eq!(frame.len(), 1412);
        let read = read_alac(&frame).unwrap();
        assert_eq!(read.len(), SAMPLES);
        for (got, sent) in read.iter().zip(&samples) {
            assert_eq!(*got, sent.map(|v| (v * 32767.0).round() as i16));
        }
    }

    /// The same frame through another ALAC decoder.
    #[test]
    fn writes_alac_that_symphonia_decodes() {
        use symphonia_core::codecs::audio::well_known::CODEC_ID_ALAC;
        let samples: Vec<Sample> = (0..SAMPLES)
            .map(|n| [(n as f32 / 30.0).sin() * 0.7, (n as f32 / 11.0).cos() * 0.4])
            .collect();
        // ALACSpecificConfig: frame length, 16 bits, tuning, 2 channels, rate.
        let mut cookie = 352u32.to_be_bytes().to_vec();
        cookie.extend_from_slice(&[0, 16, 40, 10, 14, 2, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0]);
        cookie.extend_from_slice(&RATE.to_be_bytes());
        let mut parameters = AudioCodecParameters::new();
        parameters
            .for_codec(CODEC_ID_ALAC)
            .with_sample_rate(RATE)
            .with_channels(CHANNEL_LAYOUT_STEREO)
            .with_extra_data(cookie.into());
        let mut decoder =
            symphonia_codec_alac::AlacDecoder::try_new(&parameters, &Default::default()).unwrap();
        let frame = alac_frame(&samples);
        let packet = PacketRef::new(0, Timestamp::new(0), Duration::new(352), &frame);
        let mut read: Vec<i16> = Vec::new();
        decoder
            .decode_ref(&packet)
            .unwrap()
            .copy_to_vec_interleaved(&mut read);
        let sent: Vec<i16> = samples
            .iter()
            .flatten()
            .map(|v| (v * 32767.0).round() as i16)
            .collect();
        assert_eq!(read, sent);
    }

    #[test]
    fn resamples_a_tone_without_changing_it() {
        let rate = 48_000;
        let tone = |n: usize, rate: u32| {
            (n as f64 * 1000.0 * std::f64::consts::TAU / f64::from(rate)).sin() as f32
        };
        let input: Vec<Sample> = (0..rate as usize).map(|n| [tone(n, rate); 2]).collect();
        let mut resampler = Resampler::new(rate);
        let output: Vec<Sample> = input
            .chunks(1024)
            .flat_map(|block| resampler.process(block, 1.0))
            .collect();
        assert!(output.len().abs_diff(RATE as usize) < TAPS);
        for (n, sample) in output.iter().enumerate().skip(100) {
            assert!((sample[0] - tone(n, RATE)).abs() < 0.002, "sample {n}");
        }
    }

    #[test]
    fn keeps_the_stream_on_the_clock() {
        let mut sound = sound();
        let block = vec![[0.1; 2]; 441];
        let mut time = 5 * SECOND;
        let mut error = |sound: &mut Sound, delay: i64| {
            time += SECOND / 100;
            sound.place(&block, time + delay);
            let line = sound.line.as_ref().unwrap();
            time + SECOND / 100 + delay - line.start - samples_to_ns(line.produced)
        };
        for _ in 0..50 {
            assert!(error(&mut sound, 0).abs() < SECOND / 1000);
        }
        // 10 ms late: caught up little by little, without placing the stream again.
        sound.restarted = false;
        let first = error(&mut sound, 10_000_000);
        assert!(first > 8_000_000);
        for _ in 0..1500 {
            error(&mut sound, 10_000_000);
        }
        assert!(error(&mut sound, 10_000_000).abs() < 1_500_000);
        // 50 ms late and then early again: filled, cut.
        assert!(error(&mut sound, 60_000_000).abs() < 2_000_000);
        for _ in 0..8 {
            error(&mut sound, 10_000_000);
        }
        assert!(error(&mut sound, 10_000_000).abs() < 3_500_000);
        assert!(!sound.restarted);
        // A second without sound: placed again.
        assert!(error(&mut sound, SECOND).abs() < 1_500_000);
        assert!(sound.restarted);
    }

    #[test]
    fn packets_carry_syncs_and_can_be_sent_again() {
        let mut sound = sound();
        sound.place(&vec![[0.25; 2]; 3 * SAMPLES + TAPS], 7 * SECOND);
        let out = sound.packets();
        let sync = out.sync.unwrap();
        let timeline = clock::Timeline::default();
        timeline.want(true);
        timeline.follow(0x0102);
        timeline.read(9_000, 7 * SECOND as u64);
        let apple = sync.packet(&timeline);
        assert_eq!(apple[..4], [0x90, 0xD7, 0, 4]);
        assert_eq!(apple[8..16], (9 * SECOND as u64).to_be_bytes());
        assert_eq!(apple[4..8], apple[16..20]);
        assert_eq!(apple[20..], [0, 0, 0, 0, 0, 0, 1, 2]);
        let sync = sync.packet(&clock::Timeline::default());
        assert_eq!(sync.len(), 20);
        assert_eq!(sync[..4], [0x90, 0xD4, 0, 4]);
        assert_eq!(sync[4..8], 0u32.wrapping_sub(11_025).to_be_bytes());
        assert_eq!(sync[8..16], clock::ntp(7 * SECOND as u64).to_be_bytes());
        assert_eq!(out.packets.len(), 3);
        assert_eq!(out.packets[0][..4], [0x80, 0xE0, 0, 0]);
        assert_eq!(out.packets[2][..8], [0x80, 0x60, 0, 2, 0, 0, 2, 0xC0]);
        assert_eq!(open(&[5; 32], &out.packets[1]).unwrap()[100], [8192; 2]);
        assert!(open(&[6; 32], &out.packets[1]).is_none());
        let again = sound.resend(&[0x80, 0xD5, 0, 1, 0, 1, 0, 9]);
        assert_eq!(again.len(), 2, "only the packets already sent");
        assert_eq!(again[0][4..], out.packets[1]);
        assert!(sound.resend(&[0x80, 0xD5]).is_empty());
    }

    #[test]
    fn ignores_what_is_not_stereo_or_mono_aac() {
        let mut sound = sound();
        assert!(sound.push(&[1, 2, 3], 0).packets.is_empty());
        let six_channels = [0xFF, 0xF1, 0x4D, 0x80, 0x02, 0x1F, 0xFC, 0, 0, 0];
        assert!(sound.push(&six_channels, 0).packets.is_empty());
    }
}
