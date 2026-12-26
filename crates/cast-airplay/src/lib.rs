//! AirPlay video from a URL (`POST /play`), the HTTP API of AirPlay receivers: older Apple TVs
//! and many receiver apps (e.g. on Android TV). Receivers with access control answer 403/470:
//! the provider tries transient pairing (no PIN) and, with saved `Credentials`, pair-verify.
//! Receivers that want a PIN report `PairingRequired`: `pair_start` shows the code on the TV,
//! `pair_finish` turns it into credentials to keep. `mirror` sends live pictures and sound to
//! TVs with AirPlay 2 built in; Macs too, and recent Apple TVs in theory (not tried).
//!
//! One HTTP/1.1 connection is kept open for the whole playback, as Apple senders do: some
//! receivers stop the video when the sender's connection closes.

mod bplist;
mod hap;
pub mod mirror;
mod pairing;
mod secure;

pub use hap::Credentials;

use cast_core::{CastError, ErrorCode, PlaybackState, StopOutcome, parse_media_url};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BODY: usize = 256 * 1024;
const USER_AGENT: &str = "MediaControl/1.0";
/// Bit of `statusFlags` in `/info`: the receiver is protected by a password.
const STATUS_PASSWORD: u64 = 1 << 7;
/// Longest wait accepted after a wrong code.
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const MIRROR_AGENT: &str = "AirPlay/980.71.1";

/// Check that the receiver answers the AirPlay video API (pairing first if it asks for it).
pub fn probe(address: SocketAddr, credentials: Option<&Credentials>) -> Result<(), CastError> {
    let session = new_session_id()?;
    let mut connection = Connection::open(address)?;
    let mut response = connection.request("GET", "/playback-info", &session, None, &[])?;
    if matches!(response.status, 403 | 470) {
        connection = Connection::authenticated(address, credentials)?;
        response = connection.request("GET", "/playback-info", &session, None, &[])?;
    }
    if response.status == 200 {
        Ok(())
    } else {
        Err(status_error(response.status))
    }
}

/// Play a media URL (file or HLS playlist) on the receiver. The receiver fetches it directly.
/// AirPlay 1 receivers take it as is; receivers that answer 403/470 (AirPlay 2) are paired
/// first with transient pairing, when they allow it without a PIN.
pub fn play(
    address: SocketAddr,
    media_url: &str,
    start_position: f64,
    credentials: Option<&Credentials>,
) -> Result<Playback, CastError> {
    let url = parse_media_url(media_url)?;
    let session = new_session_id()?;
    // With saved credentials the session is verified and encrypted from the start, as Apple
    // senders do; the request carries the binary plist that paired receivers expect.
    if let Some(saved) = credentials {
        let mut connection = Connection::authenticated(address, Some(saved))?;
        let plist = bplist::dictionary([
            ("Content-Location", url.as_str().into()),
            ("Start-Position", bplist::Value::Real(start_position)),
            ("X-Apple-Session-ID", session.as_str().into()),
        ]);
        expect_ok(connection.request(
            "POST",
            "/play",
            &session,
            Some(("application/x-apple-binary-plist", &plist)),
            &[],
        )?)?;
        return Ok(Playback {
            address,
            session,
            paired: true,
            credentials: credentials.cloned(),
            connection: Mutex::new(Some(connection)),
            stopped: None,
        });
    }
    let mut connection = Connection::open(address)?;
    let body = format!(
        "Content-Location: {}\nStart-Position: {start_position}\n",
        url.as_str()
    );
    let response = connection.request(
        "POST",
        "/play",
        &session,
        Some(("text/parameters", body.as_bytes())),
        &[],
    )?;
    let plist = bplist::dictionary([
        ("Content-Location", url.as_str().into()),
        ("Start-Position", bplist::Value::Real(start_position)),
        ("X-Apple-Session-ID", session.as_str().into()),
    ]);
    let binary = Some(("application/x-apple-binary-plist", plist.as_slice()));
    let paired = match response.status {
        200 => false,
        // Newer receivers (macOS, AirPlay 2) refuse the text body but take a binary plist.
        400 => {
            let response = connection.request("POST", "/play", &session, binary, &[])?;
            match response.status {
                200 => false,
                403 | 470 => {
                    connection = Connection::authenticated(address, credentials)?;
                    expect_ok(connection.request("POST", "/play", &session, binary, &[])?)?;
                    true
                }
                status => return Err(status_error(status)),
            }
        }
        // Access control: pair (transient, no PIN) and send the binary plist on the encrypted channel.
        403 | 470 => {
            connection = Connection::authenticated(address, credentials)?;
            expect_ok(connection.request("POST", "/play", &session, binary, &[])?)?;
            true
        }
        status => return Err(status_error(status)),
    };
    Ok(Playback {
        address,
        session,
        paired,
        credentials: credentials.cloned(),
        connection: Mutex::new(Some(connection)),
        stopped: None,
    })
}

pub struct Playback {
    address: SocketAddr,
    session: String,
    paired: bool,
    credentials: Option<Credentials>,
    connection: Mutex<Option<Connection>>,
    stopped: Option<StopOutcome>,
}

impl Playback {
    /// True when the receiver required pairing (AirPlay 2) and the session is encrypted.
    pub fn paired(&self) -> bool {
        self.paired
    }

    pub fn status(&self) -> Result<PlaybackState, CastError> {
        if let Some(outcome) = self.stopped {
            return Ok(match outcome {
                StopOutcome::SourceChanged => PlaybackState::SourceChanged,
                _ => PlaybackState::Idle,
            });
        }
        let response = self.request("GET", "/playback-info", None)?;
        if response.status != 200 {
            return Err(status_error(response.status));
        }
        Ok(state_from_info(&response.body))
    }

    /// Stop the playback started by this handle. Successful stops are idempotent.
    pub fn stop(&mut self) -> Result<StopOutcome, CastError> {
        if let Some(outcome) = self.stopped {
            return Ok(outcome);
        }
        let outcome = match self.request("POST", "/stop", None) {
            Ok(response) if response.status == 200 => StopOutcome::Stopped,
            Ok(response) => return Err(status_error(response.status)),
            // The receiver closed the session itself (stopped from the TV, other sender).
            Err(error) if error.code == ErrorCode::NetworkUnreachable => StopOutcome::AlreadyIdle,
            Err(error) => return Err(error),
        };
        if let Ok(mut connection) = self.connection.lock() {
            connection.take();
        }
        self.stopped = Some(outcome);
        Ok(outcome)
    }

    /// Requests go on the playback's own connection; it is reopened (and paired again) once if
    /// the receiver closed it.
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<(&str, &[u8])>,
    ) -> Result<Response, CastError> {
        let mut guard = self.connection.lock().map_err(|_| internal())?;
        if let Some(connection) = guard.as_mut()
            && let Ok(response) = connection.request(method, path, &self.session, body, &[])
        {
            return Ok(response);
        }
        let mut connection = if self.paired {
            Connection::authenticated(self.address, self.credentials.as_ref())?
        } else {
            Connection::open(self.address)?
        };
        let response = connection.request(method, path, &self.session, body, &[])?;
        *guard = Some(connection);
        Ok(response)
    }
}

struct Connection {
    socket: TcpStream,
    secure: Option<secure::Secure>,
    inbox: Vec<u8>,
    /// Pair-verify secret, for the event channel of an AirPlay 2 session.
    shared: Option<Vec<u8>>,
    /// Set once the connection carries a mirroring session: requests become RTSP.
    rtsp: Option<Rtsp>,
    /// Our identifier in a pairing made to send a screen (Apple TVs).
    screen_id: Option<String>,
    cseq: u32,
}

/// Headers of the RTSP requests that set up a mirroring session.
struct Rtsp {
    dacp_id: String,
    active_remote: u32,
}

struct Response {
    status: u16,
    /// The receiver's clock when it answered, in milliseconds (Apple receivers).
    clock_ms: Option<u64>,
    body: String,
    raw: Vec<u8>,
}

impl Connection {
    fn open(address: SocketAddr) -> Result<Self, CastError> {
        if address.port() == 0 || !local_ip(address.ip()) {
            return Err(CastError {
                code: ErrorCode::InvalidEndpoint,
                message: "Specificare un ricevitore AirPlay sulla rete locale.",
            });
        }
        let socket = TcpStream::connect_timeout(&address, TIMEOUT).map_err(|_| unreachable())?;
        socket
            .set_read_timeout(Some(TIMEOUT))
            .map_err(|_| unreachable())?;
        socket
            .set_write_timeout(Some(TIMEOUT))
            .map_err(|_| unreachable())?;
        Ok(Self {
            socket,
            secure: None,
            inbox: Vec::new(),
            shared: None,
            rtsp: None,
            screen_id: None,
            cseq: 0,
        })
    }

    fn request(
        &mut self,
        method: &str,
        path: &str,
        session: &str,
        body: Option<(&str, &[u8])>,
        headers: &[(&str, &str)],
    ) -> Result<Response, CastError> {
        let (content_type, content) = body.unwrap_or(("", b""));
        let (protocol, agent) = match &self.rtsp {
            // The play queue takes HTTP, also in an RTSP session.
            Some(_) if path == "/command" => ("HTTP/1.1", MIRROR_AGENT),
            Some(_) => ("RTSP/1.0", MIRROR_AGENT),
            None => ("HTTP/1.1", USER_AGENT),
        };
        let mut head = format!(
            "{method} {path} {protocol}\r\nUser-Agent: {agent}\r\nX-Apple-Client-Name: {}\r\nX-Apple-Device-ID: {}\r\nX-Apple-Session-ID: {session}\r\nContent-Length: {}\r\n",
            cast_core::SENDER_NAME,
            device_id(),
            content.len()
        );
        if !content_type.is_empty() {
            head.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        // AirPlay 1 receivers get plain HTTP, as before AirPlay 2 support.
        if self.secure.is_some() || path.starts_with("/pair") {
            self.cseq += 1;
            head.push_str(&format!("CSeq: {}\r\n", self.cseq));
        }
        if let Some(rtsp) = &self.rtsp {
            head.push_str(&format!(
                "DACP-ID: {0}\r\nClient-Instance: {0}\r\nActive-Remote: {1}\r\n",
                rtsp.dacp_id, rtsp.active_remote
            ));
        }
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let mut message = head.into_bytes();
        message.extend_from_slice(content);
        let wire = match self.secure.as_mut() {
            Some(secure) => secure.seal(&message),
            None => message,
        };
        self.socket.write_all(&wire).map_err(|_| unreachable())?;
        let response = self.read_response();
        if debugging() && !path.starts_with("/pair") {
            // The last part only: session addresses hold the receiver's IP.
            let name = path.rsplit('/').next().unwrap_or_default();
            match &response {
                Ok(response) => {
                    let body = match bplist::decode(&response.raw) {
                        Some(body) => body.outline(),
                        None => response.body.chars().take(300).collect(),
                    };
                    eprintln!("[airplay] {method} {name} -> {} {body}", response.status);
                }
                Err(error) => eprintln!("[airplay] {method} {name} -> {error}"),
            }
        }
        response
    }

    /// Bring more plaintext into the inbox (decrypting when the channel is secured).
    fn fill(&mut self) -> Result<(), CastError> {
        let mut chunk = [0u8; 4096];
        let read = self.socket.read(&mut chunk).map_err(|_| unreachable())?;
        if read == 0 {
            return Err(unreachable());
        }
        match self.secure.as_mut() {
            Some(secure) => {
                let plain = secure.open(&chunk[..read]).ok_or_else(rejected)?;
                self.inbox.extend_from_slice(&plain);
            }
            None => self.inbox.extend_from_slice(&chunk[..read]),
        }
        Ok(())
    }

    fn read_response(&mut self) -> Result<Response, CastError> {
        let end = loop {
            if let Some(position) = self.inbox.windows(4).position(|w| w == b"\r\n\r\n") {
                break position + 4;
            }
            if self.inbox.len() > 16 * 1024 {
                return Err(rejected());
            }
            self.fill()?;
        };
        let head = String::from_utf8_lossy(&self.inbox[..end]).into_owned();
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(rejected)?;
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if length > MAX_BODY {
            return Err(rejected());
        }
        let number = |wanted: &str| {
            head.lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case(wanted))
                .and_then(|(_, value)| value.trim().parse::<u64>().ok())
        };
        let clock_ms = number("x-apple-requestreceivedtimestamp")
            .zip(number("x-apple-processingtime"))
            .and_then(|(received, processing)| received.checked_add(processing));
        while self.inbox.len() < end + length {
            self.fill()?;
        }
        let raw: Vec<u8> = self.inbox[end..end + length].to_vec();
        self.inbox.drain(..end + length);
        Ok(Response {
            status,
            clock_ms,
            body: String::from_utf8_lossy(&raw).into_owned(),
            raw,
        })
    }

    /// A connection ready for commands on a receiver with access control: pair-verify with
    /// saved credentials, otherwise transient pairing.
    fn authenticated(
        address: SocketAddr,
        credentials: Option<&Credentials>,
    ) -> Result<Self, CastError> {
        let mut connection = Connection::open(address)?;
        match credentials {
            Some(credentials) => connection.pair_verify(credentials)?,
            None => connection.pair_transient(pairing::TRANSIENT_PIN)?,
        }
        Ok(connection)
    }

    /// Transient pairing with the receiver's AirPlay password in place of the fixed code.
    fn with_password(address: SocketAddr, password: &str) -> Result<Self, CastError> {
        let mut connection = Connection::open(address)?;
        connection
            .pair_transient(password.as_bytes())
            .map_err(|error| match error.code {
                ErrorCode::PairingRequired => wrong_password(),
                _ => error,
            })?;
        Ok(connection)
    }

    fn pairing_request(
        &mut self,
        path: &str,
        hkp: &str,
        body: &[u8],
    ) -> Result<Response, CastError> {
        let screen_id = self.screen_id.clone();
        let mut headers = vec![("X-Apple-HKP", hkp)];
        if let Some(id) = &screen_id {
            headers.push(("X-Apple-Client-ID", id));
            if path == "/pair-verify" {
                headers.push(("X-Apple-PD", "1"));
            }
        }
        let response = self.request(
            "POST",
            path,
            "",
            Some(("application/octet-stream", body)),
            &headers,
        )?;
        debug_pairing(path, &response);
        Ok(response)
    }

    /// Pair-setup M1/M2: returns the receiver's salt and SRP public key.
    fn srp_begin(&mut self, hkp: &str, transient: bool) -> Result<(Vec<u8>, Vec<u8>), CastError> {
        use pairing::tlv;
        let m1 = if transient {
            tlv::encode(&[
                (tlv::METHOD, &[0]),
                (tlv::STATE, &[1]),
                (tlv::FLAGS, &[0x10]),
            ])
        } else {
            tlv::encode(&[(tlv::METHOD, &[0]), (tlv::STATE, &[1])])
        };
        let mut m2 = self.pairing_request("/pair-setup", hkp, &m1)?;
        // After a wrong code receivers refuse everyone for a moment, the right code too.
        if transient && tlv::get(&m2.raw, tlv::ERROR).as_deref() == Some(&[tlv::BACKOFF]) {
            let seconds = tlv::get(&m2.raw, tlv::RETRY_DELAY)
                .and_then(|delay| delay.first().copied())
                .unwrap_or(1);
            if u64::from(seconds) > MAX_BACKOFF.as_secs() {
                return Err(locked());
            }
            std::thread::sleep(Duration::from_secs(seconds.into()) + Duration::from_millis(200));
            let address = self.socket.peer_addr().map_err(|_| unreachable())?;
            *self = Connection::open(address)?;
            m2 = self.pairing_request("/pair-setup", hkp, &m1)?;
        }
        if m2.status != 200 || tlv::get(&m2.raw, tlv::ERROR).is_some() {
            return Err(if transient {
                pin_required()
            } else {
                pairing_failed()
            });
        }
        let salt = tlv::get(&m2.raw, tlv::SALT).ok_or_else(pairing_failed)?;
        let server_public = tlv::get(&m2.raw, tlv::PUBLIC_KEY).ok_or_else(pairing_failed)?;
        Ok((salt, server_public))
    }

    /// Pair-setup M3/M4 with the code: returns the session key.
    fn srp_prove(
        &mut self,
        hkp: &str,
        transient: bool,
        salt: &[u8],
        server_public: &[u8],
        pin: &[u8],
    ) -> Result<Vec<u8>, CastError> {
        use pairing::tlv;
        let client = pairing::SrpClient::new().ok_or_else(internal)?;
        let proof = client
            .prove(salt, server_public, pin)
            .ok_or_else(pairing_failed)?;
        let m3 = tlv::encode(&[
            (tlv::STATE, &[3]),
            (tlv::PUBLIC_KEY, &client.public),
            (tlv::PROOF, &proof.proof),
        ]);
        let m4 = self.pairing_request("/pair-setup", hkp, &m3)?;
        if m4.status != 200 || tlv::get(&m4.raw, tlv::ERROR).is_some() {
            return Err(if transient {
                pin_required()
            } else {
                wrong_pin()
            });
        }
        let server_proof = tlv::get(&m4.raw, tlv::PROOF).ok_or_else(pairing_failed)?;
        if !proof.verify_server(&server_proof) {
            return Err(pairing_failed());
        }
        Ok(proof.session_key)
    }

    /// Transient pair-setup (no PIN shown), then encrypt the connection. The code is the fixed
    /// 3939, or the password of a receiver protected by one.
    fn pair_transient(&mut self, code: &[u8]) -> Result<(), CastError> {
        let (salt, server_public) = self.srp_begin("4", true)?;
        let key = self.srp_prove("4", true, &salt, &server_public, code)?;
        self.secure = Some(secure::Secure::new(&key).ok_or_else(internal)?);
        self.shared = Some(key);
        Ok(())
    }

    /// Kind of pairing with a code: 5 to send a screen to an Apple TV, 3 for the others.
    fn code_pairing(&self) -> &'static str {
        if self.screen_id.is_some() { "5" } else { "3" }
    }

    /// Rest of pair-setup with the PIN shown on the TV (M3–M6).
    fn pair_pin(
        &mut self,
        salt: &[u8],
        server_public: &[u8],
        pin: &str,
    ) -> Result<Credentials, CastError> {
        use pairing::tlv;
        let hkp = self.code_pairing();
        let key = self.srp_prove(hkp, false, salt, server_public, pin.as_bytes())?;
        let (id, screen) = match &self.screen_id {
            Some(id) => (id.clone(), true),
            None => (new_session_id()?, false),
        };
        let (exchange, m5) = hap::Exchange::new(&key, &id, screen).ok_or_else(internal)?;
        let m6 = self.pairing_request("/pair-setup", hkp, &m5)?;
        if m6.status != 200 || tlv::get(&m6.raw, tlv::ERROR).is_some() {
            return Err(pairing_failed());
        }
        exchange.finish(&m6.raw).ok_or_else(pairing_failed)
    }

    /// Pair-verify with saved credentials, then encrypt the connection.
    fn pair_verify(&mut self, credentials: &Credentials) -> Result<(), CastError> {
        use pairing::tlv;
        if credentials.screen {
            self.screen_id = Some(String::from_utf8_lossy(&credentials.id).into_owned());
        }
        let hkp = self.code_pairing();
        let (verify, m1) = hap::Verify::new().ok_or_else(internal)?;
        let m2 = self.pairing_request("/pair-verify", hkp, &m1)?;
        if m2.status != 200 || tlv::get(&m2.raw, tlv::ERROR).is_some() {
            return Err(credentials_refused());
        }
        let (m3, shared) = verify
            .respond(credentials, &m2.raw)
            .ok_or_else(credentials_refused)?;
        let m4 = self.pairing_request("/pair-verify", hkp, &m3)?;
        if m4.status != 200 || tlv::get(&m4.raw, tlv::ERROR).is_some() {
            return Err(credentials_refused());
        }
        self.secure = Some(secure::Secure::new(&shared).ok_or_else(internal)?);
        self.shared = Some(shared);
        Ok(())
    }
}

/// A PIN pairing in progress: the receiver shows the code; `finish` completes it on the same
/// connection (receivers tie the code to the connection that asked for it).
pub struct PinPairing {
    connection: Connection,
    salt: Vec<u8>,
    server_public: Vec<u8>,
}

/// Ask the receiver to show a pairing PIN on screen.
pub fn pair_start(address: SocketAddr) -> Result<PinPairing, CastError> {
    if receiver_info(address).is_some_and(|info| apple_tv(&info)) {
        match pair_begin(address, true) {
            Err(error) if error.code != ErrorCode::NetworkUnreachable => {}
            begun => return begun,
        }
    }
    pair_begin(address, false)
}

/// `screen`: the kind of pairing Apple TVs want from who sends a screen.
fn pair_begin(address: SocketAddr, screen: bool) -> Result<PinPairing, CastError> {
    let mut connection = Connection::open(address)?;
    let session = new_session_id()?;
    let screen_id = screen.then(new_session_id).transpose()?;
    let mut headers = vec![("X-Apple-HKP", if screen { "5" } else { "3" })];
    if let Some(id) = &screen_id {
        headers.push(("X-Apple-Client-ID", id));
        headers.push(("X-Apple-SupportedPINLengths", "4"));
    }
    let response = connection.request("POST", "/pair-pin-start", &session, None, &headers)?;
    debug_pairing("/pair-pin-start", &response);
    connection.screen_id = screen_id;
    match response.status {
        // Pair-setup M1 right away: the receiver shows (or refreshes) the code at this step.
        200 => {
            let hkp = connection.code_pairing();
            let (salt, server_public) = connection.srp_begin(hkp, false)?;
            Ok(PinPairing {
                connection,
                salt,
                server_public,
            })
        }
        404 | 501 => Err(CastError {
            code: ErrorCode::UnsupportedMode,
            message: "Il ricevitore AirPlay non mostra un PIN per l'abbinamento.",
        }),
        // Not even a code opens it: its settings leave us out (a Mac open to its own user only).
        403 | 470 => Err(CastError {
            code: ErrorCode::ReceiverRejected,
            message: "Il ricevitore AirPlay non accetta questo dispositivo: nelle sue impostazioni AirPlay consenti l'accesso a «Chiunque utilizzi la stessa rete».",
        }),
        status => Err(status_error(status)),
    }
}

impl PinPairing {
    /// Complete the pairing with the PIN read on the TV. Keep the result
    /// (`Credentials::encode`) and pass it to `play`/`probe` from now on: the PIN is needed only
    /// once per receiver.
    pub fn finish(mut self, pin: &str) -> Result<Credentials, CastError> {
        let pin = pin.trim();
        if pin.is_empty() || pin.len() > 16 || !pin.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(wrong_pin());
        }
        self.connection
            .pair_pin(&self.salt, &self.server_public, pin)
    }
}

/// Whether `UNYCAST_DEBUG` asks for a trace on stderr.
fn debugging() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("UNYCAST_DEBUG").is_some())
}

/// Pairing trace on stderr when `UNYCAST_DEBUG` is set.
fn debug_pairing(step: &str, response: &Response) {
    if debugging() {
        use pairing::tlv;
        let field = |kind| tlv::get(&response.raw, kind).map(|v| v.len());
        eprintln!(
            "[airplay] {step}: HTTP {} state={:?} error={:?} salt={:?} pk={:?} proof={:?} enc={:?}",
            response.status,
            tlv::get(&response.raw, tlv::STATE),
            tlv::get(&response.raw, tlv::ERROR),
            field(tlv::SALT),
            field(tlv::PUBLIC_KEY),
            field(tlv::PROOF),
            field(tlv::ENCRYPTED),
        );
    }
}

fn expect_ok(response: Response) -> Result<(), CastError> {
    if response.status == 200 {
        Ok(())
    } else {
        Err(status_error(response.status))
    }
}

fn pin_required() -> CastError {
    CastError {
        code: ErrorCode::PairingRequired,
        message: "Il ricevitore AirPlay chiede un PIN: abbinalo una volta con il codice mostrato sulla TV.",
    }
}

/// Whether the receiver says it is protected by a password; `None` if it does not tell.
fn wants_password(address: SocketAddr) -> Option<bool> {
    let flags = receiver_info(address)?.get("statusFlags")?.int()?;
    Some(flags & STATUS_PASSWORD != 0)
}

/// What the receiver says of itself before any pairing.
fn receiver_info(address: SocketAddr) -> Option<bplist::Value> {
    let mut connection = Connection::open(address).ok()?;
    let info = connection
        .request("GET", "/info", &new_session_id().ok()?, None, &[])
        .ok()?;
    bplist::decode(&info.raw)
}

/// An Apple TV with HomeKit pairing: it lets a sender show its screen only if the pairing asked
/// for that. Receiver apps that pose as older Apple TVs do not announce that pairing.
fn apple_tv(info: &bplist::Value) -> bool {
    let model = info.get("model").and_then(bplist::Value::text);
    model.is_some_and(|model| model.starts_with("AppleTV"))
        && mirror::features(info).is_some_and(mirror::apple)
}

fn password_required() -> CastError {
    CastError {
        code: ErrorCode::PasswordRequired,
        message: "Il ricevitore AirPlay è protetto da una password: chiedila a chi lo gestisce.",
    }
}

fn wrong_password() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "Password AirPlay errata.",
    }
}

fn locked() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "Troppi codici AirPlay errati: attendi qualche minuto e riprova.",
    }
}

fn credentials_refused() -> CastError {
    CastError {
        code: ErrorCode::PairingRequired,
        message: "L'abbinamento AirPlay salvato non è più valido: ripeti l'abbinamento con il PIN.",
    }
}

fn wrong_pin() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "PIN AirPlay errato: ripeti l'abbinamento con il codice mostrato sulla TV.",
    }
}

fn pairing_failed() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "Il ricevitore AirPlay ha interrotto l'abbinamento.",
    }
}

/// Playback state from the `/playback-info` property list.
fn state_from_info(plist: &str) -> PlaybackState {
    if !plist.contains("<key>") {
        return PlaybackState::Idle; // nothing loaded
    }
    let ready = plist_value(plist, "readyToPlay").is_some_and(|v| v == "1" || v == "true");
    let rate = plist_value(plist, "rate")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    match (ready, rate > 0.0) {
        (_, true) => PlaybackState::Playing,
        (true, false) => PlaybackState::Paused,
        (false, false) => PlaybackState::Loading,
    }
}

/// Value after `<key>name</key>`: the text of `<real>`/`<integer>`/`<string>`, or "true"/"false".
fn plist_value<'a>(plist: &'a str, name: &str) -> Option<&'a str> {
    let after = plist
        .split(&format!("<key>{name}</key>"))
        .nth(1)?
        .trim_start();
    if after.starts_with("<true/>") {
        return Some("true");
    }
    if after.starts_with("<false/>") {
        return Some("false");
    }
    let open = after.strip_prefix('<')?;
    let tag_end = open.find('>')?;
    let value = &open[tag_end + 1..];
    value.split('<').next().map(str::trim)
}

/// Sender identifier for the life of the process (receivers use it to recognise the sender).
fn device_id() -> &'static str {
    use std::sync::OnceLock;
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut b = [0u8; 6];
        let _ = SystemRandom::new().fill(&mut b);
        b[0] = (b[0] | 0x02) & 0xFE; // locally administered, unicast
        let parts: Vec<String> = b.iter().map(|x| format!("{x:02X}")).collect();
        parts.join(":")
    })
}

fn new_session_id() -> Result<String, CastError> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut b = [0u8; 16];
    SystemRandom::new().fill(&mut b).map_err(|_| internal())?;
    b[6] = (b[6] & 0x0F) | 0x40;
    b[8] = (b[8] & 0x3F) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02X}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

fn status_error(status: u16) -> CastError {
    match status {
        401 | 403 | 470 => CastError {
            code: ErrorCode::ReceiverRejected,
            message: "Il ricevitore AirPlay richiede l'abbinamento o una password: video da URL non disponibile.",
        },
        _ => rejected(),
    }
}

fn local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local() || ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_loopback(),
    }
}

fn rejected() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "Il ricevitore AirPlay ha rifiutato il comando.",
    }
}

fn unreachable() -> CastError {
    CastError {
        code: ErrorCode::NetworkUnreachable,
        message: "Impossibile comunicare con il ricevitore AirPlay.",
    }
}

fn internal() -> CastError {
    CastError {
        code: ErrorCode::Internal,
        message: "Errore interno del provider AirPlay.",
    }
}

#[cfg(test)]
mod tests;
