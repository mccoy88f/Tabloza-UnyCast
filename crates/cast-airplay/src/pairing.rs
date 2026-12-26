//! AirPlay 2 transient pairing (HomeKit-style pair-setup M1–M4, SRP-6a with SHA-512 and the
//! fixed PIN 3939) and the session keys for the encrypted control channel.

use num_bigint::BigUint;
use ring::digest::{SHA512, digest};
use ring::rand::{SecureRandom, SystemRandom};

/// RFC 5054 3072-bit group, generator 5.
pub(crate) const N_HEX: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF";
pub(crate) const GENERATOR: u32 = 5;
pub(crate) const USER: &[u8] = b"Pair-Setup";
pub(crate) const TRANSIENT_PIN: &[u8] = b"3939";

pub(crate) mod tlv {
    pub const METHOD: u8 = 0x00;
    pub const IDENTIFIER: u8 = 0x01;
    pub const ENCRYPTED: u8 = 0x05;
    pub const SIGNATURE: u8 = 0x0A;
    pub const SALT: u8 = 0x02;
    pub const PUBLIC_KEY: u8 = 0x03;
    pub const PROOF: u8 = 0x04;
    pub const STATE: u8 = 0x06;
    pub const ERROR: u8 = 0x07;
    /// Seconds to wait after a wrong code, with error `BACKOFF`.
    pub const RETRY_DELAY: u8 = 0x08;
    pub const BACKOFF: u8 = 3;
    /// What the sender asks to be allowed to do (OPACK).
    pub const PERMISSIONS: u8 = 0x12;
    pub const FLAGS: u8 = 0x13;

    /// TLV8: values longer than 255 bytes are split in consecutive items of the same type.
    pub fn encode(items: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (kind, value) in items {
            if value.is_empty() {
                out.extend_from_slice(&[*kind, 0]);
            }
            for chunk in value.chunks(255) {
                out.push(*kind);
                out.push(chunk.len() as u8);
                out.extend_from_slice(chunk);
            }
        }
        out
    }

    /// Value of `kind`, joining fragments.
    pub fn get(data: &[u8], kind: u8) -> Option<Vec<u8>> {
        let (mut i, mut found, mut out) = (0, false, Vec::new());
        let mut last = None;
        while i + 2 <= data.len() {
            let (t, l) = (data[i], usize::from(data[i + 1]));
            let value = data.get(i + 2..i + 2 + l)?;
            if t == kind && (!found || last == Some(kind)) {
                found = true;
                out.extend_from_slice(value);
            }
            last = Some(t);
            i += 2 + l;
        }
        found.then_some(out)
    }
}

pub(crate) fn h(parts: &[&[u8]]) -> Vec<u8> {
    let joined: Vec<u8> = parts.concat();
    digest(&SHA512, &joined).as_ref().to_vec()
}

pub(crate) fn pad(value: &BigUint, len: usize) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    let mut out = vec![0u8; len.saturating_sub(bytes.len())];
    out.extend_from_slice(&bytes);
    out
}

pub(crate) fn group() -> (BigUint, BigUint) {
    (
        BigUint::parse_bytes(N_HEX.as_bytes(), 16).expect("RFC 5054 group"),
        BigUint::from(GENERATOR),
    )
}

/// Client side of SRP-6a as used by HomeKit/AirPlay pairing (3072-bit group, SHA-512).
pub(crate) struct SrpClient {
    a: BigUint,
    pub public: Vec<u8>,
}

pub(crate) struct SrpProof {
    pub proof: Vec<u8>,
    expected_server: Vec<u8>,
    pub session_key: Vec<u8>,
}

impl SrpClient {
    pub fn new() -> Option<Self> {
        let (n, g) = group();
        let mut secret = [0u8; 32];
        SystemRandom::new().fill(&mut secret).ok()?;
        let a = BigUint::from_bytes_be(&secret);
        let public = pad(&g.modpow(&a, &n), 384);
        Some(Self { a, public })
    }

    /// Proof for the server's salt and public key B, with the setup code (PIN).
    pub fn prove(&self, salt: &[u8], server_public: &[u8], pin: &[u8]) -> Option<SrpProof> {
        let (n, g) = group();
        let len = 384;
        let b = BigUint::from_bytes_be(server_public);
        if (&b % &n) == BigUint::from(0u32) {
            return None;
        }
        let a_pub = BigUint::from_bytes_be(&self.public);
        let k = BigUint::from_bytes_be(&h(&[&pad(&n, len), &pad(&g, len)]));
        let u = BigUint::from_bytes_be(&h(&[&pad(&a_pub, len), &pad(&b, len)]));
        let x = BigUint::from_bytes_be(&h(&[salt, &h(&[USER, b":", pin])]));
        // S = (B - k * g^x) ^ (a + u * x) mod N
        let kgx = (k * g.modpow(&x, &n)) % &n;
        let base = ((&b + &n) - kgx) % &n;
        let s = base.modpow(&(&self.a + u * x), &n);
        let session_key = h(&[&s.to_bytes_be()]);
        let proof = client_proof(salt, &self.public, server_public, &session_key);
        let expected_server = server_proof(&self.public, &proof, &session_key);
        Some(SrpProof {
            proof,
            expected_server,
            session_key,
        })
    }
}

/// M = H(H(N) xor H(g), H(user), salt, A, B, K).
pub(crate) fn client_proof(salt: &[u8], a: &[u8], b: &[u8], key: &[u8]) -> Vec<u8> {
    let (n, g) = group();
    let hn = h(&[&n.to_bytes_be()]);
    let hg = h(&[&g.to_bytes_be()]);
    let hxor: Vec<u8> = hn.iter().zip(&hg).map(|(x, y)| x ^ y).collect();
    let a = BigUint::from_bytes_be(a).to_bytes_be();
    let b = BigUint::from_bytes_be(b).to_bytes_be();
    h(&[&hxor, &h(&[USER]), salt, &a, &b, key])
}

/// Server proof H(A, M, K).
pub(crate) fn server_proof(a: &[u8], proof: &[u8], key: &[u8]) -> Vec<u8> {
    h(&[&BigUint::from_bytes_be(a).to_bytes_be(), proof, key])
}

impl SrpProof {
    pub fn verify_server(&self, proof: &[u8]) -> bool {
        // Not a secret comparison: it only checks the receiver's proof.
        self.expected_server == proof
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Minimal SRP-6a server (test receivers): returns (B, session key) for the client's A.
    pub(crate) fn server(salt: &[u8], pin: &[u8], client_public: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let (n, g) = group();
        let x = BigUint::from_bytes_be(&h(&[salt, &h(&[USER, b":", pin])]));
        let v = g.modpow(&x, &n);
        let b_secret = BigUint::from_bytes_be(&[3u8; 32]);
        let k = BigUint::from_bytes_be(&h(&[&pad(&n, 384), &pad(&g, 384)]));
        let b_pub = (k * &v + g.modpow(&b_secret, &n)) % &n;
        let a_pub = BigUint::from_bytes_be(client_public);
        let u = BigUint::from_bytes_be(&h(&[&pad(&a_pub, 384), &pad(&b_pub, 384)]));
        let s = ((a_pub * v.modpow(&u, &n)) % &n).modpow(&b_secret, &n);
        (pad(&b_pub, 384), h(&[&s.to_bytes_be()]))
    }

    #[test]
    fn tlv_fragments_and_joins_long_values() {
        let long = vec![7u8; 384];
        let encoded = tlv::encode(&[(tlv::STATE, &[1]), (tlv::PUBLIC_KEY, &long)]);
        assert_eq!(encoded.len(), 3 + 2 + 255 + 2 + 129);
        assert_eq!(tlv::get(&encoded, tlv::PUBLIC_KEY).unwrap(), long);
        assert_eq!(tlv::get(&encoded, tlv::STATE).unwrap(), vec![1]);
        assert!(tlv::get(&encoded, tlv::PROOF).is_none());
    }

    #[test]
    fn srp_client_and_a_reference_server_agree() {
        let client = SrpClient::new().unwrap();
        let salt = [9u8; 16];
        let (b_pub, key) = server(&salt, b"1234", &client.public);
        let proof = client.prove(&salt, &b_pub, b"1234").unwrap();
        assert_eq!(key, proof.session_key);
        assert_eq!(
            proof.proof,
            client_proof(&salt, &client.public, &b_pub, &key)
        );
        assert!(proof.verify_server(&server_proof(&client.public, &proof.proof, &key)));
        // A wrong PIN gives another key.
        let wrong = client.prove(&salt, &b_pub, b"9999").unwrap();
        assert_ne!(wrong.session_key, key);
    }
}

#[cfg(test)]
mod reference_dump {
    use super::*;

    #[test]
    fn dump_fixed_vector() {
        let (n, g) = group();
        let a = BigUint::from_bytes_be(&[0x11; 32]);
        let client = SrpClient {
            public: pad(&g.modpow(&a, &n), 384),
            a,
        };
        let salt = [0x22u8; 16];
        let b = pad(&(g.modpow(&BigUint::from_bytes_be(&[0x33; 32]), &n)), 384);
        let proof = client.prove(&salt, &b, b"8274").unwrap();
        let hex = |v: &[u8]| v.iter().map(|x| format!("{x:02x}")).collect::<String>();
        println!("A={}", hex(&client.public));
        println!("K={}", hex(&proof.session_key));
        println!("M={}", hex(&proof.proof));
    }
}
