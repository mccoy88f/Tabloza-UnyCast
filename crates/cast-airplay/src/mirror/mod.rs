//! Screen mirroring to TVs with AirPlay 2 built in (Samsung, LG, TCL, Roku and others): each
//! picture and its sound go straight to the receiver with the time to play them.
//!
//! The session is set up with RTSP requests on the encrypted control connection: the session
//! itself with NTP timing, a sound stream (type 96) and a video stream (type 110). Video goes
//! over TCP, sound over UDP. The receiver reads our clock over UDP, so incoming UDP must be
//! allowed. Macs announce FairPlay yet take the same session without it, once someone accepts
//! the request on their screen. Recent Apple TVs announce the same features and can get the same
//! session, not tried on a real one yet (see `queue` for what they get first); older ones, without HomeKit pairing, are refused.
//!
//! Protocol details follow the MirrorBridge project (see THIRD_PARTY_NOTICES).

mod audio;
mod clock;
pub mod queue;
mod video;

use crate::bplist::{self, Value, dict};
use crate::secure::{Secure, derive};
use crate::{
    Connection, Credentials, Rtsp, device_id, internal, new_session_id, password_required,
    rejected, unreachable, wants_password,
};
use audio::Sound;
use cast_core::{CastError, ErrorCode, PlaybackState, StopOutcome};
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use video::{Parameters, Picture, Sealer};

const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const FEEDBACK_EVERY: Duration = Duration::from_secs(2);
const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);
/// How often threads blocked on a socket look at the stop flag.
const POLL: Duration = Duration::from_millis(250);
/// A receiver that cannot read our clock shows nothing.
const CLOCK_GRACE: Duration = Duration::from_secs(10);
/// How long the receiver may take to name its own clock.
const CLOCK_NAME_WAIT: Duration = Duration::from_secs(2);
/// Pictures this late are dropped up to the next keyframe.
const MAX_LATE: u64 = 1_000_000_000;
/// Small kernel buffer: a slow receiver must show up here, not as seconds of queued video.
const SEND_BUFFER: usize = 128 * 1024;
/// UDP ports tried first, so that one firewall rule can name them.
const UDP_PORTS: std::ops::Range<u16> = 7880..7890;

const FEATURE_SCREEN: u64 = 1 << 7;
const FEATURE_FAIRPLAY: u64 = 1 << 14;
const FEATURE_PTP: u64 = 1 << 41;
const FEATURE_HOMEKIT_PAIRING: u64 = 1 << 46;

/// Delay between capture and playback when the host names none.
pub const DEFAULT_DELAY: Duration = Duration::from_millis(250);
const DELAYS: std::ops::RangeInclusive<Duration> =
    Duration::from_millis(50)..=Duration::from_secs(2);

/// Whether a receiver may take screen mirroring without FairPlay: its feature bits do not ask
/// for it, or it has HomeKit pairing (Macs, recent Apple TVs), whose secret encrypts the video.
pub fn supported_by(features: u64) -> bool {
    features & FEATURE_SCREEN != 0 && (features & FEATURE_FAIRPLAY == 0 || apple(features))
}

/// Macs and recent Apple TVs.
pub(crate) fn apple(features: u64) -> bool {
    features & FEATURE_FAIRPLAY != 0 && features & FEATURE_HOMEKIT_PAIRING != 0
}

/// `MacBookAir10,1`, `Macmini9,1`, `Mac14,2`, `iMac21,1`.
fn is_mac(model: Option<&str>) -> bool {
    model.is_some_and(|model| model.starts_with("Mac") || model.starts_with("iMac"))
}

pub(crate) fn features(info: &Value) -> Option<u64> {
    match info.get("features")? {
        Value::Int(value) => Some(*value),
        Value::Text(text) => parse_features(text),
        _ => None,
    }
}

/// Feature bits as text, low word first: `0x7F8AD0,0x38BCF46`.
pub fn parse_features(text: &str) -> Option<u64> {
    let word = |part: &str| {
        let part = part.trim();
        let digits = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X"));
        u32::from_str_radix(digits.unwrap_or(part), 16).ok()
    };
    let (low, high) = match text.split_once(',') {
        Some((low, high)) => (word(low)?, word(high)?),
        None => (word(text)?, 0),
    };
    Some(u64::from(high) << 32 | u64::from(low))
}

fn trace(message: &str) {
    if crate::debugging() {
        eprintln!("[airplay] {message}");
    }
}

/// How the session ended by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The receiver closed it (remote control, another sender).
    Closed,
    /// The receiver stopped answering or taking video.
    Lost,
}

/// State shared by the session's threads.
#[derive(Default)]
struct Shared {
    stopped: AtomicBool,
    end: Mutex<Option<End>>,
    wake: Condvar,
    clock_requests: AtomicU64,
    timeline: clock::Timeline,
    keyframe_wanted: AtomicBool,
    pictures_sent: AtomicU64,
    /// What the receiver says of a video it plays from a URL.
    playback: Mutex<Option<PlaybackState>>,
}

impl Shared {
    fn over(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    fn finish(&self, end: End) {
        if !self.over() {
            trace(&format!(
                "session ended ({end:?}) after {} pictures, {} clock requests",
                self.pictures_sent.load(Ordering::Relaxed),
                self.clock_requests.load(Ordering::Relaxed)
            ));
        }
        if let Ok(mut guard) = self.end.lock()
            && !self.over()
        {
            guard.get_or_insert(end);
        }
        self.halt();
    }

    fn halt(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        // Taken so that a thread about to wait does not miss the wake-up.
        drop(self.end.lock());
        self.wake.notify_all();
    }

    fn playback(&self) -> Option<PlaybackState> {
        self.playback.lock().ok().and_then(|state| *state)
    }

    fn ended(&self) -> Option<End> {
        self.end.lock().ok().and_then(|end| *end)
    }

    /// Wait, or return true at once when the session is over.
    fn pause(&self, duration: Duration) -> bool {
        if let Ok(guard) = self.end.lock() {
            let _ = self
                .wake
                .wait_timeout_while(guard, duration, |_| !self.over());
        }
        self.over()
    }
}

/// Pictures waiting for the video connection.
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

struct QueueState {
    pictures: VecDeque<(Picture, u64)>,
    needs_keyframe: bool,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            pictures: VecDeque::new(),
            needs_keyframe: true,
        }
    }
}

impl Queue {
    /// Queue a picture due at `due`. Returns false when a keyframe is needed to go on.
    fn push(&self, picture: Picture, due: u64, now: u64) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return true;
        };
        if state
            .pictures
            .front()
            .is_some_and(|(_, oldest)| now > oldest + MAX_LATE)
        {
            trace("the receiver is too slow: pictures dropped until the next keyframe");
            state.pictures.clear();
            state.needs_keyframe = true;
        }
        if state.needs_keyframe && !picture.keyframe {
            return false;
        }
        state.needs_keyframe = false;
        state.pictures.push_back((picture, due));
        self.ready.notify_one();
        true
    }

    fn next(&self, wait: Duration) -> Option<(Picture, u64)> {
        let state = self.state.lock().ok()?;
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, wait, |state| state.pictures.is_empty())
            .ok()?;
        state.pictures.pop_front()
    }
}

/// Sound and the sockets it goes through.
struct SoundOutput {
    sound: Arc<Mutex<Sound>>,
    data: UdpSocket,
    control: UdpSocket,
    data_to: SocketAddr,
    control_to: SocketAddr,
}

/// A mirroring session. Dropping it closes the connections without telling the receiver.
pub struct Mirroring {
    shared: Arc<Shared>,
    queue: Arc<Queue>,
    mapper: Mutex<clock::PtsMapper>,
    delay: Duration,
    sound: Option<SoundOutput>,
    control: Arc<Mutex<Connection>>,
    video: TcpStream,
    uri: String,
    session: String,
    started: Instant,
    stopped: Mutex<Option<StopOutcome>>,
}

/// UDP sockets the receiver sends to: its clock requests, its requests for lost sound.
struct Ports {
    timing: UdpSocket,
    timing_port: u16,
    sound: UdpSocket,
    sound_port: u16,
}

impl Ports {
    fn bind(local: IpAddr) -> Result<Self, CastError> {
        let open = || -> Result<(UdpSocket, u16), CastError> {
            let socket = UDP_PORTS
                .chain(std::iter::once(0))
                .find_map(|port| UdpSocket::bind((local, port)).ok())
                .ok_or_else(internal)?;
            socket
                .set_read_timeout(Some(POLL))
                .map_err(|_| internal())?;
            let port = socket.local_addr().map_err(|_| internal())?.port();
            Ok((socket, port))
        };
        let (timing, timing_port) = open()?;
        let (sound, sound_port) = open()?;
        Ok(Self {
            timing,
            timing_port,
            sound,
            sound_port,
        })
    }
}

/// Order of the SETUP requests: receivers differ in the one they take.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    /// The session alone, then its streams.
    SessionFirst,
    /// The session together with its first stream.
    StreamFirst,
}

/// A SETUP the receiver took.
struct Accepted {
    connection: Connection,
    uri: String,
    session: String,
    video_id: u64,
    video_port: u16,
    /// Key, data port and control port of the sound stream.
    sound: Option<([u8; 32], u16, u16)>,
}

enum Refusal {
    /// The shape of the first request: worth trying the other order.
    Shape(CastError),
    /// Asked for the receiver's clock, it named none.
    NoClock,
    Final(CastError),
}

impl From<CastError> for Refusal {
    fn from(error: CastError) -> Self {
        Refusal::Final(error)
    }
}

/// What the user gave to enter a receiver.
#[derive(Clone, Copy, Default)]
pub struct Access<'a> {
    /// Saved pairing, for receivers that show a code.
    pub credentials: Option<&'a Credentials>,
    /// Password of the receiver, wanted at every session. Ignored if it asks for none.
    pub password: Option<&'a str>,
}

impl<'a> From<Option<&'a Credentials>> for Access<'a> {
    fn from(credentials: Option<&'a Credentials>) -> Self {
        Self {
            credentials,
            password: None,
        }
    }
}

/// Start mirroring. Without credentials only receivers that ask for no code accept; the others
/// report `PairingRequired`, or `PasswordRequired` if they are protected by a password.
pub fn start<'a>(
    address: SocketAddr,
    access: impl Into<Access<'a>>,
    delay: Option<Duration>,
) -> Result<Mirroring, CastError> {
    let mut access = access.into();
    // A password saved before the owner removed it must not lock the user out.
    if access.password.is_some() && wants_password(address) == Some(false) {
        access.password = None;
    }
    let delay = delay
        .unwrap_or(DEFAULT_DELAY)
        .clamp(*DELAYS.start(), *DELAYS.end());
    let shared = Arc::new(Shared::default());
    let result = open(address, access, delay, &shared);
    if result.is_err() {
        shared.halt();
    }
    result
}

fn connect(address: SocketAddr, access: Access) -> Result<Connection, CastError> {
    let mut connection = match access.password {
        Some(password) => Connection::with_password(address, password)?,
        None => Connection::authenticated(address, access.credentials).map_err(|error| {
            if error.code == ErrorCode::PairingRequired && wants_password(address) == Some(true) {
                password_required()
            } else {
                error
            }
        })?,
    };
    connection.rtsp = Some(Rtsp {
        dacp_id: format!("{:016X}", random_u64()?),
        active_remote: random_u64()? as u32,
    });
    Ok(connection)
}

fn open(
    address: SocketAddr,
    access: Access,
    delay: Duration,
    shared: &Arc<Shared>,
) -> Result<Mirroring, CastError> {
    let mut connection = connect(address, access)?;
    let info = connection.request("GET", "/info", &new_session_id()?, None, &[])?;
    let info = bplist::decode(&info.raw);
    let model = info
        .as_ref()
        .and_then(|info| info.get("model"))
        .and_then(Value::text);
    if let Some(features) = info.as_ref().and_then(features)
        && !supported_by(features)
    {
        return Err(if features & FEATURE_FAIRPLAY != 0 {
            fairplay()
        } else {
            unsupported()
        });
    }
    let local = connection.socket.local_addr().map_err(|_| internal())?.ip();
    let ports = Ports::bind(local)?;
    serve_clock(
        ports.timing.try_clone().map_err(|_| internal())?,
        address.ip(),
        shared.clone(),
    )?;
    let mut setup = Setup {
        address,
        credentials: access.credentials,
        delay,
        ports: &ports,
        shared,
        // Not on Macs: there the clock it names and the dates of its answers have different
        // origins, and pictures would never be due. They read ours without trouble.
        receiver_clock: info.as_ref().is_some_and(|info| {
            crate::apple_tv(info) && features(info).is_some_and(|f| f & FEATURE_PTP != 0)
        }),
    };
    shared.timeline.want(setup.receiver_clock);
    let mut first = setup.negotiate(connection, Order::SessionFirst);
    if matches!(first, Err(Refusal::NoClock)) {
        trace("the receiver does not name its clock: trying again with ours");
        setup.receiver_clock = false;
        shared.timeline.want(false);
        first = setup.negotiate(connect(address, access)?, Order::SessionFirst);
    }
    let mut accepted = match first {
        Ok(accepted) => accepted,
        // A Mac takes this order: it refuses when the request on its screen is declined or
        // expires (15 seconds), and trying again would only ask a second time.
        Err(Refusal::Shape(_)) if is_mac(model) => return Err(declined()),
        // The receiver may close the connection after a refusal: start again on a new one.
        Err(Refusal::Shape(_)) => setup
            .negotiate(connect(address, access)?, Order::StreamFirst)
            .map_err(|refusal| match refusal {
                // Paired and refused twice: on an Apple TV the missing piece is likely FairPlay.
                Refusal::Shape(_) if info.as_ref().is_some_and(crate::apple_tv) => {
                    apple_tv_refused()
                }
                Refusal::Shape(error) | Refusal::Final(error) => error,
                Refusal::NoClock => rejected(),
            })?,
        Err(Refusal::Final(error)) => return Err(error),
        Err(Refusal::NoClock) => return Err(rejected()),
    };

    let video = connect_video(SocketAddr::new(address.ip(), accepted.video_port))?;
    let secret = accepted.connection.shared.clone().ok_or_else(internal)?;
    let video_key = derive(
        &secret,
        format!("DataStream-Salt{}", accepted.video_id).as_bytes(),
        b"DataStream-Output-Encryption-Key",
    )
    .ok_or_else(internal)?;
    let sealer = Sealer::new(&video_key).ok_or_else(internal)?;

    let recorded = accepted.connection.request(
        "RECORD",
        &accepted.uri,
        &accepted.session,
        None,
        &[
            ("Session", &accepted.session),
            ("Range", "npt=0-"),
            ("RTP-Info", "seq=0;rtptime=0"),
        ],
    )?;
    if !(200..300).contains(&recorded.status) {
        return Err(refused(recorded.status));
    }
    accepted
        .connection
        .socket
        .set_read_timeout(Some(REQUEST_TIMEOUT))
        .map_err(|_| internal())?;

    let sound = match accepted.sound {
        Some((key, data_port, control_port)) => {
            let sound = Sound::new(&key, audio::samples_in(delay)).ok_or_else(internal)?;
            let sound = Arc::new(Mutex::new(sound));
            let resend = ports.sound.try_clone().map_err(|_| internal())?;
            serve_resends(resend, address.ip(), sound.clone(), shared.clone())?;
            let data = UdpSocket::bind((local, 0)).map_err(|_| internal())?;
            Some(SoundOutput {
                sound,
                data,
                control: ports.sound,
                data_to: SocketAddr::new(address.ip(), data_port),
                control_to: SocketAddr::new(address.ip(), control_port),
            })
        }
        None => None,
    };
    let queue = Arc::new(Queue::default());
    send_video(
        video.try_clone().map_err(|_| internal())?,
        sealer,
        queue.clone(),
        shared.clone(),
    )?;
    watch_video(video.try_clone().map_err(|_| internal())?, shared.clone())?;
    let control = Arc::new(Mutex::new(accepted.connection));
    send_feedback(control.clone(), accepted.session.clone(), shared.clone())?;
    shared.keyframe_wanted.store(true, Ordering::Relaxed);
    Ok(Mirroring {
        shared: shared.clone(),
        queue,
        mapper: Mutex::default(),
        delay,
        sound,
        control,
        video,
        uri: accepted.uri,
        session: accepted.session,
        started: Instant::now(),
        stopped: Mutex::new(None),
    })
}

struct Setup<'a> {
    address: SocketAddr,
    credentials: Option<&'a Credentials>,
    delay: Duration,
    ports: &'a Ports,
    shared: &'a Arc<Shared>,
    /// Use the receiver's clock (PTP) instead of having it read ours (NTP).
    receiver_clock: bool,
}

impl Setup<'_> {
    fn negotiate(&mut self, mut connection: Connection, order: Order) -> Result<Accepted, Refusal> {
        connection
            .socket
            .set_read_timeout(Some(SETUP_TIMEOUT))
            .map_err(|_| internal())?;
        let session = new_session_id()?;
        // Positive when read as a signed 64-bit number.
        let (sound_id, video_id) = (random_u64()? >> 1, random_u64()? >> 1);
        let uri = |id: u64| format!("rtsp://{}/{id}", self.address);
        let (sound_uri, video_uri) = (uri(sound_id), uri(video_id));
        let mut key = [0u8; 32];
        SystemRandom::new().fill(&mut key).map_err(|_| internal())?;
        let sound = self.sound_stream(sound_id, &key);
        let video = self.video_stream(video_id, &connection)?;
        let mut body = self.session_fields(&session, &connection)?;
        let mut answers = Vec::new();

        if order == Order::SessionFirst {
            body.push(("updateSessionRequest".into(), Value::Bool(false)));
            body.push(("combinedGetInfoWithControlSetup".into(), Value::Bool(true)));
        } else {
            body.push(("streams".into(), Value::Array(vec![sound.clone()])));
        }
        let mut events = false;
        let first = self.request(&mut connection, &sound_uri, &session, Value::Dict(body));
        let first = first.map_err(|(status, error)| match status {
            Some(400 | 405 | 406 | 415 | 455 | 501) => Refusal::Shape(error),
            _ => Refusal::Final(error),
        })?;
        self.answered(&first, &connection, &mut events);
        if self.receiver_clock && !self.find_clock(&first) {
            let _ = connection.request("TEARDOWN", &sound_uri, &session, None, &[]);
            return Err(Refusal::NoClock);
        }
        answers.push(first);
        let mut rest = vec![(&video_uri, video)];
        if order == Order::SessionFirst {
            rest.insert(0, (&sound_uri, sound));
        }
        for (uri, stream) in rest {
            let body = dict([("streams", Value::Array(vec![stream]))]);
            match self.request(&mut connection, uri, &session, body) {
                Ok(answer) => {
                    self.answered(&answer, &connection, &mut events);
                    answers.push(answer);
                }
                Err((_, error)) => {
                    let _ = connection.request("TEARDOWN", &sound_uri, &session, None, &[]);
                    return Err(Refusal::Final(error));
                }
            }
        }
        let stream = |kind: u64| {
            answers
                .iter()
                .filter_map(|answer| answer.get("streams"))
                .flat_map(Value::array)
                .find(|stream| stream.get("type").and_then(Value::int) == Some(kind))
        };
        let Some(video_port) = stream(110).and_then(|s| port(s, "dataPort")) else {
            let _ = connection.request("TEARDOWN", &sound_uri, &session, None, &[]);
            return Err(Refusal::Final(rejected()));
        };
        let sound =
            stream(96).and_then(|s| Some((key, port(s, "dataPort")?, port(s, "controlPort")?)));
        Ok(Accepted {
            connection,
            uri: sound_uri,
            session,
            video_id,
            video_port,
            sound,
        })
    }

    fn request(
        &self,
        connection: &mut Connection,
        uri: &str,
        session: &str,
        body: Value,
    ) -> Result<Value, (Option<u16>, CastError)> {
        let body = bplist::encode(&body);
        let response = connection
            .request(
                "SETUP",
                uri,
                session,
                Some(("application/x-apple-binary-plist", &body)),
                &[],
            )
            .map_err(|error| (None, error))?;
        if let Some(ms) = response.clock_ms {
            self.shared.timeline.read(ms, clock::now());
        }
        if !(200..300).contains(&response.status) {
            return Err((Some(response.status), refused(response.status)));
        }
        Ok(bplist::decode(&response.raw).unwrap_or(Value::Dict(Vec::new())))
    }

    /// The receiver names its clock in the answer to the session SETUP, or a little later in an
    /// event while the clock starts.
    fn find_clock(&self, answer: &Value) -> bool {
        let timeline = &self.shared.timeline;
        let Some(peer) = answer.get("timingPeerInfo") else {
            return false;
        };
        if let Some(id) = peer.get("ClockID").and_then(Value::int)
            && id != 0
        {
            timeline.follow(id);
        }
        let deadline = Instant::now() + CLOCK_NAME_WAIT;
        while timeline.id() == 0 && Instant::now() < deadline {
            self.shared.pause(Duration::from_millis(20));
        }
        let found = timeline.id() != 0 && timeline.has_readings();
        if found {
            trace("times are on the receiver's clock");
        }
        found
    }

    /// Some receivers wait for these before they answer the next SETUP.
    fn answered(&self, answer: &Value, connection: &Connection, events: &mut bool) {
        if let Some(port) = port(answer, "timingPort") {
            let to = SocketAddr::new(self.address.ip(), port);
            let _ = self.ports.timing.send_to(&clock::timing_request(), to);
        }
        if let (false, Some(port), Some(secret)) =
            (*events, port(answer, "eventPort"), &connection.shared)
            && let Some(channel) = Secure::events(secret)
        {
            *events = true;
            let to = SocketAddr::new(self.address.ip(), port);
            let _ = serve_events(to, channel, self.shared.clone());
        }
    }

    fn session_fields(
        &self,
        session: &str,
        connection: &Connection,
    ) -> Result<Vec<(String, Value)>, CastError> {
        let device = match self.credentials {
            // The same sender for the receiver as long as the pairing lasts.
            Some(credentials) => stable_device_id(credentials),
            None => device_id().to_owned(),
        };
        let mut fields = vec![
            ("deviceID", Value::Text(device.clone())),
            ("isScreenMirroringSession", Value::Bool(true)),
            ("macAddress", Value::Text(device)),
            ("model", "UnyCast".into()),
            ("name", cast_core::SENDER_NAME.into()),
            ("osBuildVersion", "10.0".into()),
            ("sessionUUID", session.into()),
            ("sourceVersion", "980.71.1".into()),
        ];
        if self.receiver_clock {
            let local = connection.socket.local_addr().map_err(|_| internal())?;
            let peer = dict([
                (
                    "Addresses",
                    Value::Array(vec![local.ip().to_string().as_str().into()]),
                ),
                ("DeviceType", Value::Int(0)),
                ("ID", new_session_id()?.as_str().into()),
                ("SupportsClockPortMatchingOverride", Value::Bool(true)),
            ]);
            fields.push(("timingPeerInfo", peer.clone()));
            fields.push(("timingPeerList", Value::Array(vec![peer])));
            fields.push(("timingProtocol", "PTP".into()));
        } else {
            fields.push(("timingPort", Value::Int(self.ports.timing_port.into())));
            fields.push(("timingProtocol", "NTP".into()));
        }
        Ok(fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect())
    }

    /// ALAC, 44.1 kHz, 16-bit stereo.
    fn sound_stream(&self, id: u64, key: &[u8; 32]) -> Value {
        dict([
            ("audioFormat", Value::Int(0x40000)),
            ("audioMode", "default".into()),
            ("controlPort", Value::Int(self.ports.sound_port.into())),
            ("ct", Value::Int(2)),
            (
                "latencyMax",
                Value::Int(audio::samples_in(self.delay).into()),
            ),
            ("latencyMin", Value::Int(0)),
            ("shk", Value::Data(key.to_vec())),
            ("spf", Value::Int(audio::SAMPLES as u64)),
            ("sr", Value::Int(audio::RATE.into())),
            ("streamConnectionID", Value::Int(id)),
            ("type", Value::Int(96)),
            ("usingScreen", Value::Bool(true)),
        ])
    }

    fn video_stream(&self, id: u64, connection: &Connection) -> Result<Value, CastError> {
        let secret = connection.shared.as_deref().ok_or_else(internal)?;
        let half = |info: &[u8]| {
            derive(secret, b"Control-Salt", info)
                .map(|key| Value::Data(key[..16].to_vec()))
                .ok_or_else(internal)
        };
        let steps = ["SubSu", "BePxT", "AfPxT", "BefEn", "EmEnc"];
        Ok(dict([
            ("latencyMs", Value::Int(self.delay.as_millis() as u64)),
            ("shiv", half(b"Control-Read-Encryption-Key")?),
            ("shk", half(b"Control-Write-Encryption-Key")?),
            ("streamConnectionID", Value::Int(id)),
            (
                "timestampInfo",
                Value::Array(
                    steps
                        .iter()
                        .map(|name| dict([("name", (*name).into())]))
                        .collect(),
                ),
            ),
            ("type", Value::Int(110)),
        ]))
    }
}

fn port(answer: &Value, key: &str) -> Option<u16> {
    let port = u16::try_from(answer.get(key)?.int()?).ok()?;
    (port != 0).then_some(port)
}

fn random_u64() -> Result<u64, CastError> {
    let mut bytes = [0u8; 8];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| internal())?;
    Ok(u64::from_be_bytes(bytes))
}

fn stable_device_id(credentials: &Credentials) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, &credentials.id);
    let mut out = String::from("02");
    for byte in &digest.as_ref()[..5] {
        out.push_str(&format!(":{byte:02X}"));
    }
    out
}

fn connect_video(address: SocketAddr) -> Result<TcpStream, CastError> {
    let socket =
        TcpStream::connect_timeout(&address, REQUEST_TIMEOUT).map_err(|_| unreachable())?;
    let _ = socket.set_nodelay(true);
    let _ = socket2::SockRef::from(&socket).set_send_buffer_size(SEND_BUFFER);
    socket
        .set_write_timeout(Some(REQUEST_TIMEOUT))
        .map_err(|_| unreachable())?;
    socket
        .set_read_timeout(Some(POLL))
        .map_err(|_| unreachable())?;
    Ok(socket)
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> Result<(), CastError> {
    thread::Builder::new()
        .name(format!("airplay-{name}"))
        .spawn(work)
        .map(|_| ())
        .map_err(|_| internal())
}

fn timed_out(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

/// Datagrams from the receiver, until the session is over.
fn receive(
    socket: &UdpSocket,
    from: IpAddr,
    shared: &Shared,
    mut f: impl FnMut(&[u8], SocketAddr),
) {
    let mut buffer = [0u8; 2048];
    while !shared.over() {
        match socket.recv_from(&mut buffer) {
            Ok((read, peer)) if peer.ip() == from => f(&buffer[..read], peer),
            Ok(_) => {}
            Err(error) if timed_out(&error) => {}
            // Windows reports a refused earlier datagram here: the socket still works.
            Err(_) => {
                shared.pause(Duration::from_millis(10));
            }
        }
    }
}

fn serve_clock(socket: UdpSocket, from: IpAddr, shared: Arc<Shared>) -> Result<(), CastError> {
    spawn("clock", move || {
        receive(&socket, from, &shared, |request, peer| {
            if let Some(reply) = clock::timing_reply(request, clock::now()) {
                let _ = socket.send_to(&reply, peer);
                if shared.clock_requests.fetch_add(1, Ordering::Relaxed) == 0 {
                    trace("the receiver reads the clock");
                }
            }
        });
    })
}

fn serve_resends(
    socket: UdpSocket,
    from: IpAddr,
    sound: Arc<Mutex<Sound>>,
    shared: Arc<Shared>,
) -> Result<(), CastError> {
    spawn("resend", move || {
        receive(&socket, from, &shared, |request, peer| {
            let packets = sound.lock().map(|sound| sound.resend(request));
            let packets = packets.unwrap_or_default();
            if !packets.is_empty() {
                trace(&format!("{} sound packets sent again", packets.len()));
            }
            for packet in packets {
                let _ = socket.send_to(&packet, peer);
            }
        });
    })
}

/// The receiver's own requests: acknowledged. Only a change of its clock matters to us.
fn serve_events(
    address: SocketAddr,
    mut channel: Secure,
    shared: Arc<Shared>,
) -> Result<(), CastError> {
    spawn("events", move || {
        // Some receivers listen a moment after naming the port.
        let connected = (0..6).find_map(|_| {
            TcpStream::connect_timeout(&address, Duration::from_millis(1500))
                .ok()
                .or_else(|| {
                    shared.pause(Duration::from_millis(500));
                    None
                })
        });
        let Some(mut socket) = connected else {
            return;
        };
        let _ = socket.set_read_timeout(Some(POLL));
        let (mut inbox, mut chunk) = (Vec::new(), [0u8; 4096]);
        while !shared.over() {
            let read = match socket.read(&mut chunk) {
                Ok(0) => return,
                Ok(read) => read,
                Err(error) if timed_out(&error) => continue,
                Err(_) => return,
            };
            let Some(plain) = channel.open(&chunk[..read]) else {
                return;
            };
            inbox.extend_from_slice(&plain);
            if inbox.len() > crate::MAX_BODY {
                return;
            }
            while let Some((cseq, length)) = event_request(&inbox) {
                let request: Vec<u8> = inbox.drain(..length).collect();
                trace_event(&request);
                if let Some(id) = renamed_clock(&request) {
                    shared.timeline.follow(id);
                }
                if let Some(state) = queue::reported_state(&request)
                    && let Ok(mut playback) = shared.playback.lock()
                {
                    *playback = Some(state);
                }
                let reply = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n");
                if socket.write_all(&channel.seal(reply.as_bytes())).is_err() {
                    return;
                }
            }
        }
    })
}

fn trace_event(request: &[u8]) {
    if crate::debugging()
        && let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n")
        && let Some(body) = bplist::decode(&request[end + 4..])
    {
        trace(&format!("event {}", body.outline()));
    }
}

/// The clock named by a complete `updateTimingPeerInfo` request.
fn renamed_clock(request: &[u8]) -> Option<u64> {
    let body = request.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let body = bplist::decode(&request[body..])?;
    if body.get("type")?.text()? != "updateTimingPeerInfo" {
        return None;
    }
    let id = body.get("timingPeerInfo")?.get("ClockID")?.int()?;
    (id != 0).then_some(id)
}

/// CSeq and total length of a complete request at the start of `inbox`.
fn event_request(inbox: &[u8]) -> Option<(String, usize)> {
    let end = inbox.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&inbox[..end]);
    let header = |name: &str| {
        head.lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_owned())
    };
    let body: usize = header("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let total = end.checked_add(body)?;
    (inbox.len() >= total).then(|| (header("cseq").unwrap_or_else(|| "0".into()), total))
}

/// Sends queued pictures, each new set of parameters before its keyframe, and heartbeats.
fn send_video(
    mut socket: TcpStream,
    mut sealer: Sealer,
    queue: Arc<Queue>,
    shared: Arc<Shared>,
) -> Result<(), CastError> {
    spawn("video", move || {
        let mut sent: Option<Parameters> = None;
        let mut heartbeat = Instant::now();
        while !shared.over() {
            let mut out = Vec::new();
            let next = queue.next(POLL);
            let picture = next.is_some();
            if let Some((picture, due)) = next {
                let time = clock::fixed(shared.timeline.at(due));
                if let Some(parameters) = &picture.parameters
                    && sent.as_ref() != Some(parameters)
                {
                    let Some(packet) = parameters.packet(time) else {
                        continue;
                    };
                    out.extend(packet);
                    sent = Some(parameters.clone());
                }
                if sent.is_none() {
                    continue;
                }
                let Some(packet) = sealer.packet(&picture, time, shared.timeline.id()) else {
                    return shared.finish(End::Lost);
                };
                out.extend(packet);
            }
            if sent.is_some() && heartbeat.elapsed() >= HEARTBEAT_EVERY {
                out.extend_from_slice(&video::heartbeat());
                heartbeat = Instant::now();
            }
            if let Err(error) = socket.write_all(&out) {
                return shared.finish(if timed_out(&error) {
                    End::Lost
                } else {
                    End::Closed
                });
            }
            if picture {
                shared.pictures_sent.fetch_add(1, Ordering::Relaxed);
            }
        }
    })
}

/// The receiver sends nothing on the video connection; it closes it to end the session.
fn watch_video(mut socket: TcpStream, shared: Arc<Shared>) -> Result<(), CastError> {
    spawn("video-end", move || {
        let mut chunk = [0u8; 256];
        while !shared.over() {
            match socket.read(&mut chunk) {
                Ok(0) => return shared.finish(End::Closed),
                Ok(_) => {}
                Err(error) if timed_out(&error) => {}
                Err(_) => return shared.finish(End::Closed),
            }
        }
    })
}

/// Keeps the session alive; receivers drop it without these.
fn send_feedback(
    control: Arc<Mutex<Connection>>,
    session: String,
    shared: Arc<Shared>,
) -> Result<(), CastError> {
    spawn("feedback", move || {
        while !shared.over() {
            let Ok(mut connection) = control.lock() else {
                return shared.finish(End::Lost);
            };
            // Stopped while waiting for the lock: TEARDOWN was the last request.
            if shared.over() {
                return;
            }
            // A late answer would be taken for the next one: one failure ends the session.
            let asked = Instant::now();
            let Ok(answer) = connection.request("POST", "/feedback", &session, None, &[]) else {
                return shared.finish(if asked.elapsed() < REQUEST_TIMEOUT {
                    End::Closed
                } else {
                    End::Lost
                });
            };
            if let Some(ms) = answer.clock_ms {
                shared.timeline.read(ms, clock::now());
            }
            drop(connection);
            shared.pause(FEEDBACK_EVERY);
        }
    })
}

impl Mirroring {
    /// Send one H.264 access unit (Annex B, no B-frames) with the host's presentation time.
    /// Keyframes must carry SPS and PPS. Returns false once the session is over.
    pub fn send_video(&self, access_unit: &[u8], pts_us: u64) -> bool {
        if self.shared.over() {
            return false;
        }
        let now = clock::now();
        let Ok(captured) = self.mapper.lock().map(|mut m| m.observe(pts_us, now)) else {
            return false;
        };
        if let Some(picture) = Picture::from_annexb(access_unit) {
            let due = captured + self.delay.as_nanos() as u64;
            if !self.queue.push(picture, due, now) {
                self.shared.keyframe_wanted.store(true, Ordering::Relaxed);
            }
        }
        true
    }

    /// Send one AAC-LC frame with its ADTS header, on the same presentation clock as the video.
    /// Sound before the first picture is dropped. Returns false once the session is over.
    pub fn send_audio(&self, adts_frame: &[u8], pts_us: u64) -> bool {
        if self.shared.over() {
            return false;
        }
        let Some(output) = &self.sound else {
            return true;
        };
        if self.shared.pictures_sent.load(Ordering::Relaxed) == 0 {
            return true;
        }
        let captured = self.mapper.lock().ok().and_then(|m| m.map(pts_us));
        if let (Some(captured), Ok(mut sound)) = (captured, output.sound.lock()) {
            let outgoing = sound.push(adts_frame, captured);
            drop(sound);
            if let Some(sync) = outgoing.sync {
                let _ = output
                    .control
                    .send_to(&sync.packet(&self.shared.timeline), output.control_to);
            }
            for packet in outgoing.packets {
                let _ = output.data.send_to(&packet, output.data_to);
            }
        }
        true
    }

    /// True once each time the receiver needs a new keyframe.
    pub fn take_keyframe_request(&self) -> bool {
        self.shared.keyframe_wanted.swap(false, Ordering::Relaxed)
    }

    /// False when the receiver took the pictures but not the sound.
    pub fn has_sound(&self) -> bool {
        self.sound.is_some()
    }

    pub fn status(&self) -> Result<PlaybackState, CastError> {
        if self.stopped.lock().is_ok_and(|stopped| stopped.is_some()) {
            return Ok(PlaybackState::Idle);
        }
        match self.shared.ended() {
            Some(End::Closed) => return Ok(PlaybackState::Idle),
            Some(End::Lost) => return Ok(PlaybackState::Failed),
            None => {}
        }
        // On the receiver's clock nobody reads ours.
        if self.shared.timeline.id() == 0 && self.shared.clock_requests.load(Ordering::Relaxed) == 0
        {
            if self.started.elapsed() > CLOCK_GRACE {
                return Err(CastError {
                    code: ErrorCode::NetworkUnreachable,
                    message: "La TV non riesce a leggere l'orologio di questo computer: consenti il traffico UDP in ingresso nel firewall.",
                });
            }
            return Ok(PlaybackState::Loading);
        }
        Ok(if self.shared.pictures_sent.load(Ordering::Relaxed) == 0 {
            PlaybackState::Loading
        } else {
            PlaybackState::Playing
        })
    }

    /// End the session. Repeated stops return the same outcome.
    pub fn stop(&self) -> Result<StopOutcome, CastError> {
        let mut stopped = self.stopped.lock().map_err(|_| internal())?;
        if let Some(outcome) = *stopped {
            return Ok(outcome);
        }
        let outcome = if self.shared.ended().is_some() {
            StopOutcome::AlreadyIdle
        } else {
            self.shared.halt();
            // A courtesy: closing the connections ends the session whatever the answer is.
            if let Ok(mut connection) = self.control.lock() {
                let _ = connection.request("TEARDOWN", &self.uri, &self.session, None, &[]);
            }
            StopOutcome::Stopped
        };
        self.close();
        *stopped = Some(outcome);
        Ok(outcome)
    }

    fn close(&self) {
        self.shared.halt();
        let _ = self.video.shutdown(Shutdown::Both);
        if let Ok(connection) = self.control.try_lock() {
            let _ = connection.socket.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Mirroring {
    fn drop(&mut self) {
        self.close();
    }
}

fn refused(status: u16) -> CastError {
    match status {
        // A saved pairing is not enough: the password is asked at every session.
        401 => password_required(),
        403 | 470 => CastError {
            code: ErrorCode::PairingRequired,
            message: "La TV chiede l'abbinamento AirPlay: ripetilo con il codice mostrato sullo schermo.",
        },
        453 => CastError {
            code: ErrorCode::SessionConflict,
            message: "La TV sta già ricevendo da un altro dispositivo AirPlay.",
        },
        _ => rejected(),
    }
}

fn apple_tv_refused() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "Questa Apple TV ha rifiutato lo schermo: probabilmente richiede FairPlay di Apple, non compatibile.",
    }
}

fn declined() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "Il Mac non ha accettato: premi «Accetta» nella notifica AirPlay entro 15 secondi.",
    }
}

fn fairplay() -> CastError {
    CastError {
        code: ErrorCode::UnsupportedMode,
        message: "Il ricevitore richiede FairPlay di Apple per la duplicazione: non disponibile.",
    }
}

fn unsupported() -> CastError {
    CastError {
        code: ErrorCode::UnsupportedMode,
        message: "Il ricevitore AirPlay non offre la duplicazione dello schermo.",
    }
}

#[cfg(test)]
mod tests;
