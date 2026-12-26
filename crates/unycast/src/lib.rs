//! Discovery and media sessions for applications embedding UnyCast.
#![doc = include_str!("../../../docs/integrazione.md")]

pub use cast_core::{
    Capability, CastError, Device, Endpoint, ErrorCode, MediaSource, Mode, PlaybackState, Protocol,
    StopOutcome, StreamKind, Support,
};
pub use cast_discovery::{DiscoveryFailure, DiscoverySnapshot, discover_all as discover};

mod watch;
pub use cast_stream::{
    AccessUnit, FrameSink, Sinks, Stream, StreamConfig, StreamStats, access_units, adts_frames,
    adts_sample_rate,
};
pub use watch::{DiscoveryWatch, watch};

use serde::Serialize;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::{Host, Url};

#[derive(Debug, Serialize)]
pub struct CastingOption<'a> {
    pub endpoint: &'a Endpoint,
    pub mode: Mode,
    pub support: Support,
}

/// List the modes implemented by this build for the detected endpoints.
/// This is a local check. Use `probe_media` to check receiver reachability.
pub fn options(device: &Device, mode: Mode) -> impl Iterator<Item = CastingOption<'_>> {
    device.endpoints.iter().map(move |endpoint| CastingOption {
        endpoint,
        mode,
        support: match mode {
            _ if announced_unsupported(endpoint, mode) => Support::Unsupported,
            Mode::Media if backend(endpoint).is_ok() => Support::Experimental,
            // Mirror = live stream produced by the host: Cast Streaming or HLS on Google Cast,
            // screen mirroring or HLS on AirPlay.
            Mode::Mirror
                if matches!(
                    backend(endpoint),
                    Ok(Backend::GoogleCast(_) | Backend::AirPlay(_))
                ) =>
            {
                Support::Experimental
            }
            _ => Support::Unsupported,
        },
    })
}

/// Discovery already knows the receiver cannot do it (e.g. AirPlay with a password).
fn announced_unsupported(endpoint: &Endpoint, mode: Mode) -> bool {
    endpoint
        .capabilities
        .iter()
        .any(|capability| capability.mode == mode && capability.support == Support::Unsupported)
}

/// Check that the selected endpoint responds to the media control protocol.
/// A successful probe does not establish support for a particular file or codec.
pub fn probe_media(endpoint: &Endpoint) -> Result<(), CastError> {
    match backend(endpoint)? {
        Backend::GoogleCast(address) => cast_google::probe(address),
        Backend::Dlna(url) => cast_dlna::probe(url).map(|_| ()),
        Backend::AirPlay(address) => cast_airplay::probe(address, None),
    }
}

/// How a live stream reaches a Google Cast or AirPlay receiver.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Transport {
    /// Google Cast: Cast Streaming when the receiver accepts it, otherwise HLS.
    /// AirPlay: screen mirroring on AirPlay 2 receivers, HLS on the others. Recent Apple TVs get
    /// HLS first, and mirroring if they do not show it: they are likely to want FairPlay for that.
    #[default]
    Auto,
    /// Cast Streaming or AirPlay 2 screen mirroring only (less than a second of delay).
    Streaming,
    /// HLS that the receiver fetches (a few seconds of delay).
    Hls,
}

/// Options for starting a playback or a live stream.
#[derive(Clone, Debug, Default)]
pub struct CastOptions {
    /// Stop another app running on the receiver (Google Cast) instead of failing with
    /// `SessionConflict`. Set it only after the user confirmed.
    pub replace_running_app: bool,
    /// Transport for live streams.
    pub transport: Transport,
    /// Saved AirPlay pairing (`airplay_pair_finish`) for receivers that require a PIN.
    pub airplay_credentials: Option<String>,
    /// Password of an AirPlay 2 receiver protected by one (`PasswordRequired`), for `mirror`.
    /// It is needed at every session; ignored if the receiver asks for none.
    pub airplay_password: Option<String>,
    /// AirPlay 2 screen mirroring: time between capture and playback, 250 ms by default. Raise
    /// it when the TV drops pictures or sound.
    pub target_delay_ms: Option<u32>,
}

fn airplay_credentials(
    options: &CastOptions,
) -> Result<Option<cast_airplay::Credentials>, CastError> {
    match options.airplay_credentials.as_deref() {
        None | Some("") => Ok(None),
        Some(text) => cast_airplay::Credentials::decode(text)
            .map(Some)
            .ok_or(CastError {
                code: ErrorCode::PairingRequired,
                message: "Credenziali AirPlay non valide: ripeti l'abbinamento con il PIN.",
            }),
    }
}

pub use cast_airplay::PinPairing as AirPlayPinPairing;

/// Ask an AirPlay receiver to show a pairing PIN on screen. Then call `finish` on the result
/// with the code the user reads on the TV: it returns credentials to save (they contain a
/// private key: store them like a password) and pass in `CastOptions::airplay_credentials`.
pub fn airplay_pair_start(endpoint: &Endpoint) -> Result<AirPlayPinPairing, CastError> {
    match backend(endpoint)? {
        Backend::AirPlay(address) => cast_airplay::pair_start(address),
        _ => Err(airplay_only()),
    }
}

fn airplay_only() -> CastError {
    CastError {
        code: ErrorCode::UnsupportedMode,
        message: "L'abbinamento con PIN riguarda solo AirPlay.",
    }
}

/// Start playback on the exact endpoint selected by the host application.
pub fn play(endpoint: &Endpoint, media: &MediaSource) -> Result<Session, CastError> {
    play_with(endpoint, media, CastOptions::default())
}

/// `play` with options.
pub fn play_with(
    endpoint: &Endpoint,
    media: &MediaSource,
    options: CastOptions,
) -> Result<Session, CastError> {
    let playback = match backend(endpoint)? {
        Backend::GoogleCast(address) => Playback::GoogleCast(cast_google::play_with(
            address,
            media,
            options.replace_running_app,
        )?),
        Backend::Dlna(url) => Playback::Dlna(cast_dlna::play_with_mime(
            url,
            media.url(),
            media.mime_type(),
        )?),
        Backend::AirPlay(address) => {
            let credentials = airplay_credentials(&options)?;
            Playback::AirPlay(Box::new(cast_airplay::play(
                address,
                media.url(),
                0.0,
                credentials.as_ref(),
            )?))
        }
    };
    Ok(Session {
        endpoint_id: endpoint.id.clone(),
        protocol: endpoint.protocol,
        playback,
    })
}

pub use cast_google::RunningApp;

/// Applications running on a Google Cast receiver (diagnostics, session conflicts).
pub fn running_apps(endpoint: &Endpoint) -> Result<Vec<RunningApp>, CastError> {
    match backend(endpoint)? {
        Backend::GoogleCast(address) => cast_google::running_apps(address),
        Backend::Dlna(_) | Backend::AirPlay(_) => Err(CastError {
            code: ErrorCode::UnsupportedMode,
            message: "Disponibile solo per Google Cast.",
        }),
    }
}

/// Show a live stream produced by the host on the selected receiver.
/// The stream must already hold a few segments (`Stream::wait_ready`).
pub fn mirror(endpoint: &Endpoint, stream: &Stream) -> Result<Session, CastError> {
    mirror_with(endpoint, stream, CastOptions::default())
}

/// `mirror` with options.
pub fn mirror_with(
    endpoint: &Endpoint,
    stream: &Stream,
    options: CastOptions,
) -> Result<Session, CastError> {
    match backend(endpoint)? {
        Backend::GoogleCast(address) => {
            if options.transport != Transport::Hls {
                match mirror_streaming(endpoint, address, stream, &options) {
                    Ok(session) => return Ok(session),
                    Err(error)
                        if options.transport == Transport::Auto
                            && matches!(
                                error.code,
                                ErrorCode::ReceiverRejected | ErrorCode::UnsupportedMode
                            ) => {}
                    Err(error) => return Err(error),
                }
            }
            let url = stream.url_for(address.ip())?;
            let source = MediaSource::live(&url, "application/x-mpegurl")?;
            play_with(endpoint, &source, options)
        }
        Backend::AirPlay(address)
            if options.transport == Transport::Streaming
                || (options.transport == Transport::Auto
                    && announced_unsupported(endpoint, Mode::Media)) =>
        {
            if options.transport == Transport::Auto
                && cast_airplay::mirror::queue::is_apple_tv(address)
            {
                match mirror_queue(endpoint, address, stream, &options) {
                    Err(error)
                        if matches!(
                            error.code,
                            ErrorCode::ReceiverRejected
                                | ErrorCode::UnsupportedMode
                                | ErrorCode::Timeout
                        ) => {}
                    result => return result,
                }
            }
            mirror_airplay(endpoint, address, stream, &options)
        }
        Backend::AirPlay(address)
            if announced_unsupported(endpoint, Mode::Media)
                && cast_airplay::mirror::queue::supported_by(address) =>
        {
            mirror_queue(endpoint, address, stream, &options)
        }
        // Other AirPlay receivers fetch the HLS playlist themselves (`POST /play`). They keep up
        // close to the live edge: one segment behind measured about 2 s with 0.5 s segments.
        Backend::AirPlay(address) => {
            let url = stream.url_for_behind(address.ip(), AIRPLAY_START_BEHIND)?;
            let source = MediaSource::live(&url, "application/x-mpegurl")?;
            play_with(endpoint, &source, options)
        }
        Backend::Dlna(_) => Err(CastError {
            code: ErrorCode::UnsupportedMode,
            message: "La trasmissione live su DLNA non è ancora disponibile.",
        }),
    }
}

/// Segments behind the live edge for AirPlay playlists.
const AIRPLAY_START_BEHIND: u32 = 1;

/// Handle to one playback. The host can move it to a worker and query or stop it.
/// Dropping the handle performs no network I/O.
pub struct Session {
    endpoint_id: String,
    protocol: Protocol,
    playback: Playback,
}

impl Session {
    pub fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub fn status(&self) -> Result<PlaybackState, CastError> {
        match &self.playback {
            Playback::GoogleCast(playback) => playback.status(),
            Playback::Dlna(playback) => playback.status(),
            Playback::AirPlay(playback) => playback.status(),
            Playback::Streaming(playback) => playback.status(),
            Playback::AirPlayMirror(playback) => playback.mirroring.status(),
            Playback::AirPlayQueue(playback) => playback.status(),
        }
    }

    pub fn stop(&mut self) -> Result<StopOutcome, CastError> {
        match &mut self.playback {
            Playback::GoogleCast(playback) => playback.stop(),
            Playback::Dlna(playback) => playback.stop(),
            Playback::AirPlay(playback) => playback.stop(),
            Playback::Streaming(playback) => playback.stop(),
            Playback::AirPlayQueue(playback) => playback.stop(),
            Playback::AirPlayMirror(playback) => {
                playback.sinks.remove(playback.sink);
                playback.mirroring.stop()
            }
        }
    }
}

enum Playback {
    GoogleCast(cast_google::Playback),
    Dlna(cast_dlna::Playback),
    AirPlay(Box<cast_airplay::Playback>),
    Streaming(StreamingPlayback),
    AirPlayMirror(AirPlayMirror),
    AirPlayQueue(Box<cast_airplay::mirror::queue::Playing>),
}

/// An AirPlay 2 screen mirroring session fed by a `Stream` through a sink.
struct AirPlayMirror {
    mirroring: Arc<cast_airplay::mirror::Mirroring>,
    sinks: Arc<cast_stream::Sinks>,
    sink: u64,
}

struct AirPlaySink {
    /// Weak: dropping the session ends it, and the stream then forgets this sink.
    mirroring: std::sync::Weak<cast_airplay::mirror::Mirroring>,
    sinks: std::sync::Weak<cast_stream::Sinks>,
}

impl cast_stream::FrameSink for AirPlaySink {
    fn video(&mut self, access_unit: &[u8], pts_us: u64, _keyframe: bool) -> bool {
        let Some(mirroring) = self.mirroring.upgrade() else {
            return false;
        };
        let going = mirroring.send_video(access_unit, pts_us);
        if mirroring.take_keyframe_request()
            && let Some(sinks) = self.sinks.upgrade()
        {
            sinks.request_keyframe();
        }
        going
    }

    fn audio(&mut self, adts_frame: &[u8], pts_us: u64) -> bool {
        self.mirroring
            .upgrade()
            .is_some_and(|mirroring| mirroring.send_audio(adts_frame, pts_us))
    }
}

fn airplay_access<'a>(
    credentials: Option<&'a cast_airplay::Credentials>,
    options: &'a CastOptions,
) -> cast_airplay::mirror::Access<'a> {
    cast_airplay::mirror::Access {
        credentials,
        password: options
            .airplay_password
            .as_deref()
            .filter(|p| !p.is_empty()),
    }
}

/// Segments in the playlist before a receiver with a play queue is sent to it.
const QUEUE_SEGMENTS: usize = 3;

/// The HLS playlist in the play queue of an Apple receiver.
fn mirror_queue(
    endpoint: &Endpoint,
    address: SocketAddr,
    stream: &Stream,
    options: &CastOptions,
) -> Result<Session, CastError> {
    let credentials = airplay_credentials(options)?;
    let access = airplay_access(credentials.as_ref(), options);
    stream.wait_ready(QUEUE_SEGMENTS, Duration::from_secs(15))?;
    let url = stream.url_for(address.ip())?;
    let playing = cast_airplay::mirror::queue::start(address, access, &url)?;
    Ok(Session {
        endpoint_id: endpoint.id.clone(),
        protocol: endpoint.protocol,
        playback: Playback::AirPlayQueue(Box::new(playing)),
    })
}

fn mirror_airplay(
    endpoint: &Endpoint,
    address: SocketAddr,
    stream: &Stream,
    options: &CastOptions,
) -> Result<Session, CastError> {
    let credentials = airplay_credentials(options)?;
    let access = airplay_access(credentials.as_ref(), options);
    let mirroring = Arc::new(cast_airplay::mirror::start(
        address,
        access,
        options
            .target_delay_ms
            .map(|ms| Duration::from_millis(ms.into())),
    )?);
    let sinks = stream.sinks();
    let sink = sinks.add(Box::new(AirPlaySink {
        mirroring: Arc::downgrade(&mirroring),
        sinks: Arc::downgrade(&sinks),
    }));
    Ok(Session {
        endpoint_id: endpoint.id.clone(),
        protocol: endpoint.protocol,
        playback: Playback::AirPlayMirror(AirPlayMirror {
            mirroring,
            sinks,
            sink,
        }),
    })
}

/// A Cast Streaming session fed by a `Stream` through a sink.
struct StreamingPlayback {
    mirroring: Arc<Mutex<Option<cast_google::streaming::Mirroring>>>,
    sinks: Arc<cast_stream::Sinks>,
    sink: u64,
    stopped: Option<StopOutcome>,
}

impl StreamingPlayback {
    fn status(&self) -> Result<PlaybackState, CastError> {
        let guard = self.mirroring.lock().map_err(|_| internal())?;
        Ok(match guard.as_ref() {
            None => PlaybackState::Idle,
            Some(mirroring) if mirroring.ended() => PlaybackState::Idle,
            Some(mirroring) => match mirroring.last_feedback() {
                None => PlaybackState::Loading,
                // A receiver gives up after 15 s without media: until then a blocked network
                // can come back and the session goes on.
                Some(at) if at.elapsed() < Duration::from_secs(15) => PlaybackState::Playing,
                Some(_) => PlaybackState::Failed,
            },
        })
    }

    fn stop(&mut self) -> Result<StopOutcome, CastError> {
        if let Some(outcome) = self.stopped {
            return Ok(outcome);
        }
        self.sinks.remove(self.sink);
        let mirroring = self.mirroring.lock().map_err(|_| internal())?.take();
        let outcome = match mirroring {
            Some(mirroring) => match mirroring.stop() {
                Ok(()) => StopOutcome::Stopped,
                // The receiver already closed the app (replaced or stopped from the TV).
                Err(error) if error.code == ErrorCode::ReceiverRejected => {
                    StopOutcome::SourceChanged
                }
                Err(error) => return Err(error),
            },
            None => StopOutcome::AlreadyIdle,
        };
        self.stopped = Some(outcome);
        Ok(outcome)
    }
}

/// Forwards stream frames to a Cast Streaming session, starting from a keyframe.
struct StreamingSink {
    mirroring: Arc<Mutex<Option<cast_google::streaming::Mirroring>>>,
    sinks: std::sync::Weak<cast_stream::Sinks>,
    first_pts: Option<u64>,
}

impl StreamingSink {
    fn with<R>(&self, f: impl FnOnce(&mut cast_google::streaming::Mirroring) -> R) -> Option<R> {
        let mut guard = self.mirroring.lock().ok()?;
        guard.as_mut().map(f)
    }
}

impl cast_stream::FrameSink for StreamingSink {
    fn video(&mut self, access_unit: &[u8], pts_us: u64, keyframe: bool) -> bool {
        if self.first_pts.is_none() {
            if !keyframe {
                return true;
            }
            self.first_pts = Some(pts_us);
        }
        let at = Duration::from_micros(pts_us.saturating_sub(self.first_pts.unwrap_or(pts_us)));
        let wanted = self.with(|m| {
            let _ = m.send_video(access_unit, at, keyframe);
            m.take_keyframe_request()
        });
        match wanted {
            None => false,
            Some(true) => {
                if let Some(sinks) = self.sinks.upgrade() {
                    sinks.request_keyframe();
                }
                true
            }
            Some(false) => true,
        }
    }

    fn audio(&mut self, adts_frame: &[u8], pts_us: u64) -> bool {
        let Some(first) = self.first_pts else {
            return true; // wait for the first video keyframe
        };
        if pts_us < first {
            return true;
        }
        let at = Duration::from_micros(pts_us - first);
        self.with(|m| {
            let _ = m.send_audio(adts_frame, at);
        })
        .is_some()
    }
}

fn mirror_streaming(
    endpoint: &Endpoint,
    address: SocketAddr,
    stream: &Stream,
    options: &CastOptions,
) -> Result<Session, CastError> {
    use cast_google::streaming::{AudioOffer, Offer, VideoOffer};
    let (sample_rate, channels) = stream.audio_format().unwrap_or((48_000, 2));
    let offer = Offer {
        video: Some(VideoOffer {
            codec: "h264",
            width: 1920,
            height: 1080,
            fps: 30,
            max_bitrate: 8_000_000,
        }),
        // ADTS frames as pushed into the stream: the mirroring receiver accepts them as they are.
        audio: Some(AudioOffer {
            codec: "aac",
            sample_rate,
            channels,
            bitrate: 128_000,
        }),
        target_delay_ms: 400,
    };
    let mirroring = cast_google::streaming::start(address, &offer, options.replace_running_app)?;
    let mirroring = Arc::new(Mutex::new(Some(mirroring)));
    let sinks = stream.sinks();
    let sink = sinks.add(Box::new(StreamingSink {
        mirroring: mirroring.clone(),
        sinks: Arc::downgrade(&sinks),
        first_pts: None,
    }));
    Ok(Session {
        endpoint_id: endpoint.id.clone(),
        protocol: endpoint.protocol,
        playback: Playback::Streaming(StreamingPlayback {
            mirroring,
            sinks,
            sink,
            stopped: None,
        }),
    })
}

fn internal() -> CastError {
    CastError {
        code: ErrorCode::Internal,
        message: "Errore interno della sessione.",
    }
}

enum Backend<'a> {
    GoogleCast(SocketAddr),
    Dlna(&'a str),
    AirPlay(SocketAddr),
}

fn backend(endpoint: &Endpoint) -> Result<Backend<'_>, CastError> {
    let invalid = || CastError {
        code: ErrorCode::InvalidEndpoint,
        message: "L’endpoint deve indicare un ricevitore sulla rete locale.",
    };
    let address = endpoint.address;
    let local = match address.ip() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local() || ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_loopback(),
    };
    match endpoint.protocol {
        Protocol::GoogleCast if local && address.port() != 0 => Ok(Backend::GoogleCast(address)),
        Protocol::GoogleCast => Err(invalid()),
        Protocol::Dlna => {
            let raw = endpoint.description_url.as_deref().ok_or_else(invalid)?;
            let url = Url::parse(raw).map_err(|_| invalid())?;
            if !local
                || url.scheme() != "http"
                || !matches!(url.host(), Some(Host::Ipv4(ip)) if IpAddr::from(ip) == address.ip())
                || url.port_or_known_default() != Some(address.port())
                || address.port() == 0
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid());
            }
            Ok(Backend::Dlna(raw))
        }
        Protocol::AirPlay if local && address.port() != 0 => Ok(Backend::AirPlay(address)),
        Protocol::AirPlay => Err(invalid()),
        _ => Err(CastError {
            code: ErrorCode::UnsupportedMode,
            message: "Questo protocollo non ha un provider di riproduzione media.",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(protocol: Protocol, description_url: Option<&str>) -> Endpoint {
        Endpoint {
            protocol,
            id: "endpoint".into(),
            address: "192.168.1.50:8009".parse().unwrap(),
            description_url: description_url.map(str::to_owned),
            capabilities: Vec::new(),
        }
    }

    #[test]
    fn offers_only_media_adapters_present_in_this_build() {
        let mut locked = endpoint(Protocol::AirPlay, None);
        locked.capabilities = vec![Capability {
            mode: Mode::Media,
            support: Support::Unsupported,
            audio: None,
            reason: None,
        }];
        let device = Device {
            id: "receiver".into(),
            name: "Receiver".into(),
            endpoints: vec![
                endpoint(Protocol::GoogleCast, None),
                endpoint(
                    Protocol::Dlna,
                    Some("http://192.168.1.50:8009/renderer.xml"),
                ),
                endpoint(Protocol::AirPlay, None),
                locked,
            ],
        };
        let support = |mode| {
            options(&device, mode)
                .map(|option| option.support)
                .collect::<Vec<_>>()
        };
        use Support::{Experimental as E, Unsupported as U};
        // An AirPlay receiver announced as unusable (password, no HLS) stays unsupported.
        assert_eq!(support(Mode::Media), [E, E, E, U]);
        assert_eq!(support(Mode::Mirror), [E, U, E, E]);
    }

    #[test]
    fn rejects_a_descriptor_from_another_endpoint_before_connecting() {
        let endpoint = endpoint(
            Protocol::Dlna,
            Some("http://192.168.1.51:8009/renderer.xml"),
        );
        assert_eq!(
            probe_media(&endpoint).unwrap_err().code,
            ErrorCode::InvalidEndpoint
        );
    }

    #[test]
    fn handles_can_move_to_an_application_worker() {
        fn assert_send<T: Send>() {}
        assert_send::<Session>();
        assert_send::<DiscoveryWatch>();
    }
}
