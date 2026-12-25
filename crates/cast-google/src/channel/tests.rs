use super::*;
use cast_core::{MediaSource, PlaybackState, StopOutcome};
use rcgen::PublicKeyData;
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::{ServerConfig, ServerConnection};
use std::net::TcpListener;
use std::thread;

const TEST_MEDIA: &str = "http://192.168.1.9/test.mp4";
const APP: &str = "test-transport";

struct Receiver {
    stream: StreamOwned<ServerConnection, TcpStream>,
    sender: String,
}

impl Receiver {
    fn accept(listener: &TcpListener, config: &Arc<ServerConfig>) -> Self {
        let deadline = Instant::now() + TIMEOUT;
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("test receiver: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        socket.set_write_timeout(Some(TIMEOUT)).unwrap();
        let mut receiver = Self {
            stream: StreamOwned::new(ServerConnection::new(config.clone()).unwrap(), socket),
            sender: String::new(),
        };
        receiver.expect(CONNECTION, PLATFORM, "CONNECT");
        receiver
    }

    fn expect(&mut self, namespace: &str, destination: &str, kind: &str) -> Value {
        let mut size = [0; 4];
        self.stream.read_exact(&mut size).unwrap();
        let mut bytes = vec![0; u32::from_be_bytes(size) as usize];
        self.stream.read_exact(&mut bytes).unwrap();
        let frame = Frame::decode(bytes.as_slice()).unwrap();
        assert_eq!(frame.namespace, namespace);
        assert_eq!(frame.destination, destination);
        if self.sender.is_empty() {
            self.sender = frame.source;
        } else {
            assert_eq!(self.sender, frame.source);
        }
        let payload = serde_json::from_str::<Value>(&frame.payload.unwrap()).unwrap();
        assert_eq!(payload["type"], kind);
        payload
    }

    fn send(&mut self, namespace: &str, source: &str, body: Value) {
        let frame = Frame {
            version: 0,
            source: source.into(),
            destination: self.sender.clone(),
            namespace: namespace.into(),
            payload_type: 0,
            payload: Some(body.to_string()),
        }
        .encode_to_vec();
        self.stream
            .write_all(&(frame.len() as u32).to_be_bytes())
            .unwrap();
        self.stream.write_all(&frame).unwrap();
    }

    fn app_status(&mut self, request: &Value) {
        self.send(
            RECEIVER,
            PLATFORM,
            json!({
                "requestId": request["requestId"],
                "type": "RECEIVER_STATUS",
                "status": {"applications": [{
                    "appId": "CC1AD845",
                    "transportId": APP,
                    "sessionId": "test-app-session"
                }]}
            }),
        );
    }

    fn media_status(&mut self, request: &Value, state: &str) {
        self.send(MEDIA, APP, json!({
            "requestId": request["requestId"], "type": "MEDIA_STATUS",
            "status": [{"mediaSessionId": 14, "playerState": state, "media": {"contentId": TEST_MEDIA}}]
        }));
    }

    fn empty_media_status(&mut self, request: &Value) {
        self.send(
            MEDIA,
            APP,
            json!({
                "requestId": request["requestId"], "type": "MEDIA_STATUS", "status": []
            }),
        );
    }
}

fn listen() -> (TcpListener, Arc<ServerConfig>, SocketAddr) {
    let receiver = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = receiver.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(receiver.signing_key.serialize_der()).into();
    let config = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    (listener, config, address)
}

/// A receiver that never sends its own PINGs, as the mirroring app does.
#[test]
fn keeps_a_silent_receiver_connected_until_it_closes_the_app() {
    let every = Duration::from_millis(50);
    let (listener, config, address) = listen();
    let receiver = thread::spawn(move || {
        let mut receiver = Receiver::accept(&listener, &config);
        // Well past the six intervals after which a silent connection is given up.
        for _ in 0..12 {
            receiver.expect(HEARTBEAT, PLATFORM, "PING");
            receiver.send(HEARTBEAT, PLATFORM, json!({"type": "PONG"}));
        }
        receiver.send(CONNECTION, APP, json!({"type": "CLOSE"}));
        receiver
    });
    let mut channel = Channel::open(address).unwrap();
    let started = Instant::now();
    let stop = std::sync::atomic::AtomicBool::new(false);
    assert!(channel.serve_heartbeats(&stop, APP, every));
    assert!(started.elapsed() >= every * 11);
    receiver.join().unwrap();
}

#[test]
fn gives_up_on_a_receiver_that_does_not_answer() {
    let (listener, config, address) = listen();
    let receiver = thread::spawn(move || Receiver::accept(&listener, &config));
    let mut channel = Channel::open(address).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    assert!(!channel.serve_heartbeats(&stop, APP, Duration::from_millis(20)));
    receiver.join().unwrap();
}

#[test]
fn plays_queries_and_stops_a_correlated_session_over_tls() {
    let (listener, config, address) = listen();

    let receiver = thread::spawn(move || {
        let mut receiver = Receiver::accept(&listener, &config);
        let request = receiver.expect(RECEIVER, PLATFORM, "GET_STATUS");
        receiver.send(HEARTBEAT, PLATFORM, json!({"type": "PING"}));
        receiver.expect(HEARTBEAT, PLATFORM, "PONG");
        receiver.send(
            RECEIVER,
            PLATFORM,
            json!({
                "requestId": 999, "type": "LAUNCH_ERROR", "reason": "unrelated request"
            }),
        );
        receiver.send(
            RECEIVER,
            PLATFORM,
            json!({
                "requestId": request["requestId"], "type": "RECEIVER_STATUS", "status": {}
            }),
        );
        let launch = receiver.expect(RECEIVER, PLATFORM, "LAUNCH");
        assert_eq!(launch["appId"], "CC1AD845");
        receiver.app_status(&launch);
        receiver.expect(CONNECTION, APP, "CONNECT");
        let status = receiver.expect(MEDIA, APP, "GET_STATUS");
        receiver.empty_media_status(&status);
        let load = receiver.expect(MEDIA, APP, "LOAD");
        assert_eq!(load["media"]["contentId"], TEST_MEDIA);
        assert_eq!(load["media"]["contentType"], "video/mp4");
        receiver.media_status(&load, "BUFFERING");

        let mut receiver = Receiver::accept(&listener, &config);
        let request = receiver.expect(RECEIVER, PLATFORM, "GET_STATUS");
        receiver.app_status(&request);
        receiver.expect(CONNECTION, APP, "CONNECT");
        let request = receiver.expect(MEDIA, APP, "GET_STATUS");
        receiver.media_status(&request, "PLAYING");

        let mut receiver = Receiver::accept(&listener, &config);
        let request = receiver.expect(RECEIVER, PLATFORM, "GET_STATUS");
        receiver.app_status(&request);
        receiver.expect(CONNECTION, APP, "CONNECT");
        let request = receiver.expect(MEDIA, APP, "GET_STATUS");
        receiver.media_status(&request, "PLAYING");
        let stop = receiver.expect(MEDIA, APP, "STOP");
        assert_eq!(stop["mediaSessionId"], 14);
        receiver.empty_media_status(&stop);
    });

    let mut playback =
        crate::play(address, &MediaSource::new(TEST_MEDIA, "video/mp4").unwrap()).unwrap();
    assert_eq!(playback.status().unwrap(), PlaybackState::Playing);
    assert_eq!(playback.stop().unwrap(), StopOutcome::Stopped);
    assert_eq!(playback.stop().unwrap(), StopOutcome::Stopped);
    receiver.join().unwrap();
}

/// Receiver certificate as an LG webOS TV presents it: self-signed X.509 version 1, no extensions.
fn version_1_certificate(key: &rcgen::KeyPair) -> CertificateDer<'static> {
    fn element(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
        let contents = parts.concat();
        let mut out = vec![tag];
        match contents.len() {
            len @ 0..=0x7f => out.push(len as u8),
            len @ 0x80..=0xff => out.extend([0x81, len as u8]),
            len => out.extend([0x82, (len >> 8) as u8, len as u8]),
        }
        out.extend(contents);
        out
    }
    // ecdsa-with-SHA256
    let algorithm = element(
        0x30,
        &[&element(
            0x06,
            &[&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]],
        )],
    );
    let name = element(
        0x30,
        &[&element(
            0x31,
            &[&element(
                0x30,
                &[
                    &element(0x06, &[&[0x55, 0x04, 0x03]]),
                    &element(0x0c, &[b"866922a3-51e2-4989-87f2-3f220bad455e"]),
                ],
            )],
        )],
    );
    let validity = element(
        0x30,
        &[
            &element(0x17, &[b"261221000000Z"]),
            &element(0x17, &[b"261222000000Z"]),
        ],
    );
    let tbs = element(
        0x30,
        &[
            &element(0x02, &[&[1]]),
            &algorithm,
            &name,
            &validity,
            &name,
            &key.subject_public_key_info(),
        ],
    );
    let signature = rcgen::SigningKey::sign(key, &tbs).unwrap();
    CertificateDer::from(element(
        0x30,
        &[&tbs, &algorithm, &element(0x03, &[&[0], &signature])],
    ))
}

#[derive(Debug)]
struct FixedCertificate(Arc<rustls::sign::CertifiedKey>);

impl rustls::server::ResolvesServerCert for FixedCertificate {
    fn resolve(
        &self,
        _: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}

#[test]
fn opens_a_channel_to_a_receiver_with_a_version_1_certificate() {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = version_1_certificate(&key);
    assert_eq!(
        public_key_info(&cert).unwrap().as_ref(),
        key.subject_public_key_info().as_slice()
    );
    let signer = rustls::crypto::ring::sign::any_supported_type(
        &PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    )
    .unwrap();
    let certified = Arc::new(rustls::sign::CertifiedKey::new(vec![cert], signer));
    for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
        let config = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[version])
                .unwrap()
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(FixedCertificate(certified.clone()))),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let receiver = thread::spawn(move || {
            Receiver::accept(&listener, &config);
        });
        // il canale resta aperto finché il ricevitore non ha letto CONNECT: chiuderlo subito fa
        // interrompere la lettura su Windows (WSAECONNABORTED)
        let channel =
            Channel::open(address).unwrap_or_else(|error| panic!("{version:?}: {error:?}"));
        receiver.join().unwrap();
        drop(channel);
    }
}

#[test]
fn reads_the_public_key_of_a_version_3_certificate() {
    let receiver = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    assert_eq!(
        public_key_info(receiver.cert.der()).unwrap().as_ref(),
        receiver.signing_key.subject_public_key_info().as_slice()
    );
    assert!(public_key_info(&CertificateDer::from(vec![0x30, 0x03, 0x02, 0x01])).is_err());
}
