//! Encrypted AirPlay control channel after pairing: frames of up to 1024 plaintext bytes,
//! [length u16 LE][ChaCha20-Poly1305 ciphertext + tag], the length as additional data and a
//! 64-bit little-endian counter in the nonce. Keys come from HKDF-SHA512 over the SRP key.

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA512, KeyType, Salt};

const MAX_FRAME: usize = 1024;

struct Len32;

impl KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

pub(crate) fn derive(secret: &[u8], salt: &[u8], info: &[u8]) -> Option<[u8; 32]> {
    let prk = Salt::new(HKDF_SHA512, salt).extract(secret);
    let info = [info];
    let okm = prk.expand(&info, Len32).ok()?;
    let mut key = [0u8; 32];
    okm.fill(&mut key).ok()?;
    Some(key)
}

pub(crate) struct Secure {
    write: LessSafeKey,
    read: LessSafeKey,
    write_counter: u64,
    read_counter: u64,
    pending: Vec<u8>,
}

impl Secure {
    /// Control channel keys from the pairing session key.
    pub fn new(session_key: &[u8]) -> Option<Self> {
        Self::with_keys(
            session_key,
            b"Control-Salt",
            b"Control-Write-Encryption-Key",
            b"Control-Read-Encryption-Key",
        )
    }

    /// Event channel (opened by the sender, written first by the receiver).
    pub fn events(session_key: &[u8]) -> Option<Self> {
        Self::with_keys(
            session_key,
            b"Events-Salt",
            b"Events-Read-Encryption-Key",
            b"Events-Write-Encryption-Key",
        )
    }

    /// The receiver's end of a channel, for tests.
    #[cfg(test)]
    pub fn reversed(mut self) -> Self {
        std::mem::swap(&mut self.read, &mut self.write);
        self
    }

    fn with_keys(session_key: &[u8], salt: &[u8], write: &[u8], read: &[u8]) -> Option<Self> {
        let write = derive(session_key, salt, write)?;
        let read = derive(session_key, salt, read)?;
        Some(Self {
            write: LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &write).ok()?),
            read: LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &read).ok()?),
            write_counter: 0,
            read_counter: 0,
            pending: Vec::new(),
        })
    }

    fn nonce(counter: u64) -> Nonce {
        let mut bytes = [0u8; 12];
        bytes[4..].copy_from_slice(&counter.to_le_bytes());
        Nonce::assume_unique_for_key(bytes)
    }

    pub fn seal(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plaintext.len() + 64);
        for chunk in plaintext.chunks(MAX_FRAME) {
            let length = (chunk.len() as u16).to_le_bytes();
            let mut buffer = chunk.to_vec();
            self.write
                .seal_in_place_append_tag(
                    Self::nonce(self.write_counter),
                    Aad::from(length),
                    &mut buffer,
                )
                .expect("chacha20 seal");
            self.write_counter += 1;
            out.extend_from_slice(&length);
            out.extend_from_slice(&buffer);
        }
        out
    }

    /// Feed received bytes; returns the plaintext of every complete frame, or None on tampering.
    pub fn open(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        self.pending.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            if self.pending.len() < 2 {
                break;
            }
            let length = usize::from(u16::from_le_bytes([self.pending[0], self.pending[1]]));
            if self.pending.len() < 2 + length + 16 {
                break;
            }
            let aad = [self.pending[0], self.pending[1]];
            let mut frame = self.pending[2..2 + length + 16].to_vec();
            let plain = self
                .read
                .open_in_place(Self::nonce(self.read_counter), Aad::from(aad), &mut frame)
                .ok()?;
            out.extend_from_slice(plain);
            self.read_counter += 1;
            self.pending.drain(..2 + length + 16);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_between_peers() {
        let key = [5u8; 64];
        let mut sender = Secure::new(&key).unwrap();
        // The peer reads with the sender's write key.
        let mut peer = Secure::new(&key).unwrap();
        std::mem::swap(&mut peer.read, &mut peer.write);
        let message = vec![42u8; 2500];
        let sealed = sender.seal(&message);
        assert_eq!(sealed.len(), 2500 + 3 * (2 + 16));
        // Delivered in two pieces, as TCP may do.
        let mut got = peer.open(&sealed[..700]).unwrap();
        got.extend(peer.open(&sealed[700..]).unwrap());
        assert_eq!(got, message);
        let mut tampered = sender.seal(b"hi");
        tampered[3] ^= 1;
        assert!(peer.open(&tampered).is_none());
    }
}
