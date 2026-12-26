//! Node-API adapter for UnyCast.

use napi::bindgen_prelude::{Buffer, retain_current_module_for_unload_safety, spawn_blocking};
use napi::{Error, Result};
use napi_derive::napi;
use serde::Serialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use unycast::{
    CastError, CastOptions, Device, DiscoveryWatch, Endpoint, MediaSource, Mode, Session, Stream,
    StreamConfig,
};

#[napi]
pub async fn discover(timeout_ms: u32) -> Result<Value> {
    let timeout = duration(timeout_ms, 30_000)?;
    blocking(move || to_value(unycast::discover(timeout))).await
}

#[napi]
pub fn options(device: Value, mode: String) -> Result<Value> {
    let device: Device = serde_json::from_value(device)
        .map_err(|_| error("InvalidEndpoint", "Expected a device from discovery"))?;
    let mode: Mode = serde_json::from_value(Value::String(mode))
        .map_err(|_| error("UnsupportedMode", "Expected media, web or mirror"))?;
    to_value(unycast::options(&device, mode).collect::<Vec<_>>())
}

#[napi(js_name = "probeMedia")]
pub async fn probe_media(endpoint: Value) -> Result<()> {
    let endpoint = parse_endpoint(endpoint)?;
    blocking(move || unycast::probe_media(&endpoint).map_err(cast_error)).await
}

#[napi]
pub async fn play(
    endpoint: Value,
    url: String,
    mime_type: String,
    replace_running_app: Option<bool>,
    airplay_credentials: Option<String>,
) -> Result<NodeSession> {
    let endpoint = parse_endpoint(endpoint)?;
    let source = MediaSource::new(&url, &mime_type).map_err(cast_error)?;
    blocking(move || {
        let options = CastOptions {
            replace_running_app: replace_running_app.unwrap_or(false),
            airplay_credentials,
            ..CastOptions::default()
        };
        let session = unycast::play_with(&endpoint, &source, options).map_err(cast_error)?;
        Ok(NodeSession {
            endpoint_id: session.endpoint_id().to_owned(),
            protocol: to_value(session.protocol())?,
            session: Arc::new(Mutex::new(session)),
        })
    })
    .await
}

/// Ask an AirPlay receiver to show its pairing PIN on screen. Call `finish(pin)` on the
/// result with the code read on the TV.
#[napi(js_name = "airplayPairStart")]
pub async fn airplay_pair_start(endpoint: Value) -> Result<NodePinPairing> {
    let endpoint = parse_endpoint(endpoint)?;
    blocking(move || {
        let pairing = unycast::airplay_pair_start(&endpoint).map_err(cast_error)?;
        Ok(NodePinPairing {
            pairing: Arc::new(Mutex::new(Some(pairing))),
        })
    })
    .await
}

#[napi(js_name = "AirPlayPinPairing")]
pub struct NodePinPairing {
    pairing: Arc<Mutex<Option<unycast::AirPlayPinPairing>>>,
}

#[napi]
impl NodePinPairing {
    /// Complete the pairing. Returns credentials to store securely and pass to `play`/`mirror`.
    #[napi]
    pub async fn finish(&self, pin: String) -> Result<String> {
        let pairing = self.pairing.clone();
        blocking(move || {
            let pending = pairing
                .lock()
                .map_err(|_| error("Internal", "pairing lock"))?
                .take()
                .ok_or_else(|| error("InvalidSource", "pairing already finished"))?;
            Ok(pending.finish(&pin).map_err(cast_error)?.encode())
        })
        .await
    }
}

#[napi(js_name = "Session")]
pub struct NodeSession {
    endpoint_id: String,
    protocol: Value,
    session: Arc<Mutex<Session>>,
}

#[napi]
impl NodeSession {
    #[napi(getter, js_name = "endpointId")]
    pub fn endpoint_id(&self) -> String {
        self.endpoint_id.clone()
    }

    #[napi(getter)]
    pub fn protocol(&self) -> Value {
        self.protocol.clone()
    }

    #[napi]
    pub async fn status(&self) -> Result<Value> {
        let session = self.session.clone();
        blocking(move || {
            let session = session.lock().map_err(|_| worker_error())?;
            to_value(session.status().map_err(cast_error)?)
        })
        .await
    }

    #[napi]
    pub async fn stop(&self) -> Result<Value> {
        let session = self.session.clone();
        blocking(move || {
            let mut session = session.lock().map_err(|_| worker_error())?;
            to_value(session.stop().map_err(cast_error)?)
        })
        .await
    }
}

/// Live stream fed by the host with encoded H.264 access units and AAC ADTS frames.
#[napi(js_name = "Stream")]
pub struct NodeStream {
    stream: Arc<Stream>,
}

#[napi(js_name = "createStream")]
pub fn create_stream(segment_ms: u32, window: u32) -> Result<NodeStream> {
    let config = StreamConfig {
        segment_target: duration(segment_ms, 10_000)?,
        window: window as usize,
        start_behind: 3,
    };
    let stream = Stream::start(config).map_err(cast_error)?;
    Ok(NodeStream {
        stream: Arc::new(stream),
    })
}

/// A panic inside a synchronous napi call aborts the whole host process (Electron, Node). Turn it
/// into a JavaScript error instead: the stream may be unusable afterwards, but the app survives.
fn guard<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|panic| {
        let what = panic
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".into());
        Err(Error::from_reason(format!("[UnyCast:Internal] {what}")))
    })
}

#[napi]
impl NodeStream {
    /// One H.264 access unit (Annex B). Runs on the caller thread: it only copies into memory.
    #[napi(js_name = "pushVideo")]
    pub fn push_video(&self, data: Buffer, pts_us: f64, keyframe: bool) -> Result<()> {
        let pts = micros(pts_us)?;
        guard(|| {
            self.stream
                .push_video(&data, pts, keyframe)
                .map_err(cast_error)
        })
    }

    /// One or more AAC ADTS frames.
    #[napi(js_name = "pushAudio")]
    pub fn push_audio(&self, data: Buffer, pts_us: f64) -> Result<()> {
        let pts = micros(pts_us)?;
        guard(|| self.stream.push_audio(&data, pts).map_err(cast_error))
    }

    #[napi(js_name = "waitReady")]
    pub async fn wait_ready(&self, segments: u32, timeout_ms: u32) -> Result<()> {
        let stream = self.stream.clone();
        let timeout = duration(timeout_ms, 120_000)?;
        blocking(move || {
            stream
                .wait_ready(segments as usize, timeout)
                .map_err(cast_error)
        })
        .await
    }

    #[napi]
    pub fn stats(&self) -> Result<Value> {
        let stats = self.stream.stats();
        Ok(serde_json::json!({
            "videoFrames": stats.video_frames,
            "audioFrames": stats.audio_frames,
            "segments": stats.segments,
            "requests": stats.requests,
        }))
    }

    /// True once when a receiver needs a keyframe: make the encoder produce one now.
    #[napi(js_name = "takeKeyframeRequest")]
    pub fn take_keyframe_request(&self) -> bool {
        self.stream.take_keyframe_request()
    }

    /// Show the stream on the selected receiver (Google Cast, AirPlay).
    #[napi]
    pub async fn mirror(
        &self,
        endpoint: Value,
        replace_running_app: bool,
        transport: String,
        airplay_credentials: Option<String>,
        target_delay_ms: Option<u32>,
        airplay_password: Option<String>,
    ) -> Result<NodeSession> {
        let transport = match transport.as_str() {
            "auto" => unycast::Transport::Auto,
            "streaming" => unycast::Transport::Streaming,
            "hls" => unycast::Transport::Hls,
            _ => {
                return Err(error(
                    "UnsupportedMode",
                    "transport must be auto, streaming or hls",
                ));
            }
        };
        let endpoint = parse_endpoint(endpoint)?;
        let stream = self.stream.clone();
        blocking(move || {
            let options = CastOptions {
                replace_running_app,
                transport,
                airplay_credentials,
                airplay_password,
                target_delay_ms,
            };
            let session = unycast::mirror_with(&endpoint, &stream, options).map_err(cast_error)?;
            Ok(NodeSession {
                endpoint_id: session.endpoint_id().to_owned(),
                protocol: to_value(session.protocol())?,
                session: Arc::new(Mutex::new(session)),
            })
        })
        .await
    }

    #[napi]
    pub fn close(&self) {
        self.stream.close();
    }
}

fn micros(value: f64) -> Result<u64> {
    if (0.0..=9_007_199_254_740_991.0).contains(&value) && value.fract() == 0.0 {
        Ok(value as u64)
    } else {
        Err(error(
            "InvalidSource",
            "ptsUs must be a non-negative integer",
        ))
    }
}

#[napi]
pub fn watch(scan_timeout_ms: u32, interval_ms: u32) -> Result<NodeDiscoveryWatch> {
    let timeout = duration(scan_timeout_ms, 30_000)?;
    let interval = duration(interval_ms, 60_000)?;
    retain_current_module_for_unload_safety();
    let watch = unycast::watch(timeout, interval).map_err(cast_error)?;
    Ok(NodeDiscoveryWatch {
        watch: Arc::new(watch),
    })
}

#[napi(js_name = "DiscoveryWatch")]
pub struct NodeDiscoveryWatch {
    watch: Arc<DiscoveryWatch>,
}

#[napi]
impl NodeDiscoveryWatch {
    #[napi]
    pub async fn next(&self, timeout_ms: u32) -> Result<Value> {
        let timeout = duration(timeout_ms, 60_000)?;
        let watch = self.watch.clone();
        blocking(move || to_value(watch.next_timeout(timeout))).await
    }

    #[napi]
    pub async fn stop(&self) -> Result<()> {
        let watch = self.watch.clone();
        blocking(move || watch.stop().map_err(cast_error)).await
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    spawn_blocking(work).await.map_err(|_| worker_error())?
}

fn parse_endpoint(value: Value) -> Result<Endpoint> {
    serde_json::from_value(value)
        .map_err(|_| error("InvalidEndpoint", "Expected an endpoint from discovery"))
}

fn duration(ms: u32, max: u32) -> Result<Duration> {
    if (1..=max).contains(&ms) {
        Ok(Duration::from_millis(u64::from(ms)))
    } else {
        Err(error(
            "InvalidSource",
            "Timeout is outside the supported range",
        ))
    }
}

fn to_value(value: impl Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|_| worker_error())
}

fn cast_error(value: CastError) -> Error {
    error(&format!("{:?}", value.code), value.message)
}

fn error(code: &str, message: &str) -> Error {
    Error::from_reason(format!("[UnyCast:{code}] {message}"))
}

fn worker_error() -> Error {
    error(
        "Internal",
        "The UnyCast worker could not finish the operation",
    )
}
