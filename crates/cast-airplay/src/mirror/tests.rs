//! A simulated AirPlay 2 TV: pairs with a code, takes the session, decrypts what it receives.

use super::*;
use crate::pairing::{client_proof, server_proof, tests::server as srp_server, tlv};
use crate::{hap, pair_start};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, UnboundKey};
use ring::agreement::{EphemeralPrivateKey, UnparsedPublicKey, X25519, agree_ephemeral};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::net::TcpListener;
use std::sync::mpsc;

const TV_ID: &[u8] = b"AA:BB:CC:DD:EE:FF";
/// Bits announced by a Samsung TV: screen mirroring, no FairPlay, no video from a URL.
const SAMSUNG: &str = "0x7F8AD0,0x38BCF46";
/// Bits announced by a Mac with macOS 26: screen mirroring and FairPlay.
const MAC: &str = "0x4A7FCFD5,0x38174FDE";
/// Bits announced by an Apple TV 4K.
const APPLE_TV: &str = "0x4A7FDFD5,0x3C177FDE";
/// Name of the simulated Apple TV's clock and what it says, in milliseconds.
const CLOCK_ID: u64 = 0x50ED_3C41_BE53_0008;
const CLOCK_MS: u64 = 5_000_000;
const TONE: &[u8] = include_bytes!("../../tests/fixtures/tone-1khz-48k.aac");

#[derive(Clone, Copy, Default)]
struct Behaviour {
    /// Refuse the session without a stream (501), closing the connection.
    stream_first: bool,
    /// Never ask for the time.
    silent_clock: bool,
    fairplay: bool,
    /// Announce FairPlay as a Mac does.
    mac: bool,
    apple_tv: Option<AppleTv>,
    /// Open to its own user only: no pairing at all (403).
    closed: bool,
    /// Refuse the session (400), as a Mac whose user declines.
    declined: bool,
    /// Protected by this password.
    password: Option<&'static str>,
    /// Take a video from a URL without ever showing it.
    never_plays: bool,
    /// Close the video connection after the first picture.
    hang_up: bool,
}

/// How a simulated Apple TV names its clock and pairs.
#[derive(Clone, Copy, PartialEq)]
enum AppleTv {
    /// In the answer to SETUP.
    ClockAtOnce,
    /// In an event soon after.
    ClockLater,
    NoClock,
    /// Knows only the pairing of TVs.
    OldPairing,
}

#[derive(Debug)]
enum Seen {
    Request(String),
    Setup(Value),
    /// Head and content of a play queue command.
    Command(String, Value),
    /// Type, time, keyframe and content of a video packet.
    Video(u8, u64, bool, Vec<u8>),
    /// Clock named by a picture.
    Timeline(u64),
    Sync(Vec<u8>),
    /// Packet as received and its samples.
    Sound(Vec<u8>, Vec<[i16; 2]>),
    Clock(Vec<u8>),
    Event(String),
}

struct Tv {
    address: SocketAddr,
    seen: mpsc::Receiver<Seen>,
}

fn tv_key() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[42; 32]).unwrap()
}

impl Tv {
    fn start(behaviour: Behaviour) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, seen) = mpsc::channel();
        thread::spawn(move || {
            let controller = Arc::new(Mutex::new(None));
            let locked = Arc::new(AtomicBool::new(false));
            for socket in listener.incoming().flatten() {
                let mut tv = Receiver {
                    socket,
                    secure: None,
                    inbox: Vec::new(),
                    secret: Vec::new(),
                    behaviour,
                    locked: locked.clone(),
                    password_proved: false,
                    pushes: None,
                    tx: tx.clone(),
                };
                let controller = controller.clone();
                thread::spawn(move || tv.serve(&controller));
            }
        });
        Self { address, seen }
    }

    /// First thing seen that `f` accepts.
    fn wait<T>(&self, mut f: impl FnMut(Seen) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let seen = self.seen.recv_timeout(left).expect("nothing more arrived");
            if let Some(found) = f(seen) {
                return found;
            }
        }
    }

    fn pair(&self) -> Credentials {
        pair_start(self.address).unwrap().finish("4821").unwrap()
    }
}

struct Receiver {
    socket: TcpStream,
    secure: Option<Secure>,
    inbox: Vec<u8>,
    secret: Vec<u8>,
    behaviour: Behaviour,
    /// A wrong password makes the receiver refuse the next attempt.
    locked: Arc<AtomicBool>,
    password_proved: bool,
    /// Further events to send.
    pushes: Option<mpsc::Sender<Vec<u8>>>,
    tx: mpsc::Sender<Seen>,
}

struct Request {
    line: String,
    head: String,
    body: Vec<u8>,
}

impl Receiver {
    fn read(&mut self) -> Option<Request> {
        loop {
            if let Some((_, total)) = event_request(&self.inbox) {
                let end = self.inbox.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
                let head = String::from_utf8(self.inbox[..end].to_vec()).ok()?;
                let body = self.inbox[end..total].to_vec();
                self.inbox.drain(..total);
                let line = head.lines().next()?.to_owned();
                return Some(Request { line, head, body });
            }
            let mut chunk = [0u8; 4096];
            let read = self.socket.read(&mut chunk).ok().filter(|n| *n > 0)?;
            match self.secure.as_mut() {
                Some(secure) => self.inbox.extend(secure.open(&chunk[..read])?),
                None => self.inbox.extend_from_slice(&chunk[..read]),
            }
        }
    }

    fn reply(&mut self, status: u16, body: &[u8]) -> Option<()> {
        let mut out = format!(
            "RTSP/1.0 {status} X\r\nX-Apple-RequestReceivedTimestamp: {}\r\n\
             X-Apple-ProcessingTime: 5\r\nContent-Length: {}\r\n\r\n",
            CLOCK_MS - 5,
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        if let Some(secure) = self.secure.as_mut() {
            out = secure.seal(&out);
        }
        self.socket.write_all(&out).ok()
    }

    fn serve(&mut self, controller: &Mutex<Option<Vec<u8>>>) -> Option<()> {
        let mut ports = None;
        loop {
            let request = self.read()?;
            let _ = self.tx.send(Seen::Request(request.head.clone()));
            let path = request.line.split(' ').nth(1)?;
            match (request.line.split(' ').next()?, path) {
                (_, "/pair-pin-start" | "/pair-setup") if self.behaviour.closed => {
                    self.reply(403, &[])?
                }
                (_, "/pair-pin-start")
                    if self.behaviour.apple_tv == Some(AppleTv::OldPairing)
                        && request.head.contains("X-Apple-HKP: 5") =>
                {
                    self.reply(400, &[])?
                }
                (_, "/pair-pin-start") => self.reply(200, &[])?,
                (_, "/pair-setup") => self.pair_setup(&request, &mut *controller.lock().ok()?)?,
                (_, "/pair-verify") => self.pair_verify(&request, &mut *controller.lock().ok()?)?,
                ("GET", "/info") => {
                    let features = if self.behaviour.apple_tv.is_some() {
                        APPLE_TV
                    } else if self.behaviour.mac {
                        MAC
                    } else if self.behaviour.fairplay {
                        "0x5A7FFFF7,0x1E"
                    } else {
                        SAMSUNG
                    };
                    let body = bplist::dictionary([
                        ("features", features.into()),
                        (
                            "statusFlags",
                            Value::Int(if self.behaviour.password.is_some() {
                                0x284
                            } else {
                                0x4
                            }),
                        ),
                        (
                            "model",
                            if self.behaviour.apple_tv.is_some() {
                                "AppleTV14,1"
                            } else if self.behaviour.mac {
                                "MacBookAir10,1"
                            } else {
                                "AppleTV3,2"
                            }
                            .into(),
                        ),
                        ("sourceVersion", "377.30.02".into()),
                    ]);
                    self.reply(200, &body)?;
                }
                ("SETUP", _) if self.behaviour.password.is_some() && !self.password_proved => {
                    self.reply(401, &[])?
                }
                ("SETUP", _)
                    if self.behaviour.declined
                        && bplist::decode(&request.body)
                            .is_some_and(|body| body.get("isScreenMirroringSession").is_some()) =>
                {
                    self.reply(400, &[])?
                }
                ("POST", "/command") => self.command(&request)?,
                ("SETUP", _) => self.setup(&request, &mut ports)?,
                _ => self.reply(200, &[])?,
            }
        }
    }

    fn pair_setup(&mut self, request: &Request, controller: &mut Option<Vec<u8>>) -> Option<()> {
        let salt = [9u8; 16];
        let screen = self.wants_screen_pairing();
        let with_code = request.head.contains(if screen {
            "X-Apple-HKP: 5"
        } else {
            "X-Apple-HKP: 3"
        });
        if let (false, Some(password)) = (with_code, self.behaviour.password) {
            return self.transient(password.as_bytes(), &salt);
        }
        if !with_code {
            // This TV always wants a code.
            return self.reply(200, &tlv::encode(&[(tlv::STATE, &[2]), (tlv::ERROR, &[2])]));
        }
        let (public, _) = srp_server(&salt, b"4821", &[1; 384]);
        self.reply(
            200,
            &tlv::encode(&[
                (tlv::STATE, &[2]),
                (tlv::SALT, &salt),
                (tlv::PUBLIC_KEY, &public),
            ]),
        )?;
        let m3 = self.read()?.body;
        let client = tlv::get(&m3, tlv::PUBLIC_KEY)?;
        let proof = tlv::get(&m3, tlv::PROOF)?;
        let (_, key) = srp_server(&salt, b"4821", &client);
        if proof != client_proof(&salt, &client, &public, &key) {
            return self.reply(200, &tlv::encode(&[(tlv::STATE, &[4]), (tlv::ERROR, &[2])]));
        }
        let answer = server_proof(&client, &proof, &key);
        self.reply(
            200,
            &tlv::encode(&[(tlv::STATE, &[4]), (tlv::PROOF, &answer)]),
        )?;
        let m5 = self.read()?.body;
        let seal_key = derive(&key, b"Pair-Setup-Encrypt-Salt", b"Pair-Setup-Encrypt-Info")?;
        let inner = hap::open(&seal_key, b"PS-Msg05", &tlv::get(&m5, tlv::ENCRYPTED)?)?;
        let id = tlv::get(&inner, tlv::IDENTIFIER)?;
        let public = tlv::get(&inner, tlv::PUBLIC_KEY)?;
        let permission = tlv::get(&inner, tlv::PERMISSIONS);
        assert_eq!(
            permission.as_deref(),
            screen.then_some(hap::SCREEN_PERMISSION)
        );
        if screen {
            let id = String::from_utf8(id.clone()).ok()?;
            assert!(request.head.contains(&format!("X-Apple-Client-ID: {id}")));
        }
        let x = derive(
            &key,
            b"Pair-Setup-Controller-Sign-Salt",
            b"Pair-Setup-Controller-Sign-Info",
        )?;
        let signed = [&x[..], &id, &public].concat();
        assert!(hap::verify_signature(
            &public,
            &signed,
            &tlv::get(&inner, tlv::SIGNATURE)?
        ));
        *controller = Some(public);
        let x = derive(
            &key,
            b"Pair-Setup-Accessory-Sign-Salt",
            b"Pair-Setup-Accessory-Sign-Info",
        )?;
        let pair = tv_key();
        let own = pair.public_key().as_ref();
        let signature = pair.sign(&[&x[..], TV_ID, own].concat());
        let inner = tlv::encode(&[
            (tlv::IDENTIFIER, TV_ID),
            (tlv::PUBLIC_KEY, own),
            (tlv::SIGNATURE, signature.as_ref()),
        ]);
        let sealed = hap::seal(&seal_key, b"PS-Msg06", &inner)?;
        self.reply(
            200,
            &tlv::encode(&[(tlv::STATE, &[6]), (tlv::ENCRYPTED, &sealed)]),
        )
    }

    fn wants_screen_pairing(&self) -> bool {
        self.behaviour
            .apple_tv
            .is_some_and(|tv| tv != AppleTv::OldPairing)
    }

    fn transient(&mut self, password: &[u8], salt: &[u8]) -> Option<()> {
        if self.locked.swap(false, Ordering::SeqCst) {
            let wait = [
                (tlv::ERROR, &[tlv::BACKOFF][..]),
                (tlv::RETRY_DELAY, &[1]),
                (tlv::STATE, &[2]),
            ];
            return self.reply(200, &tlv::encode(&wait));
        }
        let (public, _) = srp_server(salt, password, &[1; 384]);
        self.reply(
            200,
            &tlv::encode(&[
                (tlv::STATE, &[2]),
                (tlv::SALT, salt),
                (tlv::PUBLIC_KEY, &public),
            ]),
        )?;
        let m3 = self.read()?.body;
        let client = tlv::get(&m3, tlv::PUBLIC_KEY)?;
        let proof = tlv::get(&m3, tlv::PROOF)?;
        let (_, key) = srp_server(salt, password, &client);
        if proof != client_proof(salt, &client, &public, &key) {
            self.locked.store(true, Ordering::SeqCst);
            return self.reply(200, &tlv::encode(&[(tlv::STATE, &[4]), (tlv::ERROR, &[2])]));
        }
        let answer = server_proof(&client, &proof, &key);
        self.reply(
            200,
            &tlv::encode(&[(tlv::STATE, &[4]), (tlv::PROOF, &answer)]),
        )?;
        self.secure = Some(Secure::new(&key)?.reversed());
        self.secret = key;
        self.password_proved = true;
        Some(())
    }

    fn pair_verify(&mut self, request: &Request, controller: &mut Option<Vec<u8>>) -> Option<()> {
        let theirs = tlv::get(&request.body, tlv::PUBLIC_KEY)?;
        let screen = self.wants_screen_pairing();
        assert_eq!(request.head.contains("X-Apple-HKP: 5"), screen);
        assert_eq!(request.head.contains("X-Apple-PD: 1"), screen);
        let secret = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new()).ok()?;
        let public = secret.compute_public_key().ok()?.as_ref().to_vec();
        let shared = agree_ephemeral(secret, &UnparsedPublicKey::new(&X25519, &theirs), |s| {
            s.to_vec()
        })
        .ok()?;
        let key = derive(
            &shared,
            b"Pair-Verify-Encrypt-Salt",
            b"Pair-Verify-Encrypt-Info",
        )?;
        let signature = tv_key().sign(&[&public[..], TV_ID, &theirs].concat());
        let inner = tlv::encode(&[
            (tlv::IDENTIFIER, TV_ID),
            (tlv::SIGNATURE, signature.as_ref()),
        ]);
        let sealed = hap::seal(&key, b"PV-Msg02", &inner)?;
        self.reply(
            200,
            &tlv::encode(&[
                (tlv::STATE, &[2]),
                (tlv::PUBLIC_KEY, &public),
                (tlv::ENCRYPTED, &sealed),
            ]),
        )?;
        let m3 = self.read()?.body;
        let inner = hap::open(&key, b"PV-Msg03", &tlv::get(&m3, tlv::ENCRYPTED)?)?;
        let id = tlv::get(&inner, tlv::IDENTIFIER)?;
        let known = controller.as_ref().is_some_and(|controller| {
            hap::verify_signature(
                controller,
                &[&theirs[..], &id, &public].concat(),
                &tlv::get(&inner, tlv::SIGNATURE).unwrap_or_default(),
            )
        });
        if !known {
            return self.reply(200, &tlv::encode(&[(tlv::STATE, &[4]), (tlv::ERROR, &[2])]));
        }
        self.reply(200, &tlv::encode(&[(tlv::STATE, &[4])]))?;
        self.secure = Some(Secure::new(&shared)?.reversed());
        self.secret = shared;
        Some(())
    }

    fn setup(&mut self, request: &Request, sockets: &mut Option<(UdpSocket, u16)>) -> Option<()> {
        let body = bplist::decode(&request.body)?;
        let _ = self.tx.send(Seen::Setup(body.clone()));
        let streams = body.get("streams").map(Value::array).unwrap_or_default();
        if self.behaviour.stream_first && streams.is_empty() {
            self.reply(501, &[])?;
            return None;
        }
        let mut answer = Vec::new();
        if let Some(port) = body.get("timingPort").and_then(Value::int) {
            answer.push((
                "eventPort".to_owned(),
                Value::Int(self.events(false)?.into()),
            ));
            if !self.behaviour.silent_clock {
                let clock = UdpSocket::bind("127.0.0.1:0").ok()?;
                let own = clock.local_addr().ok()?.port();
                answer.push(("timingPort".to_owned(), Value::Int(own.into())));
                self.ask_time(clock, port as u16);
            }
        }
        if body.get("timingPeerInfo").is_some() {
            let tv = self.behaviour.apple_tv;
            let later = tv == Some(AppleTv::ClockLater);
            answer.push((
                "eventPort".to_owned(),
                Value::Int(self.events(later)?.into()),
            ));
            if tv != Some(AppleTv::NoClock) {
                let id = if later { 0 } else { CLOCK_ID };
                answer.push((
                    "timingPeerInfo".to_owned(),
                    dict([("ClockID", Value::Int(id))]),
                ));
            }
        }
        let mut accepted = Vec::new();
        for stream in streams {
            if stream.get("type")?.int()? == 130 {
                accepted.push(dict([
                    ("type", Value::Int(130)),
                    ("streamID", Value::Int(3)),
                ]));
                continue;
            }
            let id = stream.get("streamConnectionID")?.int()?;
            let (kind, ports) = match stream.get("type")?.int()? {
                96 => {
                    let Value::Data(key) = stream.get("shk")? else {
                        return None;
                    };
                    let control = stream.get("controlPort")?.int()? as u16;
                    (96, self.sound(key.as_slice().try_into().ok()?, control)?)
                }
                kind => (kind, (self.video(id)?, 0)),
            };
            accepted.push(dict([
                ("type", Value::Int(kind)),
                ("dataPort", Value::Int(ports.0.into())),
                ("controlPort", Value::Int(ports.1.into())),
            ]));
        }
        let _ = sockets;
        answer.push(("streams".to_owned(), Value::Array(accepted)));
        self.reply(200, &bplist::encode(&Value::Dict(answer)))
    }

    fn command(&mut self, request: &Request) -> Option<()> {
        let outer = bplist::decode(&request.body)?;
        let Value::Data(data) = outer.get("params")?.get("data")? else {
            return None;
        };
        let command = bplist::decode(data)?;
        let starts = command.get("type")?.text()? == "setRate";
        let _ = self.tx.send(Seen::Command(request.head.clone(), command));
        self.reply(200, &[])?;
        if starts {
            let last = if self.behaviour.never_plays {
                "stopped"
            } else {
                "playing"
            };
            for state in ["loading", last] {
                let event =
                    bplist::dictionary([("type", "playbackState".into()), ("name", state.into())]);
                let body = bplist::dictionary([("params", dict([("data", Value::Data(event))]))]);
                let _ = self.pushes.as_ref()?.send(body);
            }
        }
        Some(())
    }

    fn ask_time(&self, clock: UdpSocket, port: u16) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut request = [0u8; 32];
            request[..4].copy_from_slice(&[0x80, 0xD2, 0, 7]);
            request[24..].copy_from_slice(&[7; 8]);
            let _ = clock.send_to(&request, ("127.0.0.1", port));
            let mut buffer = [0u8; 64];
            while let Ok((read, _)) = clock.recv_from(&mut buffer) {
                if buffer[1] == 0xD3 {
                    let _ = tx.send(Seen::Clock(buffer[..read].to_vec()));
                    return;
                }
            }
        });
    }

    /// Sends one request on the event channel and reports the answer.
    fn events(&mut self, names_clock: bool) -> Option<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        let (tx, mut channel) = (self.tx.clone(), Secure::events(&self.secret)?.reversed());
        let (pushes, later) = mpsc::channel::<Vec<u8>>();
        self.pushes = Some(pushes);
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let body = if names_clock {
                bplist::dictionary([
                    ("type", "updateTimingPeerInfo".into()),
                    ("timingPeerInfo", dict([("ClockID", Value::Int(CLOCK_ID))])),
                ])
            } else {
                b"abc".to_vec()
            };
            let mut request = format!(
                "POST /command RTSP/1.0\r\nCSeq: 31\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes();
            request.extend_from_slice(&body);
            socket.write_all(&channel.seal(&request)).unwrap();
            let mut chunk = [0u8; 1024];
            let read = socket.read(&mut chunk).unwrap();
            let answer = channel.open(&chunk[..read]).unwrap();
            let _ = tx.send(Seen::Event(String::from_utf8(answer).unwrap()));
            for body in later {
                let mut request = format!(
                    "POST /command RTSP/1.0\r\nCSeq: 32\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                request.extend_from_slice(&body);
                if socket.write_all(&channel.seal(&request)).is_err() {
                    return;
                }
            }
            let _ = socket.read(&mut chunk);
        });
        Some(port)
    }

    fn video(&self, id: u64) -> Option<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        let salt = format!("DataStream-Salt{id}");
        let key = derive(
            &self.secret,
            salt.as_bytes(),
            b"DataStream-Output-Encryption-Key",
        )?;
        let (tx, hang_up) = (self.tx.clone(), self.behaviour.hang_up);
        thread::spawn(move || {
            let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key).unwrap());
            let (mut socket, _) = listener.accept().unwrap();
            let (mut head, mut frames) = ([0u8; video::HEADER], 0);
            while socket.read_exact(&mut head).is_ok() {
                let size = u32::from_le_bytes(head[..4].try_into().unwrap());
                let mut body = vec![0u8; size as usize];
                socket.read_exact(&mut body).unwrap();
                if head[4] == video::FRAME {
                    body = key
                        .open_in_place(video::nonce(frames), Aad::from(head), &mut body)
                        .expect("picture sealed with another key")
                        .to_vec();
                    frames += 1;
                    let timeline = u64::from_le_bytes(head[40..48].try_into().unwrap());
                    let _ = tx.send(Seen::Timeline(timeline));
                }
                let time = u64::from_le_bytes(head[8..16].try_into().unwrap());
                let _ = tx.send(Seen::Video(head[4], time, head[5] == 0x10, body));
                if hang_up && frames == 1 {
                    return;
                }
            }
        });
        Some(port)
    }

    /// Takes sound, losing packet 20 and asking for it again.
    fn sound(&self, key: [u8; 32], sender: u16) -> Option<(u16, u16)> {
        let data = UdpSocket::bind("127.0.0.1:0").ok()?;
        let control = UdpSocket::bind("127.0.0.1:0").ok()?;
        let ports = (
            data.local_addr().ok()?.port(),
            control.local_addr().ok()?.port(),
        );
        let ask = control.try_clone().ok()?;
        let tx = self.tx.clone();
        let read = move |tx: &mpsc::Sender<Seen>, packet: &[u8]| {
            let samples = audio::tests::open(&key, packet).expect("sound sealed with another key");
            let _ = tx.send(Seen::Sound(packet.to_vec(), samples));
        };
        let again = tx.clone();
        thread::spawn(move || {
            let mut buffer = [0u8; 2048];
            while let Ok((size, _)) = data.recv_from(&mut buffer) {
                if buffer[2..4] == [0, 20] {
                    let request = [0x80, 0xD5, 0, 1, 0, 20, 0, 1];
                    let _ = ask.send_to(&request, ("127.0.0.1", sender));
                } else {
                    read(&tx, &buffer[..size]);
                }
            }
        });
        thread::spawn(move || {
            let mut buffer = [0u8; 2048];
            while let Ok((size, _)) = control.recv_from(&mut buffer) {
                if buffer[1] == 0xD6 {
                    read(&again, &buffer[4..size]);
                } else {
                    let _ = again.send(Seen::Sync(buffer[..size].to_vec()));
                }
            }
        });
        Some(ports)
    }
}

fn keyframe() -> Vec<u8> {
    let sps = "67640028acb403c0113f2e0220000003002000000641e30654";
    let mut unit = vec![0, 0, 0, 1];
    unit.extend(
        (0..sps.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&sps[i..i + 2], 16).unwrap()),
    );
    unit.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0, 0, 1, 0x65, 1, 2, 3]);
    unit
}

const PICTURE: [u8; 7] = [0, 0, 0, 1, 0x41, 9, 9];

fn adts(data: &[u8]) -> Vec<&[u8]> {
    let (mut frames, mut rest) = (Vec::new(), data);
    while rest.len() > 7 {
        let length =
            usize::from(rest[3] & 3) << 11 | usize::from(rest[4]) << 3 | usize::from(rest[5] >> 5);
        let (frame, tail) = rest.split_at(length);
        frames.push(frame);
        rest = tail;
    }
    frames
}

#[test]
fn pairs_with_a_code_and_sends_pictures_and_sound() {
    let tv = Tv::start(Behaviour::default());
    let error = start(tv.address, None, None).err().unwrap();
    assert_eq!(error.code, ErrorCode::PairingRequired);
    let wrong = pair_start(tv.address).unwrap().finish("0000").unwrap_err();
    assert_eq!(wrong.code, ErrorCode::ReceiverRejected);

    // The saved text is all that is needed later.
    let credentials = Credentials::decode(&tv.pair().encode()).unwrap();
    let mirroring = start(tv.address, Some(&credentials), None).unwrap();
    assert!(mirroring.has_sound());
    assert!(mirroring.take_keyframe_request());
    assert!(!mirroring.take_keyframe_request());
    let session = tv.wait(|seen| match seen {
        Seen::Setup(body) => Some(body),
        _ => None,
    });
    assert_eq!(session.get("timingProtocol").unwrap().text(), Some("NTP"));
    assert_eq!(session.get("name").unwrap().text(), Some("Tabloza UnyCast"));

    // Before a keyframe nothing goes, and one is asked for.
    let (began, base) = (clock::now(), 7_000_000);
    assert!(mirroring.send_video(&PICTURE, base));
    assert!(mirroring.take_keyframe_request());
    let mut sound = adts(TONE).into_iter().enumerate();
    for n in 0..30u64 {
        let pts = base + n * 40_000;
        if n > 0 {
            thread::sleep(Duration::from_millis(40));
        }
        let unit = if n == 0 { keyframe() } else { PICTURE.to_vec() };
        assert!(mirroring.send_video(&unit, pts));
        for (at, frame) in sound.by_ref().take(2) {
            let at = base + at as u64 * 1024 * 1_000_000 / 48_000;
            assert!(mirroring.send_audio(frame, at));
        }
    }
    assert_eq!(mirroring.status().unwrap(), PlaybackState::Playing);

    let (mut codec, mut pictures, mut syncs, mut packets) =
        (None, Vec::new(), Vec::new(), Vec::new());
    let (mut clock_read, mut event) = (false, false);
    tv.wait(|seen| {
        match seen {
            Seen::Video(video::CODEC, time, _, body) => codec = Some((time, body)),
            Seen::Video(video::FRAME, time, key, body) => pictures.push((time, key, body)),
            Seen::Sync(sync) => syncs.push(sync),
            Seen::Sound(packet, samples) => packets.push((packet, samples)),
            Seen::Clock(reply) => {
                assert_eq!(reply[8..16], [7; 8]);
                clock_read = true;
            }
            Seen::Event(answer) => {
                assert!(answer.starts_with("RTSP/1.0 200 OK\r\nCSeq: 31\r\n"));
                event = true;
            }
            _ => {}
        }
        (pictures.len() == 30 && packets.len() > 100 && clock_read && event).then_some(())
    });
    assert_eq!(mirroring.stop().unwrap(), StopOutcome::Stopped);
    assert_eq!(
        mirroring.stop().unwrap(),
        StopOutcome::Stopped,
        "idempotent"
    );
    assert!(!mirroring.send_video(&PICTURE, base + 9_000_000));
    assert_eq!(mirroring.status().unwrap(), PlaybackState::Idle);
    tv.wait(|seen| {
        matches!(seen, Seen::Request(head) if head.starts_with("TEARDOWN")).then_some(())
    });

    // Pictures: the codec packet has the time of the keyframe, each one is due 250 ms after.
    let (time, record) = codec.unwrap();
    assert_eq!(record[..4], [1, 0x64, 0, 0x28]);
    assert_eq!((pictures[0].0, pictures[0].1), (time, true));
    assert_eq!(pictures[0].2, [0, 0, 0, 4, 0x65, 1, 2, 3]);
    assert_eq!(pictures[1].2, [0, 0, 0, 3, 0x41, 9, 9]);
    let seconds = |fixed: u64| fixed as f64 / (1u64 << 32) as f64;
    let expected = began as f64 / 1e9 + 0.25;
    assert!((seconds(time) - expected).abs() < 0.2);
    // A busy machine may push a few late: most of them keep their distance.
    let regular = pictures
        .windows(2)
        .filter(|pair| (seconds(pair[1].0) - seconds(pair[0].0) - 0.04).abs() < 0.02)
        .count();
    assert!(regular >= 20, "{regular} of 29");

    // Sound: a sync places it with the pictures, the lost packet came again, the tone is intact.
    packets.sort_by_key(|(packet, _)| u16::from_be_bytes([packet[2], packet[3]]));
    for (n, (packet, _)) in packets.iter().enumerate() {
        assert_eq!(usize::from(u16::from_be_bytes([packet[2], packet[3]])), n);
    }
    let sync = &syncs[0];
    assert_eq!(sync[0], 0x90);
    let word = |at: usize| u32::from_be_bytes(sync[at..at + 4].try_into().unwrap());
    assert_eq!(word(16).wrapping_sub(word(4)), 11_025, "250 ms");
    let played = u64::from_be_bytes(sync[8..16].try_into().unwrap());
    let first = seconds(played) - 2_208_988_800.0;
    let late = first - (seconds(time) - 0.25);
    assert!(
        (0.0..0.5).contains(&late),
        "first sound {late} s after the picture"
    );
    let samples: Vec<f64> = packets[20..100]
        .iter()
        .flat_map(|(_, samples)| samples.iter().map(|s| f64::from(s[0])))
        .collect();
    let crossings = samples
        .windows(2)
        .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
        .count();
    let hertz = crossings as f64 * f64::from(audio::RATE) / samples.len() as f64;
    assert!((hertz - 1000.0).abs() < 5.0, "{hertz} Hz");
    let peak = samples.iter().fold(0f64, |max, s| max.max(s.abs()));
    assert!(peak > 5000.0, "peak {peak}");
}

#[test]
fn tries_the_other_order_when_the_tv_refuses_the_first() {
    let tv = Tv::start(Behaviour {
        stream_first: true,
        ..Default::default()
    });
    let mirroring = start(tv.address, Some(&tv.pair()), None).unwrap();
    assert!(mirroring.has_sound());
    assert!(mirroring.send_video(&keyframe(), 0));
    tv.wait(|seen| matches!(seen, Seen::Video(video::FRAME, ..)).then_some(()));
    mirroring.stop().unwrap();
}

#[test]
fn reports_a_tv_that_ends_the_session() {
    let tv = Tv::start(Behaviour {
        hang_up: true,
        ..Default::default()
    });
    let mirroring = start(tv.address, Some(&tv.pair()), None).unwrap();
    assert!(mirroring.send_video(&keyframe(), 0));
    let deadline = Instant::now() + Duration::from_secs(5);
    while mirroring.status().unwrap() != PlaybackState::Idle {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!mirroring.send_video(&PICTURE, 40_000));
    assert_eq!(mirroring.stop().unwrap(), StopOutcome::AlreadyIdle);
}

#[test]
fn says_when_the_tv_cannot_read_the_clock() {
    let tv = Tv::start(Behaviour {
        silent_clock: true,
        ..Default::default()
    });
    let mut mirroring = start(tv.address, Some(&tv.pair()), None).unwrap();
    assert_eq!(mirroring.status().unwrap(), PlaybackState::Loading);
    mirroring.started -= CLOCK_GRACE;
    let error = mirroring.status().unwrap_err();
    assert_eq!(error.code, ErrorCode::NetworkUnreachable);
}

#[test]
fn leaves_older_fairplay_receivers_alone() {
    let tv = Tv::start(Behaviour {
        fairplay: true,
        ..Default::default()
    });
    let error = start(tv.address, Some(&tv.pair()), None).err().unwrap();
    assert_eq!(error.code, ErrorCode::UnsupportedMode);
}

#[test]
fn mirrors_to_a_mac_that_announces_fairplay() {
    let tv = Tv::start(Behaviour {
        mac: true,
        ..Default::default()
    });
    let mirroring = start(tv.address, Some(&tv.pair()), None).unwrap();
    assert_eq!(mirroring.status().unwrap(), PlaybackState::Loading);
    let session = tv.wait(|seen| match seen {
        Seen::Setup(body) => Some(body),
        _ => None,
    });
    assert_eq!(session.get("timingProtocol").unwrap().text(), Some("NTP"));
}

#[test]
fn says_which_setting_keeps_us_out() {
    let tv = Tv::start(Behaviour {
        mac: true,
        closed: true,
        ..Default::default()
    });
    let error = start(tv.address, None, None).err().unwrap();
    assert_eq!(error.code, ErrorCode::PairingRequired);
    let error = pair_start(tv.address).err().unwrap();
    assert_eq!(error.code, ErrorCode::ReceiverRejected);
    assert!(error.message.contains("Chiunque utilizzi la stessa rete"));
}

#[test]
fn asks_a_mac_only_once_when_declined() {
    let tv = Tv::start(Behaviour {
        mac: true,
        declined: true,
        ..Default::default()
    });
    let error = start(tv.address, Some(&tv.pair()), None).err().unwrap();
    assert_eq!(error.code, ErrorCode::ReceiverRejected);
    let setups = tv
        .seen
        .try_iter()
        .filter(|seen| matches!(seen, Seen::Request(head) if head.starts_with("SETUP")))
        .count();
    assert_eq!(setups, 1);
}

#[test]
fn says_an_apple_tv_may_want_fairplay() {
    let tv = Tv::start(Behaviour {
        apple_tv: Some(AppleTv::ClockAtOnce),
        declined: true,
        ..Default::default()
    });
    let error = start(tv.address, Some(&tv.pair()), None).err().unwrap();
    assert_eq!(error.code, ErrorCode::ReceiverRejected);
    assert!(error.message.contains("FairPlay"), "{}", error.message);
}

fn apple_tv(kind: AppleTv) -> Tv {
    Tv::start(Behaviour {
        apple_tv: Some(kind),
        ..Default::default()
    })
}

#[test]
fn dates_pictures_and_sound_on_an_apple_tvs_clock() {
    for kind in [AppleTv::ClockAtOnce, AppleTv::ClockLater] {
        let tv = apple_tv(kind);
        let mirroring = start(tv.address, Some(&tv.pair()), None).unwrap();
        let session = tv.wait(|seen| match seen {
            Seen::Setup(body) => Some(body),
            _ => None,
        });
        assert_eq!(session.get("timingProtocol").unwrap().text(), Some("PTP"));
        assert!(session.get("timingPort").is_none());
        // Sound follows the first picture sent. Nobody asks for our time, and that is no error.
        mirroring.send_video(&keyframe(), 7_000_000);
        let deadline = Instant::now() + Duration::from_secs(5);
        while mirroring.status().unwrap() != PlaybackState::Playing {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        for (n, frame) in adts(TONE).into_iter().take(8).enumerate() {
            mirroring.send_audio(frame, 7_000_000 + n as u64 * 21_333);
        }
        let (mut timeline, mut due, mut sync) = (None, None, None);
        tv.wait(|seen| {
            match seen {
                Seen::Timeline(id) => timeline = Some(id),
                Seen::Video(video::FRAME, time, ..) => due = Some(time >> 32),
                Seen::Sync(packet) => sync = Some(packet),
                _ => {}
            }
            (due.is_some() && sync.is_some()).then_some(())
        });
        assert_eq!(timeline, Some(CLOCK_ID));
        // The simulated clock stands still: the first answer dates it best.
        let expected = CLOCK_MS / 1000;
        assert!((expected..expected + 10).contains(&due.unwrap()));
        let sync = sync.unwrap();
        assert_eq!((sync.len(), sync[1]), (28, 0xD7));
        assert_eq!(sync[20..], CLOCK_ID.to_be_bytes());
    }
}

#[test]
fn lends_its_clock_to_an_apple_tv_that_names_none() {
    let tv = apple_tv(AppleTv::NoClock);
    let mirroring = start(tv.address, Some(&tv.pair()), None).unwrap();
    let mut protocols = Vec::new();
    tv.wait(|seen| {
        if let Seen::Setup(body) = &seen
            && let Some(protocol) = body.get("timingProtocol").and_then(Value::text)
        {
            protocols.push(protocol.to_owned());
        }
        matches!(seen, Seen::Clock(_)).then_some(())
    });
    assert_eq!(protocols[..2], ["PTP", "NTP"]);
    mirroring.send_video(&keyframe(), 7_000_000);
    let timeline = tv.wait(|seen| match seen {
        Seen::Timeline(id) => Some(id),
        _ => None,
    });
    assert_eq!(timeline, 0);
}

#[test]
fn pairs_with_an_apple_tv_as_a_sender_of_its_screen() {
    let text = apple_tv(AppleTv::ClockAtOnce).pair().encode();
    assert!(text.ends_with(":screen"));
    let tv = apple_tv(AppleTv::OldPairing);
    let credentials = tv.pair();
    assert!(!credentials.encode().ends_with(":screen"));
    start(tv.address, Some(&credentials), None).unwrap();
}

#[test]
fn plays_a_url_from_the_queue_of_an_apple_tv() {
    let tv = apple_tv(AppleTv::ClockAtOnce);
    let credentials = tv.pair();
    let url = "http://127.0.0.1:9/live.m3u8";
    let playing = queue::start(tv.address, Some(&credentials), url).unwrap();
    assert_eq!(playing.status().unwrap(), PlaybackState::Playing);
    let (mut setups, mut commands) = (Vec::new(), Vec::new());
    tv.wait(|seen| {
        match seen {
            Seen::Setup(body) => setups.push(body),
            Seen::Command(head, command) => commands.push((head, command)),
            _ => {}
        }
        (commands.len() == 4).then_some(())
    });
    assert!(
        setups
            .iter()
            .all(|s| s.get("isScreenMirroringSession").is_none())
    );
    assert_eq!(
        setups[0].get("isRemoteControlOnly"),
        Some(&Value::Bool(true))
    );
    assert_eq!(setups[1].get("timingProtocol").unwrap().text(), Some("NTP"));
    for (head, _) in &commands {
        assert!(head.starts_with("POST /command HTTP/1.1"));
        assert!(head.contains("X-Apple-StreamID: 3\r\n"));
    }
    let item = commands[0].1.get("item").unwrap();
    assert_eq!(item.get("Content-Location").unwrap().text(), Some(url));
    assert_eq!(commands[3].1.get("type").unwrap().text(), Some("setRate"));
    assert_eq!(playing.stop().unwrap(), StopOutcome::Stopped);
    assert_eq!(playing.stop().unwrap(), StopOutcome::Stopped);
    assert_eq!(playing.status().unwrap(), PlaybackState::Idle);
}

/// A recent Apple TV gets the live playlist; one that does not show it gets the screen.
#[test]
fn an_apple_tv_gets_the_playlist_then_the_screen() {
    for never_plays in [false, true] {
        let tv = Tv::start(Behaviour {
            apple_tv: Some(AppleTv::ClockAtOnce),
            never_plays,
            ..Default::default()
        });
        let endpoint = samsung_endpoint(&tv);
        let stream = unycast::Stream::start(Default::default()).unwrap();
        for n in 0..5 {
            stream.push_video(&keyframe(), n * 2_000_000, true).unwrap();
        }
        let options = unycast::CastOptions {
            airplay_credentials: Some(tv.pair().encode()),
            ..Default::default()
        };
        let mut session = unycast::mirror_with(&endpoint, &stream, options).unwrap();
        let (mut url, mut screen) = (None, false);
        for seen in tv.seen.try_iter() {
            match seen {
                Seen::Command(_, command) => {
                    if let Some(item) = command.get("item").and_then(|i| i.get("Content-Location"))
                    {
                        url = item.text().map(str::to_owned);
                    }
                }
                Seen::Setup(body) => screen |= body.get("isScreenMirroringSession").is_some(),
                _ => {}
            }
        }
        assert!(url.unwrap().ends_with("/live.m3u8"));
        assert_eq!(screen, never_plays);
        assert_eq!(session.stop().unwrap(), unycast::StopOutcome::Stopped);
    }
}

#[test]
fn changes_clock_then_gives_up_when_the_video_does_not_show() {
    let tv = Tv::start(Behaviour {
        apple_tv: Some(AppleTv::ClockAtOnce),
        never_plays: true,
        ..Default::default()
    });
    let url = "http://127.0.0.1:9/live.m3u8";
    let error = queue::start(tv.address, Some(&tv.pair()), url)
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::ReceiverRejected);
    let clocks: Vec<_> = tv
        .seen
        .try_iter()
        .filter_map(|seen| match seen {
            Seen::Setup(body) => Some(body.get("timingProtocol")?.text()?.to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(clocks, ["None", "NTP", "None", "PTP"]);
}

fn with_password(password: &str) -> Access<'_> {
    Access {
        password: Some(password),
        ..Default::default()
    }
}

#[test]
fn enters_with_the_password_right_after_a_wrong_one() {
    let tv = Tv::start(Behaviour {
        mac: true,
        password: Some("caffè #1, lunga più di 16"),
        ..Default::default()
    });
    let error = start(tv.address, None, None).err().unwrap();
    assert_eq!(error.code, ErrorCode::PasswordRequired);
    let error = start(tv.address, with_password("segreta"), None)
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::ReceiverRejected);
    let access = with_password("caffè #1, lunga più di 16");
    let mirroring = start(tv.address, access, None).unwrap();
    assert!(mirroring.has_sound());
}

#[test]
fn a_saved_pairing_does_not_replace_the_password() {
    let tv = Tv::start(Behaviour {
        password: Some("segreta"),
        ..Default::default()
    });
    let credentials = tv.pair();
    let error = start(tv.address, Some(&credentials), None).err().unwrap();
    assert_eq!(error.code, ErrorCode::PasswordRequired);
    let access = Access {
        credentials: Some(&credentials),
        password: Some("segreta"),
    };
    assert!(start(tv.address, access, None).is_ok());
}

#[test]
fn ignores_a_password_the_receiver_no_longer_wants() {
    let tv = Tv::start(Behaviour::default());
    let credentials = tv.pair();
    let access = Access {
        credentials: Some(&credentials),
        password: Some("segreta"),
    };
    assert!(start(tv.address, access, None).is_ok());
}

#[test]
fn asks_to_pair_again_when_the_tv_forgot_the_pairing() {
    let credentials = Tv::start(Behaviour::default()).pair();
    let other = Tv::start(Behaviour::default());
    let error = start(other.address, Some(&credentials), None)
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::PairingRequired);
}

#[test]
fn drops_late_pictures_up_to_the_next_keyframe() {
    let queue = Queue::default();
    let picture = |unit: &[u8]| Picture::from_annexb(unit).unwrap();
    assert!(!queue.push(picture(&PICTURE), 0, 0));
    assert!(queue.push(picture(&keyframe()), 0, 0));
    assert!(queue.push(picture(&PICTURE), 40, 40));
    let late = MAX_LATE + 1;
    assert!(!queue.push(picture(&PICTURE), late, late));
    assert!(queue.next(Duration::ZERO).is_none());
    assert!(queue.push(picture(&keyframe()), late, late));
    assert!(queue.next(Duration::ZERO).unwrap().0.keyframe);
}

#[test]
fn reads_feature_bits() {
    let samsung = parse_features(SAMSUNG).unwrap();
    assert_eq!(samsung, 0x038B_CF46_007F_8AD0);
    assert!(supported_by(samsung));
    assert!(supported_by(parse_features(MAC).unwrap()));
    let apple_tv_4k = parse_features("0x4A7FDFD5,0x3C177FDE").unwrap();
    assert!(supported_by(apple_tv_4k));
    let apple_tv_3 = parse_features("0x5A7FFFF7,0x1E").unwrap();
    assert!(!supported_by(apple_tv_3));
    let speaker = parse_features("0x445F8A00,0x1C340").unwrap();
    assert!(!supported_by(speaker), "speaker");
    assert!(parse_features("x").is_none());
}

fn samsung_endpoint(tv: &Tv) -> unycast::Endpoint {
    unycast::Endpoint {
        protocol: unycast::Protocol::AirPlay,
        id: "tv".into(),
        address: tv.address,
        description_url: None,
        // As discovery reports it: no video from a URL, mirroring to be tried.
        capabilities: vec![unycast::Capability {
            mode: unycast::Mode::Media,
            support: unycast::Support::Unsupported,
            audio: None,
            reason: None,
        }],
    }
}

/// The path a host application takes: pair, then mirror a `Stream`, without waiting for HLS.
#[test]
fn mirrors_a_stream_through_the_public_api() {
    let tv = Tv::start(Behaviour::default());
    let endpoint = samsung_endpoint(&tv);
    let stream = unycast::Stream::start(Default::default()).unwrap();
    let error = unycast::mirror(&endpoint, &stream).err().unwrap();
    assert_eq!(error.code, unycast::ErrorCode::PairingRequired);

    let pairing = unycast::airplay_pair_start(&endpoint).unwrap();
    let options = unycast::CastOptions {
        airplay_credentials: Some(pairing.finish("4821").unwrap().encode()),
        target_delay_ms: Some(400),
        ..Default::default()
    };
    let mut session = unycast::mirror_with(&endpoint, &stream, options).unwrap();
    let mut sound = adts(TONE).into_iter();
    let (mut asked, mut key) = (false, false);
    for n in 0..25u64 {
        let unit = if key { keyframe() } else { PICTURE.to_vec() };
        stream.push_video(&unit, n * 40_000, key).unwrap();
        key = stream.take_keyframe_request();
        asked |= key;
        if let Some(frame) = sound.next() {
            stream.push_audio(frame, n * 40_000).unwrap();
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(asked, "the host is told to produce a keyframe");
    let (mut picture, mut sample) = (false, false);
    tv.wait(|seen| {
        picture |= matches!(seen, Seen::Video(video::FRAME, _, true, _));
        sample |= matches!(seen, Seen::Sound(..));
        (picture && sample).then_some(())
    });
    assert_eq!(session.status().unwrap(), unycast::PlaybackState::Playing);
    assert_eq!(session.stop().unwrap(), unycast::StopOutcome::Stopped);
    assert_eq!(session.stop().unwrap(), unycast::StopOutcome::Stopped);
    stream.push_video(&keyframe(), 2_000_000, true).unwrap();
}
