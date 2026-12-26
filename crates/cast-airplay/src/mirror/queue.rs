//! Video from a URL on recent Apple receivers, without FairPlay: the receiver fetches it itself,
//! so a live HLS playlist shows a screen with a few seconds of delay.
//!
//! `POST /play` no longer shows anything there. The session is an RTSP one with a control stream
//! (type 130), and the video goes into a play queue with `POST /command`; the receiver tells how
//! it goes on the event channel. A second session, for remote control only, stays open next to
//! it: without one some versions fetch the video and keep it off the screen.
//!
//! What to send was learnt from the discussions of pyatv (#2846, #2899) and from the notes of
//! send-airplay2, tried by their authors on tvOS 26.5 to 27.2.1. The code is ours.

use super::*;

/// Kind of client the control stream is for.
const CONTROL_CLIENT: &str = "A6B27562-B43A-4F2D-B75F-82391E250194";
/// Time to fetch the playlist and a few segments and show the first picture.
const START_WAIT: Duration = Duration::from_secs(15);

/// A video playing from a URL. Dropping it ends the session.
pub struct Playing {
    main: Side,
    _remote: Option<Side>,
    stopped: Mutex<Option<StopOutcome>>,
}

/// A recent Apple TV: it plays from a queue, and may refuse a screen without FairPlay.
pub fn is_apple_tv(address: SocketAddr) -> bool {
    crate::receiver_info(address).is_some_and(|info| crate::apple_tv(&info))
}

/// Whether the receiver has a play queue: recent Apple TVs and Macs.
pub fn supported_by(address: SocketAddr) -> bool {
    crate::receiver_info(address)
        .as_ref()
        .and_then(features)
        .is_some_and(apple)
}

/// Play `url` and wait until the receiver says that it is playing.
pub fn start<'a>(
    address: SocketAddr,
    access: impl Into<Access<'a>>,
    url: &str,
) -> Result<Playing, CastError> {
    start_within(address, access.into(), url, START_WAIT)
}

pub(super) fn start_within(
    address: SocketAddr,
    mut access: Access,
    url: &str,
    wait: Duration,
) -> Result<Playing, CastError> {
    if access.password.is_some() && wants_password(address) == Some(false) {
        access.password = None;
    }
    let apple_tv = is_apple_tv(address);
    match attempt(address, access, url, wait, apple_tv, false) {
        // Versions differ in the clock they want. Not on a Mac, where someone has to accept.
        Err(error)
            if apple_tv
                && matches!(error.code, ErrorCode::ReceiverRejected | ErrorCode::Timeout) =>
        {
            trace(&format!("{error}: trying again on the receiver's clock"));
            attempt(address, access, url, wait, apple_tv, true)
        }
        result => result,
    }
}

fn attempt(
    address: SocketAddr,
    access: Access,
    url: &str,
    wait: Duration,
    apple_tv: bool,
    receiver_clock: bool,
) -> Result<Playing, CastError> {
    let remote = if apple_tv {
        let side = Side::open(address, access, Use::Remote);
        if let Err(error) = &side {
            trace(&format!("no remote control session: {error}"));
        }
        side.ok()
    } else {
        None
    };
    let main = Side::open(address, access, Use::Video { receiver_clock })?;
    main.play(url)?;
    main.keep_alive()?;
    main.wait_playing(wait)?;
    Ok(Playing {
        main,
        _remote: remote,
        stopped: Mutex::new(None),
    })
}

impl Playing {
    pub fn status(&self) -> Result<PlaybackState, CastError> {
        if self.stopped.lock().is_ok_and(|stopped| stopped.is_some()) {
            return Ok(PlaybackState::Idle);
        }
        Ok(match self.main.shared.ended() {
            Some(End::Closed) => PlaybackState::Idle,
            Some(End::Lost) => PlaybackState::Failed,
            None => self
                .main
                .shared
                .playback()
                .unwrap_or(PlaybackState::Loading),
        })
    }

    /// End the session. Repeated stops return the same outcome.
    pub fn stop(&self) -> Result<StopOutcome, CastError> {
        let mut stopped = self.stopped.lock().map_err(|_| internal())?;
        if let Some(outcome) = *stopped {
            return Ok(outcome);
        }
        let outcome = if self.main.shared.ended().is_some() {
            StopOutcome::AlreadyIdle
        } else {
            self.main.shared.halt();
            // Closing is what takes the video off the screen; a stop command only pauses it.
            if let Ok(mut connection) = self.main.control.lock() {
                let _ = self.main.request(&mut connection, "TEARDOWN", None);
            }
            StopOutcome::Stopped
        };
        self.main.close();
        if let Some(remote) = &self._remote {
            remote.close();
        }
        *stopped = Some(outcome);
        Ok(outcome)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    Video { receiver_clock: bool },
    Remote,
}

/// One session with its connection and threads.
struct Side {
    shared: Arc<Shared>,
    control: Arc<Mutex<Connection>>,
    uri: String,
    session: String,
}

impl Side {
    fn open(address: SocketAddr, access: Access, purpose: Use) -> Result<Self, CastError> {
        let connection = connect(address, access)?;
        connection
            .socket
            .set_read_timeout(Some(SETUP_TIMEOUT))
            .map_err(|_| internal())?;
        let local = connection.socket.local_addr().map_err(|_| internal())?.ip();
        let side = Self {
            shared: Arc::default(),
            control: Arc::new(Mutex::new(connection)),
            uri: format!("rtsp://{address}/{}", random_u64()? >> 1),
            session: new_session_id()?,
        };
        let ports = Ports::bind(local)?;
        let receiver_clock = purpose
            == Use::Video {
                receiver_clock: true,
            };
        if purpose != Use::Remote && !receiver_clock {
            let timing = ports.timing.try_clone().map_err(|_| internal())?;
            serve_clock(timing, address.ip(), side.shared.clone())?;
        }
        let setup = Setup {
            address,
            credentials: access.credentials,
            delay: DEFAULT_DELAY,
            ports: &ports,
            shared: &side.shared,
            receiver_clock,
        };
        {
            let mut connection = side.control.lock().map_err(|_| internal())?;
            let mut fields = setup.session_fields(&side.session, &connection)?;
            fields.retain(|(key, _)| {
                key != "isScreenMirroringSession"
                    && (purpose != Use::Remote || !key.starts_with("timing"))
            });
            if purpose == Use::Remote {
                fields.push(("isRemoteControlOnly".into(), Value::Bool(true)));
                fields.push(("timingProtocol".into(), "None".into()));
            }
            let answer = setup
                .request(
                    &mut connection,
                    &side.uri,
                    &side.session,
                    Value::Dict(fields),
                )
                .map_err(|(_, error)| error)?;
            setup.answered(&answer, &connection, &mut false);
            // tvOS 27 refuses this one over HTTP or before the session.
            connection.request("GET", "/info", &side.session, None, &[])?;
            side.request(&mut connection, "RECORD", None)?;
            connection
                .socket
                .set_read_timeout(Some(REQUEST_TIMEOUT))
                .map_err(|_| internal())?;
        }
        if purpose == Use::Remote {
            side.keep_alive()?;
        }
        Ok(side)
    }

    fn request(
        &self,
        connection: &mut Connection,
        method: &str,
        body: Option<&Value>,
    ) -> Result<Option<Value>, CastError> {
        let body = body.map(bplist::encode);
        let answer = connection.request(
            method,
            &self.uri,
            &self.session,
            body.as_deref().map(|body| (PLIST, body)),
            &[],
        )?;
        if !(200..300).contains(&answer.status) {
            return Err(refused(answer.status));
        }
        Ok(bplist::decode(&answer.raw))
    }

    /// Open the control stream and put `url` in the play queue. Nothing else may use the
    /// connection meanwhile: receivers close it if a feedback request comes in between.
    fn play(&self, url: &str) -> Result<(), CastError> {
        let mut connection = self.control.lock().map_err(|_| internal())?;
        let stream = dict([
            ("type", Value::Int(130)),
            ("controlType", Value::Int(1)),
            (
                "channelID",
                format!("{}-RCS-1", device_id()).as_str().into(),
            ),
            ("clientUUID", new_session_id()?.as_str().into()),
            ("clientTypeUUID", CONTROL_CLIENT.into()),
        ]);
        let body = dict([("streams", Value::Array(vec![stream]))]);
        let id = self
            .request(&mut connection, "SETUP", Some(&body))?
            .as_ref()
            .and_then(|answer| answer.get("streams"))
            .and_then(|streams| streams.array().first()?.get("streamID")?.int())
            .ok_or_else(rejected)?
            .to_string();

        let item = new_session_id()?;
        let commands = [
            dict([
                ("type", "insertPlayQueueItem".into()),
                (
                    "item",
                    dict([
                        ("uuid", item.as_str().into()),
                        ("mediaType", "file".into()),
                        ("Content-Location", url.into()),
                    ]),
                ),
            ]),
            dict([
                ("type", "setProperty".into()),
                ("property", "isInterestedInDateRange".into()),
                ("value", Value::Bool(true)),
                ("item", dict([("uuid", item.as_str().into())])),
            ]),
            dict([
                ("type", "setProperty".into()),
                ("property", "actionAtItemEnd".into()),
                ("value", Value::Int(1)),
            ]),
            // The queue starts paused.
            dict([("type", "setRate".into()), ("rate", Value::Real(1.0))]),
        ];
        for command in &commands {
            let body = bplist::dictionary([(
                "params",
                dict([("data", Value::Data(bplist::encode(command)))]),
            )]);
            let headers = [("X-Apple-ProtocolVersion", "1"), ("X-Apple-StreamID", &id)];
            let answer = connection.request(
                "POST",
                "/command",
                &self.session,
                Some((PLIST, &body)),
                &headers,
            )?;
            if !(200..300).contains(&answer.status) {
                return Err(refused(answer.status));
            }
        }
        Ok(())
    }

    fn keep_alive(&self) -> Result<(), CastError> {
        send_feedback(
            self.control.clone(),
            self.session.clone(),
            self.shared.clone(),
        )
    }

    fn wait_playing(&self, wait: Duration) -> Result<(), CastError> {
        let deadline = Instant::now() + wait;
        loop {
            match self.shared.playback() {
                Some(PlaybackState::Playing) => return Ok(()),
                Some(PlaybackState::Failed | PlaybackState::Idle) => return Err(not_shown()),
                _ => {}
            }
            if self.shared.pause(Duration::from_millis(50)) {
                return Err(not_shown());
            }
            if Instant::now() > deadline {
                return Err(CastError {
                    code: ErrorCode::Timeout,
                    message: "Il ricevitore AirPlay non ha avviato il video in tempo.",
                });
            }
        }
    }

    fn close(&self) {
        self.shared.halt();
        if let Ok(connection) = self.control.try_lock() {
            let _ = connection.socket.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Side {
    fn drop(&mut self) {
        self.close();
    }
}

const PLIST: &str = "application/x-apple-binary-plist";

/// State told by a complete event: a property list that often wraps another one.
pub(super) fn reported_state(request: &[u8]) -> Option<PlaybackState> {
    let body = request.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let outer = bplist::decode(&request[body..])?;
    let inner = match outer.get("params").and_then(|params| params.get("data")) {
        Some(Value::Data(data)) => bplist::decode(data)?,
        _ => outer,
    };
    if inner.get("type")?.text()? != "playbackState" {
        return None;
    }
    let state = inner
        .get("params")
        .and_then(|params| params.get("playbackState"))
        .or_else(|| inner.get("name"))?
        .text()?;
    trace(&format!("the receiver says: {state}"));
    Some(match state.to_ascii_lowercase().as_str() {
        "playing" => PlaybackState::Playing,
        "paused" => PlaybackState::Paused,
        "loading" => PlaybackState::Loading,
        "stopped" | "idle" | "ended" => PlaybackState::Idle,
        "failed" | "error" => PlaybackState::Failed,
        _ => return None,
    })
}

fn not_shown() -> CastError {
    CastError {
        code: ErrorCode::ReceiverRejected,
        message: "Il ricevitore AirPlay non ha riprodotto il video.",
    }
}
