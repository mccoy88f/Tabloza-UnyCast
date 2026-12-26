//! JNI side of the AirPlay test app. Every call blocks and returns JSON: `{"ok": …}` or
//! `{"code": …, "message": …}`.

use jni::JNIEnv;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::jstring;
use serde_json::{Value, json};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unycast::{
    AirPlayPinPairing, CastError, CastOptions, Endpoint, Mode, Protocol, Session, Stream,
    StreamConfig, Support, Transport,
};

const FPS: u64 = 30;

struct Running {
    session: Option<Session>,
    stream: Arc<Stream>,
    feeding: Arc<AtomicBool>,
}

impl Running {
    fn stop(mut self) -> Result<Value, Value> {
        let outcome = self.session.take().map(|mut session| session.stop());
        match outcome {
            Some(Ok(outcome)) => Ok(json!(outcome)),
            Some(Err(error)) => Err(failed(error)),
            None => Ok(Value::Null),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.feeding.store(false, Ordering::Relaxed);
        self.stream.close();
    }
}

static PAIRING: Mutex<Option<AirPlayPinPairing>> = Mutex::new(None);
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

fn failed(error: CastError) -> Value {
    json!({"code": format!("{:?}", error.code), "message": error.message})
}

fn problem(message: &str) -> Value {
    json!({"code": "App", "message": message})
}

fn answer(env: &JNIEnv, work: impl FnOnce() -> Result<Value, Value>) -> jstring {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(problem("Errore interno della libreria.")));
    let json = match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => error,
    };
    env.new_string(json.to_string())
        .map(|text| text.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn text(env: &mut JNIEnv, value: &JString) -> String {
    env.get_string(value).map(Into::into).unwrap_or_default()
}

fn endpoint(json: &str) -> Result<Endpoint, Value> {
    serde_json::from_str(json).map_err(|_| problem("Ricevitore non valido."))
}

/// Send the library's trace (stderr) to a file the app shows in its report.
#[unsafe(no_mangle)]
pub extern "system" fn Java_live_tabloza_unycast_airplaytest_Native_init(
    mut env: JNIEnv,
    _: JClass,
    log: JString,
) -> jstring {
    let path = text(&mut env, &log);
    answer(&env, || {
        let file = std::fs::File::create(path).map_err(|_| problem("Registro non creato."))?;
        // SAFETY: called once at start-up, before any other thread of this library exists.
        unsafe {
            std::env::set_var("UNYCAST_DEBUG", "1");
            libc::dup2(file.as_raw_fd(), 2);
        }
        Ok(Value::Null)
    })
}

/// AirPlay receivers, each with the way it can be tried: `mirror` or `url`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_live_tabloza_unycast_airplaytest_Native_discover(
    env: JNIEnv,
    _: JClass,
) -> jstring {
    answer(&env, || {
        let snapshot = unycast::discover(Duration::from_secs(5));
        let mut found = Vec::new();
        for device in snapshot.devices {
            for endpoint in &device.endpoints {
                if endpoint.protocol != Protocol::AirPlay {
                    continue;
                }
                let refused = |mode| {
                    endpoint
                        .capabilities
                        .iter()
                        .any(|c| c.mode == mode && c.support == Support::Unsupported)
                };
                let kind = match (refused(Mode::Media), refused(Mode::Mirror)) {
                    (true, false) => "mirror",
                    (false, _) => "url",
                    // Older Apple TVs: offered only to check whether video from a URL starts.
                    (true, true) => "excluded",
                };
                found.push(json!({"name": device.name, "kind": kind, "endpoint": endpoint}));
            }
        }
        let error = snapshot
            .errors
            .into_iter()
            .find(|failure| failure.protocol == Protocol::AirPlay);
        match error {
            Some(failure) if found.is_empty() => Err(failed(failure.error)),
            _ => Ok(json!(found)),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_live_tabloza_unycast_airplaytest_Native_pairStart(
    mut env: JNIEnv,
    _: JClass,
    target: JString,
) -> jstring {
    let target = text(&mut env, &target);
    answer(&env, || {
        let pairing = unycast::airplay_pair_start(&endpoint(&target)?).map_err(failed)?;
        *PAIRING.lock().unwrap_or_else(|e| e.into_inner()) = Some(pairing);
        Ok(Value::Null)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_live_tabloza_unycast_airplaytest_Native_pairFinish(
    mut env: JNIEnv,
    _: JClass,
    code: JString,
) -> jstring {
    let code = text(&mut env, &code);
    answer(&env, || {
        let pairing = PAIRING.lock().unwrap_or_else(|e| e.into_inner()).take();
        let pairing = pairing.ok_or_else(|| problem("Abbinamento non iniziato."))?;
        Ok(json!(pairing.finish(&code).map_err(failed)?.encode()))
    })
}

/// Loop the bundled clip to the receiver, by mirroring or as HLS fetched by the receiver.
#[unsafe(no_mangle)]
pub extern "system" fn Java_live_tabloza_unycast_airplaytest_Native_start(
    mut env: JNIEnv,
    _: JClass,
    target: JString,
    credentials: JString,
    mirror: jni::sys::jboolean,
    delay_ms: jni::sys::jint,
    video: JByteArray,
    audio: JByteArray,
) -> jstring {
    let target = text(&mut env, &target);
    let credentials = text(&mut env, &credentials);
    let video = env.convert_byte_array(&video).unwrap_or_default();
    let audio = env.convert_byte_array(&audio).unwrap_or_default();
    answer(&env, || {
        let endpoint = endpoint(&target)?;
        let mut current = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(running) = current.take() {
            let _ = running.stop();
        }
        let config = StreamConfig {
            segment_target: Duration::from_secs(1),
            ..StreamConfig::default()
        };
        let stream = Arc::new(Stream::start(config).map_err(failed)?);
        let feeding = Arc::new(AtomicBool::new(true));
        let mut running = Running {
            session: None,
            stream: stream.clone(),
            feeding: feeding.clone(),
        };
        feed(stream.clone(), feeding, video, audio)?;
        if mirror == 0 {
            stream
                .wait_ready(3, Duration::from_secs(20))
                .map_err(failed)?;
        }
        let options = CastOptions {
            transport: if mirror == 0 {
                Transport::Hls
            } else {
                Transport::Streaming
            },
            airplay_credentials: Some(credentials),
            target_delay_ms: Some(delay_ms.max(0) as u32),
            ..CastOptions::default()
        };
        running.session = Some(unycast::mirror_with(&endpoint, &stream, options).map_err(failed)?);
        *current = Some(running);
        Ok(Value::Null)
    })
}

fn feed(
    stream: Arc<Stream>,
    feeding: Arc<AtomicBool>,
    video: Vec<u8>,
    audio: Vec<u8>,
) -> Result<(), Value> {
    let units: Vec<(Vec<u8>, bool)> = unycast::access_units(&video)
        .into_iter()
        .map(|unit| (unit.data.to_vec(), unit.keyframe))
        .collect();
    let frames: Vec<Vec<u8>> = unycast::adts_frames(&audio)
        .unwrap_or_default()
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect();
    if units.is_empty() || frames.is_empty() {
        return Err(problem("Filmato di prova non valido."));
    }
    std::thread::spawn(move || {
        let start = Instant::now();
        let (mut v, mut a) = (0u64, 0u64);
        while feeding.load(Ordering::Relaxed) {
            let video_pts = v * 1_000_000 / FPS;
            let audio_pts = a * 1024 * 1_000_000 / 48_000;
            let due = start + Duration::from_micros(video_pts.min(audio_pts));
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            if video_pts <= audio_pts {
                let (data, keyframe) = &units[v as usize % units.len()];
                let _ = stream.push_video(data, video_pts, *keyframe);
                v += 1;
            } else {
                let _ = stream.push_audio(&frames[a as usize % frames.len()], audio_pts);
                a += 1;
            }
        }
    });
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_live_tabloza_unycast_airplaytest_Native_status(
    env: JNIEnv,
    _: JClass,
) -> jstring {
    answer(&env, || {
        let current = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        let Some(running) = current.as_ref() else {
            return Ok(json!({"state": "idle"}));
        };
        let session = running.session.as_ref().ok_or_else(|| problem("—"))?;
        let state = session.status().map_err(failed)?;
        let stats = running.stream.stats();
        Ok(json!({
            "state": state,
            "video": stats.video_frames,
            "audio": stats.audio_frames,
            "requests": stats.requests,
        }))
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_live_tabloza_unycast_airplaytest_Native_stop(
    env: JNIEnv,
    _: JClass,
) -> jstring {
    answer(&env, || {
        let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).take();
        running.map_or(Ok(Value::Null), Running::stop)
    })
}
