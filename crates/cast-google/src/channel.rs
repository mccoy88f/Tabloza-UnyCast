use cast_core::{CastError, ErrorCode};
use prost::Message;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, PeerMisbehaved,
    SignatureScheme, StreamOwned,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub(super) const PLATFORM: &str = "receiver-0";
pub(super) const RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub(super) const MEDIA: &str = "urn:x-cast:com.google.cast.media";
const CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const TIMEOUT: Duration = Duration::from_secs(5);
/// Launching or stopping an app takes longer on Android TV receivers (measured > 5 s on a BRAVIA).
pub(super) const APP_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_FRAME: usize = 64 * 1024;

#[derive(Message)]
struct Frame {
    #[prost(int32, required, tag = "1")]
    version: i32,
    #[prost(string, required, tag = "2")]
    source: String,
    #[prost(string, required, tag = "3")]
    destination: String,
    #[prost(string, required, tag = "4")]
    namespace: String,
    #[prost(int32, required, tag = "5")]
    payload_type: i32,
    #[prost(string, optional, tag = "6")]
    payload: Option<String>,
}

pub(super) struct Channel {
    stream: StreamOwned<ClientConnection, TcpStream>,
    sender: String,
    next_request: u32,
}

impl Channel {
    pub(super) fn open(address: SocketAddr) -> Result<Self, CastError> {
        if address.port() == 0 || !local_ip(address.ip()) {
            return Err(CastError {
                code: ErrorCode::InvalidEndpoint,
                message: "Specificare un indirizzo Google Cast locale.",
            });
        }
        let mut random = [0; 8];
        config()
            .crypto_provider()
            .secure_random
            .fill(&mut random)
            .map_err(|_| CastError {
                code: ErrorCode::Internal,
                message: "Impossibile generare l’identificativo del mittente Cast.",
            })?;
        let deadline = Instant::now() + TIMEOUT;
        let mut socket = TcpStream::connect_timeout(&address, TIMEOUT).map_err(io_error)?;
        let mut connection =
            ClientConnection::new(config().clone(), ServerName::from(address.ip()))
                .map_err(|_| rejected())?;
        while connection.is_handshaking() {
            if connection.wants_write() {
                socket
                    .set_write_timeout(Some(remaining(deadline)?))
                    .map_err(io_error)?;
                connection.write_tls(&mut socket).map_err(io_error)?;
            }
            if connection.wants_read() {
                socket
                    .set_read_timeout(Some(remaining(deadline)?))
                    .map_err(io_error)?;
                if connection.read_tls(&mut socket).map_err(io_error)? == 0 {
                    return Err(rejected());
                }
                connection.process_new_packets().map_err(|error| {
                    debug("tls", "handshake", &error.to_string());
                    rejected()
                })?;
            }
        }
        let mut channel = Self {
            stream: StreamOwned::new(connection, socket),
            sender: format!("sender-{:016x}", u64::from_be_bytes(random)),
            next_request: 1,
        };
        channel.connect(PLATFORM)?;
        Ok(channel)
    }

    pub(super) fn connect(&mut self, destination: &str) -> Result<(), CastError> {
        self.send(
            CONNECTION,
            destination,
            json!({"type": "CONNECT", "userAgent": cast_core::SENDER_NAME, "origin": {}}),
            Instant::now() + TIMEOUT,
        )
    }

    pub(super) fn request<T: DeserializeOwned>(
        &mut self,
        namespace: &str,
        destination: &str,
        payload: Value,
        response_type: &str,
    ) -> Result<T, CastError> {
        self.request_within(namespace, destination, payload, response_type, TIMEOUT)
    }

    pub(super) fn request_within<T: DeserializeOwned>(
        &mut self,
        namespace: &str,
        destination: &str,
        payload: Value,
        response_type: &str,
        timeout: Duration,
    ) -> Result<T, CastError> {
        self.request_keyed(
            namespace,
            destination,
            payload,
            response_type,
            timeout,
            "requestId",
        )
    }

    /// Like `request_within`, correlating on `id_key` (Cast Streaming uses `seqNum`).
    pub(super) fn request_keyed<T: DeserializeOwned>(
        &mut self,
        namespace: &str,
        destination: &str,
        mut payload: Value,
        response_type: &str,
        timeout: Duration,
        id_key: &str,
    ) -> Result<T, CastError> {
        let request_id = self.next_request;
        self.next_request += 1;
        payload[id_key] = json!(request_id);
        let deadline = Instant::now() + timeout;
        self.send(namespace, destination, payload, deadline)?;
        loop {
            let frame = self.read_frame(deadline)?;
            if frame.version != 0
                || frame.payload_type != 0
                || (frame.destination != self.sender && frame.destination != "*")
            {
                continue;
            }
            let Some(payload) = frame.payload else {
                continue;
            };
            let Ok(body) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            debug("<-", &frame.namespace, &payload);
            if frame.namespace == HEARTBEAT && body["type"] == "PING" {
                self.send(HEARTBEAT, &frame.source, json!({"type": "PONG"}), deadline)?;
            }
            if frame.source != destination {
                continue;
            }
            if frame.namespace == CONNECTION && body["type"] == "CLOSE" {
                return Err(rejected());
            }
            // Receivers may answer to every sender ("*") while echoing our request id.
            if frame.namespace == namespace && body[id_key] == request_id {
                if body["type"] != response_type {
                    return Err(rejected());
                }
                return serde_json::from_value(body).map_err(|_| rejected());
            }
        }
    }

    /// Keep the connection alive for a long session: send a PING every `ping_every` and answer the
    /// receiver's, until `stop` is set or the connection is lost. Without our PINGs a mirroring
    /// receiver has nothing to say and the connection would look dead. Returns true when the
    /// receiver closed `app`.
    pub(super) fn serve_heartbeats(
        &mut self,
        stop: &std::sync::atomic::AtomicBool,
        app: &str,
        ping_every: Duration,
    ) -> bool {
        use std::sync::atomic::Ordering;
        let silence = ping_every * 6;
        let mut last_heard = Instant::now();
        let mut next_ping = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            if Instant::now() >= next_ping {
                next_ping = Instant::now() + ping_every;
                let ping = json!({"type": "PING"});
                if self
                    .send(HEARTBEAT, PLATFORM, ping, Instant::now() + TIMEOUT)
                    .is_err()
                {
                    return false;
                }
            }
            let frame = match self.poll_frame(next_ping) {
                Ok(Some(frame)) => frame,
                Ok(None) if last_heard.elapsed() < silence => continue,
                _ => return false,
            };
            last_heard = Instant::now();
            let Some(payload) = frame.payload else {
                continue;
            };
            let Ok(body) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            debug("<-", &frame.namespace, &payload);
            if frame.namespace == HEARTBEAT && body["type"] == "PING" {
                let pong = json!({"type": "PONG"});
                if self
                    .send(HEARTBEAT, &frame.source, pong, Instant::now() + TIMEOUT)
                    .is_err()
                {
                    return false;
                }
            } else if frame.namespace == CONNECTION && body["type"] == "CLOSE" {
                return frame.source == app;
            }
        }
        false
    }

    /// Random bytes from the TLS provider (keys, SSRCs).
    pub(super) fn random(bytes: &mut [u8]) -> Result<(), CastError> {
        config()
            .crypto_provider()
            .secure_random
            .fill(bytes)
            .map_err(|_| CastError {
                code: ErrorCode::Internal,
                message: "Impossibile generare valori casuali.",
            })
    }

    fn send(
        &mut self,
        namespace: &str,
        destination: &str,
        payload: Value,
        deadline: Instant,
    ) -> Result<(), CastError> {
        debug("->", namespace, &payload.to_string());
        let frame = Frame {
            version: 0,
            source: self.sender.clone(),
            destination: destination.to_owned(),
            namespace: namespace.to_owned(),
            payload_type: 0,
            payload: Some(payload.to_string()),
        };
        let encoded = frame.encode_to_vec();
        if encoded.len() > MAX_FRAME {
            return Err(rejected());
        }
        let size = (encoded.len() as u32).to_be_bytes();
        self.stream
            .sock
            .set_write_timeout(Some(remaining(deadline)?))
            .map_err(io_error)?;
        self.stream.write_all(&size).map_err(io_error)?;
        self.stream
            .sock
            .set_write_timeout(Some(remaining(deadline)?))
            .map_err(io_error)?;
        self.stream.write_all(&encoded).map_err(io_error)
    }

    /// Wait for a frame until `deadline`; None if nothing arrived. A frame that has begun is
    /// always read to its end, so the next one starts in the right place.
    fn poll_frame(&mut self, deadline: Instant) -> Result<Option<Frame>, CastError> {
        let mut size = [0; 4];
        match self.read_exact(&mut size[..1], deadline) {
            Ok(()) => {}
            Err(error) if error.code == ErrorCode::Timeout => return Ok(None),
            Err(error) => return Err(error),
        }
        let deadline = Instant::now() + TIMEOUT;
        self.read_exact(&mut size[1..], deadline)?;
        self.read_body(size, deadline).map(Some)
    }

    fn read_frame(&mut self, deadline: Instant) -> Result<Frame, CastError> {
        let mut size = [0; 4];
        self.read_exact(&mut size, deadline)?;
        self.read_body(size, deadline)
    }

    fn read_body(&mut self, size: [u8; 4], deadline: Instant) -> Result<Frame, CastError> {
        let size = u32::from_be_bytes(size) as usize;
        if !(1..=MAX_FRAME).contains(&size) {
            return Err(rejected());
        }
        let mut data = vec![0; size];
        self.read_exact(&mut data, deadline)?;
        Frame::decode(data.as_slice()).map_err(|_| rejected())
    }

    fn read_exact(&mut self, mut buffer: &mut [u8], deadline: Instant) -> Result<(), CastError> {
        while !buffer.is_empty() {
            self.stream
                .sock
                .set_read_timeout(Some(remaining(deadline)?))
                .map_err(io_error)?;
            self.stream
                .sock
                .set_write_timeout(Some(remaining(deadline)?))
                .map_err(io_error)?;
            match self.stream.read(buffer) {
                Ok(0) => return Err(io_error(io::ErrorKind::UnexpectedEof.into())),
                Ok(size) => buffer = &mut buffer[size..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(io_error(error)),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

/// Message trace on stderr when `UNYCAST_DEBUG` is set (diagnostics on real receivers).
fn debug(direction: &str, namespace: &str, payload: &str) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("UNYCAST_DEBUG").is_some())
        && !namespace.ends_with("heartbeat")
    {
        let short: String = payload.chars().take(600).collect();
        eprintln!("[cast] {direction} {namespace} {short}");
    }
}

fn local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local() || ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_loopback(),
    }
}

fn remaining(deadline: Instant) -> Result<Duration, CastError> {
    let duration = deadline.saturating_duration_since(Instant::now());
    if duration.is_zero() {
        return Err(io_error(io::ErrorKind::TimedOut.into()));
    }
    Ok(duration)
}

fn io_error(error: io::Error) -> CastError {
    if matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) {
        CastError {
            code: ErrorCode::Timeout,
            message: "Il ricevitore Google Cast non ha risposto in tempo.",
        }
    } else {
        CastError {
            code: ErrorCode::NetworkUnreachable,
            message: "Impossibile comunicare con il ricevitore Google Cast.",
        }
    }
}

pub(super) fn rejected() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "Il ricevitore Google Cast ha rifiutato il comando o ha risposto con un messaggio inatteso.",
    }
}

fn config() -> &'static Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let client = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(LanVerifier(provider)))
            .with_no_client_auth();
        Arc::new(client)
    })
}

/// Cast receivers present a certificate for the Cast ecosystem rather than a
/// Web PKI certificate for their LAN IP. Verify proof of possession in the
/// TLS handshake. Device authentication is a separate Cast protocol step.
///
/// The handshake signature is checked against the certificate's public key
/// alone: some receivers (an LG webOS TV with built-in Cast) present a
/// self-signed X.509 version 1 certificate, which webpki refuses to parse as an
/// end-entity certificate.
#[derive(Debug)]
struct LanVerifier(Arc<CryptoProvider>);

impl ServerCertVerifier for LanVerifier {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let spki = public_key_info(cert)?;
        let key = webpki::RawPublicKeyEntity::try_from(&spki).map_err(|_| bad_certificate())?;
        let algorithms = self
            .0
            .signature_verification_algorithms
            .mapping
            .iter()
            .find(|(scheme, _)| *scheme == signature.scheme)
            .map(|(_, algorithms)| *algorithms)
            .ok_or(PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme)?;
        // As in rustls: several algorithms can share a scheme (ECDSA curves).
        algorithms
            .iter()
            .find(|algorithm| {
                key.verify_signature(**algorithm, message, signature.signature())
                    .is_ok()
            })
            .map(|_| HandshakeSignatureValid::assertion())
            .ok_or_else(|| CertificateError::BadSignature.into())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature_with_raw_key(
            message,
            &public_key_info(cert)?,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn bad_certificate() -> rustls::Error {
    CertificateError::BadEncoding.into()
}

/// SubjectPublicKeyInfo of an X.509 certificate, of any version (v1 has no
/// `version` field and no extensions).
fn public_key_info(
    cert: &CertificateDer<'_>,
) -> Result<SubjectPublicKeyInfoDer<'static>, rustls::Error> {
    let certificate = der_element(cert.as_ref(), SEQUENCE)
        .ok_or_else(bad_certificate)?
        .contents;
    let mut fields = der_element(certificate, SEQUENCE)
        .ok_or_else(bad_certificate)?
        .contents;
    if fields.first() == Some(&VERSION) {
        fields = der_element(fields, VERSION)
            .ok_or_else(bad_certificate)?
            .rest;
    }
    // serialNumber, signature, issuer, validity, subject
    for tag in [INTEGER, SEQUENCE, SEQUENCE, SEQUENCE, SEQUENCE] {
        fields = der_element(fields, tag).ok_or_else(bad_certificate)?.rest;
    }
    let spki = der_element(fields, SEQUENCE).ok_or_else(bad_certificate)?;
    Ok(SubjectPublicKeyInfoDer::from(spki.whole.to_vec()))
}

const INTEGER: u8 = 0x02;
const SEQUENCE: u8 = 0x30;
/// `[0] EXPLICIT Version` of TBSCertificate.
const VERSION: u8 = 0xa0;

struct DerElement<'a> {
    whole: &'a [u8],
    contents: &'a [u8],
    rest: &'a [u8],
}

/// One DER element with the given tag at the start of `input` (definite lengths only).
fn der_element(input: &[u8], tag: u8) -> Option<DerElement<'_>> {
    if *input.first()? != tag {
        return None;
    }
    let first = *input.get(1)?;
    let (length, header) = if first < 0x80 {
        (usize::from(first), 2)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 {
            return None;
        }
        let bytes = input.get(2..2 + count)?;
        let length = bytes
            .iter()
            .fold(0usize, |length, byte| (length << 8) | usize::from(*byte));
        (length, 2 + count)
    };
    let end = header.checked_add(length)?;
    Some(DerElement {
        whole: input.get(..end)?,
        contents: input.get(header..end)?,
        rest: input.get(end..)?,
    })
}
