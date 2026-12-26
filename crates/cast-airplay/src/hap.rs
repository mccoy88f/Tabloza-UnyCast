//! HomeKit-style pairing with a PIN (pair-setup M5/M6) and pair-verify with the saved keys,
//! used by AirPlay receivers that show a code on screen. The PIN is needed only once per
//! receiver: the resulting `Credentials` open every later session.

use crate::pairing::tlv;
use crate::secure::derive;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{self, EphemeralPrivateKey, X25519};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

/// Keys from a PIN pairing. Store `encode()` and pass it back for later sessions: it holds the
/// sender's private key, so keep it like a password.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub(crate) id: Vec<u8>,
    seed: [u8; 32],
    pub(crate) receiver_id: Vec<u8>,
    receiver_key: Vec<u8>,
    /// Paired as a sender of its screen (Apple TVs).
    pub(crate) screen: bool,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Credentials(..)")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

impl Credentials {
    /// Text form: four hex fields separated by `:`, and `screen` for that kind of pairing.
    pub fn encode(&self) -> String {
        format!(
            "{}:{}:{}:{}{}",
            hex(&self.id),
            hex(&self.seed),
            hex(&self.receiver_id),
            hex(&self.receiver_key),
            if self.screen { ":screen" } else { "" }
        )
    }

    pub fn decode(text: &str) -> Option<Self> {
        let mut parts = text.trim().split(':');
        let id = unhex(parts.next()?)?;
        let seed: [u8; 32] = unhex(parts.next()?)?.try_into().ok()?;
        let receiver_id = unhex(parts.next()?)?;
        let receiver_key = unhex(parts.next()?)?;
        let screen = match parts.next() {
            None => false,
            Some("screen") => true,
            Some(_) => return None,
        };
        if parts.next().is_some() || id.is_empty() || receiver_key.len() != 32 {
            return None;
        }
        Ed25519KeyPair::from_seed_unchecked(&seed).ok()?;
        Some(Self {
            id,
            seed,
            receiver_id,
            receiver_key,
            screen,
        })
    }

    fn key_pair(&self) -> Option<Ed25519KeyPair> {
        Ed25519KeyPair::from_seed_unchecked(&self.seed).ok()
    }
}

fn nonce(label: &[u8; 8]) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..].copy_from_slice(label);
    Nonce::assume_unique_for_key(bytes)
}

pub(crate) fn seal(key: &[u8; 32], label: &[u8; 8], plain: &[u8]) -> Option<Vec<u8>> {
    let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).ok()?);
    let mut buffer = plain.to_vec();
    key.seal_in_place_append_tag(nonce(label), Aad::empty(), &mut buffer)
        .ok()?;
    Some(buffer)
}

pub(crate) fn open(key: &[u8; 32], label: &[u8; 8], sealed: &[u8]) -> Option<Vec<u8>> {
    let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).ok()?);
    let mut buffer = sealed.to_vec();
    let plain = key
        .open_in_place(nonce(label), Aad::empty(), &mut buffer)
        .ok()?;
    Some(plain.to_vec())
}

pub(crate) fn verify_signature(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(message, signature)
        .is_ok()
}

/// `{"com.apple.ScreenCapture": true}` in OPACK: a dictionary of one (0xE1), a text of 23 bytes
/// (0x40 + 23), true (0x01).
pub(crate) const SCREEN_PERMISSION: &[u8] = b"\xE1\x57com.apple.ScreenCapture\x01";

/// Pair-setup after SRP (M4): the sender's long-term key, signed and encrypted (M5).
pub(crate) struct Exchange {
    key: [u8; 32],
    session_key: Vec<u8>,
    id: Vec<u8>,
    seed: [u8; 32],
    screen: bool,
}

impl Exchange {
    /// `screen`: also ask for the permission to send a screen, as Apple TVs want.
    pub fn new(session_key: &[u8], id: &str, screen: bool) -> Option<(Self, Vec<u8>)> {
        let key = derive(
            session_key,
            b"Pair-Setup-Encrypt-Salt",
            b"Pair-Setup-Encrypt-Info",
        )?;
        let device_x = derive(
            session_key,
            b"Pair-Setup-Controller-Sign-Salt",
            b"Pair-Setup-Controller-Sign-Info",
        )?;
        let mut seed = [0u8; 32];
        SystemRandom::new().fill(&mut seed).ok()?;
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).ok()?;
        let public = pair.public_key().as_ref().to_vec();
        let id = id.as_bytes().to_vec();
        let signature = pair.sign(&[&device_x[..], &id, &public].concat());
        let mut inner = vec![
            (tlv::IDENTIFIER, &id[..]),
            (tlv::PUBLIC_KEY, &public),
            (tlv::SIGNATURE, signature.as_ref()),
        ];
        if screen {
            inner.push((tlv::PERMISSIONS, SCREEN_PERMISSION));
        }
        let inner = tlv::encode(&inner);
        let sealed = seal(&key, b"PS-Msg05", &inner)?;
        let m5 = tlv::encode(&[(tlv::STATE, &[5]), (tlv::ENCRYPTED, &sealed)]);
        let exchange = Self {
            key,
            session_key: session_key.to_vec(),
            id,
            seed,
            screen,
        };
        Some((exchange, m5))
    }

    /// Check the receiver's signed long-term key (M6) and build the credentials.
    pub fn finish(self, m6: &[u8]) -> Option<Credentials> {
        let sealed = tlv::get(m6, tlv::ENCRYPTED)?;
        let inner = open(&self.key, b"PS-Msg06", &sealed)?;
        let receiver_id = tlv::get(&inner, tlv::IDENTIFIER)?;
        let receiver_key = tlv::get(&inner, tlv::PUBLIC_KEY)?;
        let signature = tlv::get(&inner, tlv::SIGNATURE)?;
        let accessory_x = derive(
            &self.session_key,
            b"Pair-Setup-Accessory-Sign-Salt",
            b"Pair-Setup-Accessory-Sign-Info",
        )?;
        let message = [&accessory_x[..], &receiver_id, &receiver_key].concat();
        if receiver_key.len() != 32 || !verify_signature(&receiver_key, &message, &signature) {
            return None;
        }
        Some(Credentials {
            id: self.id,
            seed: self.seed,
            receiver_id,
            receiver_key,
            screen: self.screen,
        })
    }
}

/// Pair-verify: a fresh X25519 exchange authenticated with the saved Ed25519 keys.
pub(crate) struct Verify {
    secret: EphemeralPrivateKey,
    public: Vec<u8>,
}

impl Verify {
    pub fn new() -> Option<(Self, Vec<u8>)> {
        let secret = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new()).ok()?;
        let public = secret.compute_public_key().ok()?.as_ref().to_vec();
        let m1 = tlv::encode(&[(tlv::STATE, &[1]), (tlv::PUBLIC_KEY, &public)]);
        Some((Self { secret, public }, m1))
    }

    /// Check the receiver (M2) and answer with the sender's signature (M3). Returns M3 and the
    /// shared secret for the encrypted channel.
    pub fn respond(self, credentials: &Credentials, m2: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        let receiver_public = tlv::get(m2, tlv::PUBLIC_KEY)?;
        let sealed = tlv::get(m2, tlv::ENCRYPTED)?;
        let shared = agreement::agree_ephemeral(
            self.secret,
            &agreement::UnparsedPublicKey::new(&X25519, &receiver_public),
            |secret| secret.to_vec(),
        )
        .ok()?;
        let key = derive(
            &shared,
            b"Pair-Verify-Encrypt-Salt",
            b"Pair-Verify-Encrypt-Info",
        )?;
        let inner = open(&key, b"PV-Msg02", &sealed)?;
        let receiver_id = tlv::get(&inner, tlv::IDENTIFIER)?;
        let signature = tlv::get(&inner, tlv::SIGNATURE)?;
        let message = [&receiver_public[..], &receiver_id, &self.public].concat();
        if receiver_id != credentials.receiver_id
            || !verify_signature(&credentials.receiver_key, &message, &signature)
        {
            return None;
        }
        let pair = credentials.key_pair()?;
        let own = pair.sign(&[&self.public[..], &credentials.id, &receiver_public].concat());
        let inner = tlv::encode(&[
            (tlv::IDENTIFIER, &credentials.id),
            (tlv::SIGNATURE, own.as_ref()),
        ]);
        let sealed = seal(&key, b"PV-Msg03", &inner)?;
        let m3 = tlv::encode(&[(tlv::STATE, &[3]), (tlv::ENCRYPTED, &sealed)]);
        Some((m3, shared))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_round_trip_and_reject_garbage() {
        let credentials = Credentials {
            id: b"6A1B2C3D".to_vec(),
            seed: [7; 32],
            receiver_id: b"AA:BB:CC:DD:EE:FF".to_vec(),
            receiver_key: vec![9; 32],
            screen: false,
        };
        let text = credentials.encode();
        assert_eq!(Credentials::decode(&text), Some(credentials));
        let screen = Credentials {
            screen: true,
            ..Credentials::decode(&text).unwrap()
        };
        assert_eq!(Credentials::decode(&screen.encode()), Some(screen));
        assert!(Credentials::decode(&format!("{text}:x")).is_none());
        assert!(Credentials::decode("abc").is_none());
        assert!(Credentials::decode("00:11:22").is_none());
        assert!(format!("{:?}", Credentials::decode(&text).unwrap()).contains(".."));
    }
}
