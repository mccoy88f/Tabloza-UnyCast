use cast_core::{CastError, ErrorCode};
use std::ffi::OsStr;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const USAGE: &str = "Uso: unycast discover --json [--protocol google-cast|dlna|airplay|all]\n     unycast media probe ENDPOINT_ID --json\n     unycast media play ENDPOINT_ID URL_MEDIA --mime TIPO --duration SECONDI --json\n     unycast dlna probe URL --json\n     unycast dlna play URL_DESCRITTORE URL_MEDIA --duration SECONDI [--mime TIPO] --json\n     unycast stream ENDPOINT_ID|local FILE_H264 FILE_AAC --duration SECONDI [--replace] [--live FPS] [--segment-ms MS] [--behind N] [--transport auto|streaming|hls] [--delay-ms MS] --json\n     unycast cast-streaming ENDPOINT_ID FILE_H264 FILE_AAC --duration SECONDI [--replace] --json\n     unycast airplay pair ENDPOINT_ID --json   (chiede il PIN mostrato sulla TV)\n     unycast --help\n\nCredenziali AirPlay salvate: variabile d'ambiente UNYCAST_AIRPLAY_CREDENTIALS.\nPassword del ricevitore AirPlay: variabile d'ambiente UNYCAST_AIRPLAY_PASSWORD.";
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(4);

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [help] if help == "--help" || help == "-h" => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        [command, format] if command == "discover" && format == "--json" => {
            print_json(cast_discovery::discover_google_cast(DISCOVERY_TIMEOUT))
        }
        [command, format, option, protocol]
            if command == "discover" && format == "--json" && option == "--protocol" =>
        {
            match protocol.to_str() {
                Some("google-cast") => {
                    print_json(cast_discovery::discover_google_cast(DISCOVERY_TIMEOUT))
                }
                Some("dlna") => print_json(cast_discovery::discover_dlna(DISCOVERY_TIMEOUT)),
                Some("airplay" | "air-play") => {
                    print_json(cast_discovery::discover_airplay(DISCOVERY_TIMEOUT))
                }
                Some("all") => print_json(Ok(unycast::discover(DISCOVERY_TIMEOUT))),
                _ => usage_error(),
            }
        }
        [protocol, command, id, format]
            if protocol == "airplay" && command == "pair" && format == "--json" =>
        {
            match id.to_str() {
                Some(id) => print_json(airplay_pair(id)),
                None => usage_error(),
            }
        }
        [media, probe, id, format]
            if media == "media" && probe == "probe" && format == "--json" =>
        {
            match id.to_str() {
                Some(id) => print_json(find_endpoint(id).and_then(|endpoint| {
                    unycast::probe_media(&endpoint)?;
                    Ok(serde_json::json!({"reachable": true, "protocol": endpoint.protocol}))
                })),
                None => usage_error(),
            }
        }
        [
            media,
            play,
            id,
            url,
            mime_flag,
            mime,
            duration_flag,
            duration,
            format,
        ] if media == "media"
            && play == "play"
            && mime_flag == "--mime"
            && duration_flag == "--duration"
            && format == "--json" =>
        {
            match (
                id.to_str(),
                url.to_str(),
                mime.to_str(),
                parse_duration(duration),
            ) {
                (Some(id), Some(url), Some(mime), Some(duration)) => {
                    print_json(play_media(id, url, mime, duration))
                }
                _ => usage_error(),
            }
        }
        [protocol, command, url, format]
            if protocol == "dlna" && command == "probe" && format == "--json" =>
        {
            match url.to_str() {
                Some(url) => print_json(cast_dlna::probe(url)),
                None => usage_error(),
            }
        }
        [
            protocol,
            command,
            descriptor,
            media,
            option,
            duration,
            rest @ ..,
        ] if protocol == "dlna" && command == "play" && option == "--duration" => match rest {
            [format] if format == "--json" => run_play(descriptor, media, duration, None),
            [mime_option, mime, format] if mime_option == "--mime" && format == "--json" => {
                let Some(mime) = mime.to_str() else {
                    return usage_error();
                };
                run_play(descriptor, media, duration, Some(mime))
            }
            _ => usage_error(),
        },
        [command, id, h264, aac, duration_flag, duration, rest @ ..]
            if command == "cast-streaming" && duration_flag == "--duration" =>
        {
            let replace = match rest {
                [format] if format == "--json" => false,
                [flag, format] if flag == "--replace" && format == "--json" => true,
                _ => return usage_error(),
            };
            match (id.to_str(), parse_duration(duration)) {
                (Some(id), Some(duration)) => print_json(cast_streaming(
                    id,
                    h264.as_ref(),
                    aac.as_ref(),
                    duration,
                    replace,
                )),
                _ => usage_error(),
            }
        }
        [media, status, id, format]
            if media == "media" && status == "status" && format == "--json" =>
        {
            match id.to_str() {
                Some(id) => print_json(
                    find_endpoint(id).and_then(|endpoint| unycast::running_apps(&endpoint)),
                ),
                None => usage_error(),
            }
        }
        [command, id, h264, aac, duration_flag, duration, rest @ ..]
            if command == "stream" && duration_flag == "--duration" =>
        {
            // Optional flags in any order before --json: --replace, --live FPS.
            let Some((format, flags)) = rest.split_last() else {
                return usage_error();
            };
            if format != "--json" {
                return usage_error();
            }
            let (mut replace, mut live) = (false, None);
            let mut config = unycast::StreamConfig::default();
            let mut transport = unycast::Transport::Auto;
            let mut delay_ms = None;
            let mut flags = flags.iter();
            while let Some(flag) = flags.next() {
                if flag == "--replace" {
                    replace = true;
                } else if flag == "--live" {
                    match flags
                        .next()
                        .and_then(|f| f.to_str())
                        .and_then(|f| f.parse::<u64>().ok())
                    {
                        Some(fps) if (1..=60).contains(&fps) => live = Some(fps),
                        _ => return usage_error(),
                    }
                } else if flag == "--segment-ms" {
                    match flags
                        .next()
                        .and_then(|f| f.to_str())
                        .and_then(|f| f.parse::<u64>().ok())
                    {
                        Some(ms) => config.segment_target = Duration::from_millis(ms),
                        None => return usage_error(),
                    }
                } else if flag == "--delay-ms" {
                    match flags
                        .next()
                        .and_then(|f| f.to_str())
                        .and_then(|f| f.parse::<u32>().ok())
                    {
                        Some(ms) => delay_ms = Some(ms),
                        None => return usage_error(),
                    }
                } else if flag == "--transport" {
                    transport = match flags.next().and_then(|f| f.to_str()) {
                        Some("auto") => unycast::Transport::Auto,
                        Some("streaming") => unycast::Transport::Streaming,
                        Some("hls") => unycast::Transport::Hls,
                        _ => return usage_error(),
                    };
                } else if flag == "--behind" {
                    match flags
                        .next()
                        .and_then(|f| f.to_str())
                        .and_then(|f| f.parse::<u32>().ok())
                    {
                        Some(n) => config.start_behind = n,
                        None => return usage_error(),
                    }
                } else {
                    return usage_error();
                }
            }
            match (id.to_str(), parse_duration(duration)) {
                (Some(id), Some(duration)) => print_json(stream_files(
                    id,
                    h264.as_ref(),
                    aac.as_ref(),
                    RunOptions {
                        duration,
                        replace,
                        live,
                        config,
                        transport,
                        delay_ms,
                    },
                )),
                _ => usage_error(),
            }
        }
        _ => usage_error(),
    }
}

/// H.264 and AAC files sent with Cast Streaming (Chrome «Cast tab» protocol) in real time.
fn cast_streaming(
    id: &str,
    h264: &std::path::Path,
    aac: &std::path::Path,
    duration: Duration,
    replace: bool,
) -> Result<serde_json::Value, CastError> {
    use cast_google::streaming::{AudioOffer, Offer, VideoOffer};
    let read = |path: &std::path::Path| {
        std::fs::read(path).map_err(|_| CastError {
            code: ErrorCode::InvalidSource,
            message: "Impossibile leggere il file.",
        })
    };
    let video = read(h264)?;
    let audio = read(aac)?;
    let units: Vec<(Vec<u8>, bool)> = unycast::access_units(&video)
        .into_iter()
        .map(|u| (u.data.to_vec(), u.keyframe))
        .collect();
    if units.first().is_none_or(|(_, key)| !key) {
        return Err(CastError {
            code: ErrorCode::InvalidSource,
            message: "Il file H.264 deve iniziare con un keyframe (aud=1).",
        });
    }
    // ADTS frames as they are: the mirroring receiver accepts them (raw AAC stalled it).
    let frames: Vec<Vec<u8>> = unycast::adts_frames(&audio)
        .ok_or(CastError {
            code: ErrorCode::InvalidSource,
            message: "Il file audio deve essere AAC ADTS.",
        })?
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect();
    let endpoint = find_endpoint(id)?;
    let offer = Offer {
        video: Some(VideoOffer {
            codec: "h264",
            width: 1920,
            height: 1080,
            fps: 30,
            max_bitrate: 8_000_000,
        }),
        audio: Some(AudioOffer {
            codec: "aac",
            sample_rate: 48_000,
            channels: 2,
            bitrate: 128_000,
        }),
        target_delay_ms: 400,
    };
    let mut session = cast_google::streaming::start(endpoint.address, &offer, replace)?;
    eprintln!(
        "Cast Streaming avviato verso {} (video {}, audio {})",
        session.receiver(),
        session.has_video(),
        session.has_audio()
    );
    let signal = interrupt_signal()?;
    let (mut v, mut a) = (0u64, 0u64);
    let mut last_log = Instant::now();
    while session.elapsed() < duration && signal.try_recv().is_err() {
        let video_at = Duration::from_micros(v * 1_000_000 / STREAM_FPS);
        let audio_at = Duration::from_micros(a * 1024 * 1_000_000 / 48_000);
        let next = video_at.min(audio_at);
        if let Some(wait) = next.checked_sub(session.elapsed()) {
            std::thread::sleep(wait);
        }
        if video_at <= audio_at {
            let (data, key) = &units[(v as usize) % units.len()];
            session.send_video(data, video_at, *key)?;
            v += 1;
        } else {
            session.send_audio(&frames[(a as usize) % frames.len()], audio_at)?;
            a += 1;
        }
        if last_log.elapsed() >= Duration::from_secs(5) {
            eprintln!("{:?}", session.stats());
            last_log = Instant::now();
        }
    }
    let stats = session.stats();
    session.stop()?;
    Ok(serde_json::to_value(stats).unwrap_or_default())
}

/// Frames per second of the H.264 test file (one access unit per frame).
const STREAM_FPS: u64 = 30;

/// Push an H.264 Annex B file (with access unit delimiters) and an AAC ADTS file in real time,
/// looping both, and show the live stream on a receiver ("local" only serves it).
/// Options of the `stream` command.
#[derive(Clone, Copy)]
struct RunOptions {
    duration: Duration,
    replace: bool,
    live: Option<u64>,
    config: unycast::StreamConfig,
    transport: unycast::Transport,
    /// AirPlay 2 screen mirroring delay.
    delay_ms: Option<u32>,
}

fn stream_files(
    id: &str,
    h264: &std::path::Path,
    aac: &std::path::Path,
    run: RunOptions,
) -> Result<serde_json::Value, CastError> {
    let RunOptions {
        duration,
        replace,
        live,
        config,
        transport,
        delay_ms,
    } = run;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    if let Some(fps) = live {
        return stream_live(id, h264, aac, fps, run);
    }
    let read = |path: &std::path::Path| {
        std::fs::read(path).map_err(|_| CastError {
            code: ErrorCode::InvalidSource,
            message: "Impossibile leggere il file del flusso.",
        })
    };
    let video = read(h264)?;
    let audio = read(aac)?;
    let units: Vec<(Vec<u8>, bool)> = unycast::access_units(&video)
        .into_iter()
        .map(|u| (u.data.to_vec(), u.keyframe))
        .collect();
    if units.first().is_none_or(|(_, key)| !key) {
        return Err(CastError {
            code: ErrorCode::InvalidSource,
            message: "Il file H.264 deve iniziare con un keyframe e avere i delimitatori (aud=1).",
        });
    }
    let frames: Vec<Vec<u8>> = unycast::adts_frames(&audio)
        .ok_or(CastError {
            code: ErrorCode::InvalidSource,
            message: "Il file audio deve essere AAC ADTS.",
        })?
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect();
    let rate = frames
        .first()
        .and_then(|f| unycast::adts_sample_rate(f))
        .unwrap_or(48_000);

    let signal = interrupt_signal()?;
    let stream = Arc::new(unycast::Stream::start(config)?);
    let stop = Arc::new(AtomicBool::new(false));
    let feeder = {
        let (stream, stop) = (stream.clone(), stop.clone());
        std::thread::spawn(move || {
            let start = Instant::now();
            let (mut v, mut a) = (0u64, 0u64);
            while !stop.load(Ordering::Relaxed) {
                let video_pts = v * 1_000_000 / STREAM_FPS;
                let audio_pts = a * 1024 * 1_000_000 / u64::from(rate);
                let next = video_pts.min(audio_pts);
                let due = start + Duration::from_micros(next);
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
                if video_pts <= audio_pts {
                    let (data, key) = &units[(v as usize) % units.len()];
                    let _ = stream.push_video(data, video_pts, *key);
                    v += 1;
                } else {
                    let _ = stream.push_audio(&frames[(a as usize) % frames.len()], audio_pts);
                    a += 1;
                }
            }
        })
    };
    let result = (|| {
        stream.wait_ready(3, Duration::from_secs(20))?;
        let started = Instant::now();
        if id == "local" {
            let url = stream.url_for("127.0.0.1".parse().expect("loopback"))?;
            eprintln!("Flusso pronto: {url}");
            let _ = signal.recv_timeout(duration);
            return Ok(serde_json::json!({"url": url, "seconds": started.elapsed().as_secs()}));
        }
        let endpoint = find_endpoint(id)?;
        let options = unycast::CastOptions {
            replace_running_app: replace,
            transport,
            airplay_credentials: airplay_credentials(),
            airplay_password: airplay_password(),
            target_delay_ms: delay_ms,
        };
        let mut session = unycast::mirror_with(&endpoint, &stream, options)?;
        eprintln!("Trasmissione avviata su {}", endpoint.address);
        let deadline = Instant::now() + duration;
        let mut last = None;
        while Instant::now() < deadline {
            let status = match session.status() {
                Ok(status) => serde_json::to_value(status)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                Err(error) => error.to_string(),
            };
            if last.as_ref() != Some(&status) {
                eprintln!("Stato: {status}");
                last = Some(status);
            }
            if signal.recv_timeout(Duration::from_secs(2)).is_ok() {
                break;
            }
        }
        let outcome = session.stop()?;
        Ok(serde_json::json!({"outcome": outcome, "seconds": started.elapsed().as_secs()}))
    })();
    stop.store(true, Ordering::Relaxed);
    let _ = feeder.join();
    let stats = stream.stats();
    if result.is_err() {
        eprintln!(
            "Richieste ricevute dal server del flusso: {}",
            stats.requests
        );
    }
    stream.close();
    result.map(|mut value| {
        value["stats"] = serde_json::json!({"videoFrames": stats.video_frames, "audioFrames": stats.audio_frames, "segments": stats.segments, "requests": stats.requests});
        value
    })
}

/// Live input: H.264 Annex B (with delimiters) and AAC ADTS read as an encoder writes them,
/// e.g. two named pipes fed by ffmpeg. Video times come from the frame rate, audio from samples.
fn stream_live(
    id: &str,
    h264: &std::path::Path,
    aac: &std::path::Path,
    fps: u64,
    run: RunOptions,
) -> Result<serde_json::Value, CastError> {
    let RunOptions {
        duration,
        replace,
        config,
        transport,
        delay_ms,
        ..
    } = run;
    use std::io::Read;
    use std::sync::Arc;
    let signal = interrupt_signal()?;
    let stream = Arc::new(unycast::Stream::start(config)?);
    let video_reader = {
        let (stream, path) = (stream.clone(), h264.to_owned());
        std::thread::spawn(move || {
            let Ok(mut file) = std::fs::File::open(path) else {
                return;
            };
            let (mut buffer, mut chunk, mut frame) = (Vec::new(), vec![0u8; 256 * 1024], 0u64);
            loop {
                let Ok(read) = file.read(&mut chunk) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                // Emit every complete access unit (from one delimiter to the next).
                let units = unycast::access_units(&buffer);
                if units.len() < 2 {
                    continue;
                }
                let complete = units.len() - 1;
                let consumed = units[complete].data.as_ptr() as usize - buffer.as_ptr() as usize;
                let ready: Vec<(Vec<u8>, bool)> = units[..complete]
                    .iter()
                    .map(|u| (u.data.to_vec(), u.keyframe))
                    .collect();
                buffer.drain(..consumed);
                for (data, key) in ready {
                    let _ = stream.push_video(&data, frame * 1_000_000 / fps, key);
                    frame += 1;
                }
            }
        })
    };
    let audio_reader = {
        let (stream, path) = (stream.clone(), aac.to_owned());
        std::thread::spawn(move || {
            let Ok(mut file) = std::fs::File::open(path) else {
                return;
            };
            let (mut buffer, mut chunk, mut samples) = (Vec::new(), vec![0u8; 16 * 1024], 0u64);
            loop {
                let Ok(read) = file.read(&mut chunk) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                // Take whole ADTS frames from the front.
                let mut used = 0;
                while buffer.len() - used >= 7 {
                    let header = &buffer[used..];
                    let length = (usize::from(header[3] & 0x03) << 11)
                        | (usize::from(header[4]) << 3)
                        | usize::from(header[5] >> 5);
                    if length < 7 || buffer.len() - used < length {
                        break;
                    }
                    let frame = &buffer[used..used + length];
                    let rate = u64::from(unycast::adts_sample_rate(frame).unwrap_or(48_000));
                    let _ = stream.push_audio(frame, samples * 1_000_000 / rate + 1);
                    samples += 1024;
                    used += length;
                }
                buffer.drain(..used);
            }
        })
    };
    let result = (|| {
        stream.wait_ready(3, Duration::from_secs(30))?;
        let started = Instant::now();
        if id == "local" {
            // Serve only: print the URL for any receiver on the LAN (AirPlay tests, players).
            let host = std::env::var("UNYCAST_LAN_PEER")
                .ok()
                .and_then(|ip| ip.parse().ok())
                .unwrap_or_else(|| "127.0.0.1".parse().expect("loopback"));
            let url = stream.url_for(host)?;
            eprintln!("Flusso pronto: {url}");
            let _ = signal.recv_timeout(duration);
            return Ok(serde_json::json!({"url": url, "seconds": started.elapsed().as_secs()}));
        }
        let endpoint = find_endpoint(id)?;
        let options = unycast::CastOptions {
            replace_running_app: replace,
            transport,
            airplay_credentials: airplay_credentials(),
            airplay_password: airplay_password(),
            target_delay_ms: delay_ms,
        };
        let mut session = unycast::mirror_with(&endpoint, &stream, options)?;
        eprintln!("Trasmissione live avviata su {}", endpoint.address);
        let deadline = Instant::now() + duration;
        let mut last = None;
        while Instant::now() < deadline && signal.recv_timeout(Duration::from_secs(2)).is_err() {
            let status = session.status().map_err(|error| error.to_string());
            if last.as_ref() != Some(&status) {
                eprintln!("Stato: {status:?}");
                last = Some(status);
            }
        }
        let outcome = session.stop()?;
        Ok(serde_json::json!({"outcome": outcome, "seconds": started.elapsed().as_secs()}))
    })();
    let stats = stream.stats();
    stream.close();
    // Readers end when the encoder closes the pipes.
    drop(video_reader);
    drop(audio_reader);
    result.map(|mut value| {
        value["stats"] = serde_json::json!({"videoFrames": stats.video_frames, "audioFrames": stats.audio_frames, "segments": stats.segments, "requests": stats.requests});
        value
    })
}

fn run_play(descriptor: &OsStr, media: &OsStr, duration: &OsStr, mime: Option<&str>) -> ExitCode {
    match (
        descriptor.to_str(),
        media.to_str(),
        parse_duration(duration),
    ) {
        (Some(descriptor), Some(media), Some(duration)) => {
            print_json(play_for(descriptor, media, duration, mime))
        }
        _ => usage_error(),
    }
}

fn parse_duration(duration: &OsStr) -> Option<Duration> {
    duration
        .to_str()?
        .parse::<u64>()
        .ok()
        .filter(|seconds| (1..=3600).contains(seconds))
        .map(Duration::from_secs)
}

fn interrupt_signal() -> Result<mpsc::Receiver<()>, CastError> {
    let (interrupt, signal) = mpsc::sync_channel(1);
    ctrlc::set_handler(move || {
        let _ = interrupt.try_send(());
    })
    .map_err(|_| CastError {
        code: ErrorCode::Internal,
        message: "Impossibile registrare l’handler di Ctrl+C.",
    })?;
    Ok(signal)
}

fn find_endpoint(id: &str) -> Result<unycast::Endpoint, CastError> {
    let snapshot = unycast::discover(DISCOVERY_TIMEOUT);
    for failure in snapshot.errors {
        eprintln!("{:?}: {}", failure.protocol, failure.error);
    }
    snapshot
        .devices
        .into_iter()
        .flat_map(|device| device.endpoints)
        .find(|endpoint| endpoint.id == id)
        .ok_or(CastError {
            code: ErrorCode::InvalidEndpoint,
            message: "L’endpoint selezionato non è presente nella discovery corrente.",
        })
}

fn play_media(
    id: &str,
    url: &str,
    mime: &str,
    duration: Duration,
) -> Result<unycast::StopOutcome, CastError> {
    let media = unycast::MediaSource::new(url, mime)?;
    let signal = interrupt_signal()?;
    let endpoint = find_endpoint(id)?;
    if signal.try_recv().is_ok() {
        return Ok(unycast::StopOutcome::AlreadyIdle);
    }
    let options = unycast::CastOptions {
        airplay_credentials: airplay_credentials(),
        ..Default::default()
    };
    let mut session = unycast::play_with(&endpoint, &media, options)?;
    let deadline = Instant::now() + duration;
    let mut last_status = None;
    let mut last_error = None;
    loop {
        if signal.try_recv().is_ok() || Instant::now() >= deadline {
            break;
        }
        match session.status() {
            Ok(status) => {
                last_error = None;
                if last_status != Some(status) {
                    let state =
                        serde_json::to_value(status).expect("playback state is serializable");
                    eprintln!(
                        "Stato riproduzione: {}",
                        state.as_str().unwrap_or("unknown")
                    );
                    last_status = Some(status);
                }
            }
            Err(error) if last_error != Some(error.code) => {
                eprintln!("{:?}: {error}", error.code);
                last_error = Some(error.code);
            }
            Err(_) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if signal
            .recv_timeout(remaining.min(Duration::from_secs(1)))
            .is_ok()
        {
            break;
        }
    }
    session.stop()
}

fn play_for(
    descriptor: &str,
    media: &str,
    duration: Duration,
    mime: Option<&str>,
) -> Result<cast_dlna::StopOutcome, CastError> {
    let signal = interrupt_signal()?;
    let mut playback = match mime {
        Some(mime) => cast_dlna::play_with_mime(descriptor, media, mime)?,
        None => cast_dlna::play(descriptor, media)?,
    };
    eprintln!(
        "Comando Play accettato. Controllo stop tra {} secondi o con Ctrl+C.",
        duration.as_secs()
    );
    let _ = signal.recv_timeout(duration);
    playback.stop()
}

fn usage_error() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn print_json(result: Result<impl serde::Serialize, CastError>) -> ExitCode {
    match result {
        Ok(devices) => match serde_json::to_string_pretty(&devices) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(_) => {
                eprintln!("Impossibile serializzare i risultati.");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("{:?}: {error}", error.code);
            ExitCode::FAILURE
        }
    }
}

/// Saved AirPlay credentials, from the environment so they stay out of the command line.
fn airplay_credentials() -> Option<String> {
    std::env::var("UNYCAST_AIRPLAY_CREDENTIALS")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Password of the AirPlay receiver, from the environment for the same reason.
fn airplay_password() -> Option<String> {
    std::env::var("UNYCAST_AIRPLAY_PASSWORD")
        .ok()
        .filter(|value| !value.is_empty())
}

/// PIN pairing: the TV shows a code, the user types it here, the credentials are printed.
fn airplay_pair(id: &str) -> Result<serde_json::Value, unycast::CastError> {
    let endpoint = find_endpoint(id)?;
    let pairing = unycast::airplay_pair_start(&endpoint)?;
    eprint!("PIN mostrato sulla TV: ");
    let mut pin = String::new();
    std::io::stdin()
        .read_line(&mut pin)
        .map_err(|_| unycast::CastError {
            code: unycast::ErrorCode::InvalidSource,
            message: "PIN non letto.",
        })?;
    let credentials = pairing.finish(&pin)?.encode();
    eprintln!("Abbinamento riuscito. Salva le credenziali in UNYCAST_AIRPLAY_CREDENTIALS.");
    Ok(serde_json::json!({ "credentials": credentials }))
}
