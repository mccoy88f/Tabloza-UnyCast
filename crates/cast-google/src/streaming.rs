//! Cast Streaming (the protocol behind Chrome «Cast tab»): the built-in mirroring receiver,
//! an OFFER/ANSWER on the webrtc namespace, then encrypted RTP over UDP with RTCP. Each stream
//! (video, audio) has its own SSRC, AES key, frame ids and acknowledgements. Packets the receiver
//! reports missing are sent again from a short history; a picture-loss report asks the host for
//! a keyframe.

use super::channel::{APP_TIMEOUT, Channel, PLATFORM, RECEIVER, rejected};
use cast_core::{CastError, ErrorCode};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Google's built-in audio/video mirroring receiver.
pub const MIRRORING_APP: &str = "0F5096E8";
const WEBRTC: &str = "urn:x-cast:com.google.cast.webrtc";
const MAX_PAYLOAD: usize = 1200;
/// Frames kept for retransmission (about four seconds of video at 30 fps).
const HISTORY: usize = 128;
/// Frames sent and not yet acknowledged. Receivers ignore frames more than 120 past the last one
/// they played: going further (a few seconds of blocked Wi-Fi) they would never lock on again.
const MAX_IN_FLIGHT: u32 = 90;
/// After a stall new frames start again when the receiver has caught up to here.
const RESUME_IN_FLIGHT: u32 = 45;
/// During a stall, how often to send again what the receiver needs to notice the gap.
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
/// Receivers repeat a loss report every 30 ms: the same packet is not sent again sooner than this.
const RESEND_INTERVAL: Duration = Duration::from_millis(60);
/// How often to send our PING on the control channel.
const PING_INTERVAL: Duration = Duration::from_secs(5);

/// Video stream proposed to the receiver.
#[derive(Clone, Debug)]
pub struct VideoOffer {
    /// "h264" or "vp8".
    pub codec: &'static str,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub max_bitrate: u32,
}

/// Audio stream proposed to the receiver.
#[derive(Clone, Debug)]
pub struct AudioOffer {
    /// "aac" or "opus".
    pub codec: &'static str,
    pub sample_rate: u32,
    pub channels: u32,
    pub bitrate: u32,
}

/// What to propose; `target_delay_ms` is the playout delay the receiver should keep.
#[derive(Clone, Debug)]
pub struct Offer {
    pub video: Option<VideoOffer>,
    pub audio: Option<AudioOffer>,
    pub target_delay_ms: u32,
}

/// Stream statistics for diagnostics.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct MirrorStats {
    pub video_frames: u64,
    pub audio_frames: u64,
    pub rtcp_packets: u64,
    pub retransmitted_packets: u64,
    pub keyframe_requests: u64,
    /// Frames not sent because the receiver had stopped acknowledging.
    pub dropped_frames: u64,
    pub last_video_ack: Option<u8>,
    pub last_audio_ack: Option<u8>,
}

/// A sent frame kept for retransmission.
struct Sent {
    frame_id: u32,
    keyframe: bool,
    packets: Vec<Vec<u8>>,
    resent: Vec<Option<Instant>>,
}

struct Output {
    ssrc: u32,
    payload_type: u8,
    clock: u64,
    key: [u8; 16],
    iv_mask: [u8; 16],
    frame_id: u32,
    sequence: u16,
    packets: u32,
    octets: u32,
    history: VecDeque<Sent>,
    last_ack: Option<u8>,
    frames: u64,
    /// First frame id the receiver has not acknowledged yet.
    unacked: u32,
    /// Too many frames without acknowledgement: nothing new is sent until the receiver catches up.
    stalled: bool,
    /// Frames were skipped: the next one must not depend on them.
    needs_keyframe: bool,
    last_probe: Option<Instant>,
    dropped: u64,
}

impl Output {
    fn new(payload_type: u8, clock: u64) -> Result<Self, CastError> {
        let mut secret = [0u8; 36];
        Channel::random(&mut secret)?;
        Ok(Self {
            ssrc: (u32::from_be_bytes(secret[32..36].try_into().expect("4 bytes")) & 0x7FFF_FFFF)
                | 1,
            payload_type,
            clock,
            key: secret[..16].try_into().expect("16 bytes"),
            iv_mask: secret[16..32].try_into().expect("16 bytes"),
            frame_id: 0,
            sequence: 0,
            packets: 0,
            octets: 0,
            history: VecDeque::with_capacity(HISTORY),
            last_ack: None,
            frames: 0,
            unacked: 0,
            stalled: false,
            needs_keyframe: false,
            last_probe: None,
            dropped: 0,
        })
    }

    fn in_flight(&self) -> u32 {
        self.frame_id.wrapping_sub(self.unacked)
    }

    /// Whether the next frame may be sent. Skipped frames do not use a frame id.
    fn admit(&mut self, keyframe: bool) -> bool {
        if self.in_flight() >= MAX_IN_FLIGHT {
            self.stalled = true;
            self.needs_keyframe = true;
        }
        if self.stalled || (self.needs_keyframe && !keyframe) {
            self.dropped += 1;
            return false;
        }
        self.needs_keyframe = false;
        true
    }

    /// Acknowledgement of every frame up to the one with this 8-bit id. True when it ends a stall.
    fn acknowledge(&mut self, ack: u8) -> bool {
        self.last_ack = Some(ack);
        let newest = self.frame_id.wrapping_sub(1);
        let behind = u32::from((newest as u8).wrapping_sub(ack));
        // Otherwise an old report, or "nothing received yet".
        if behind < self.in_flight() {
            self.unacked = newest.wrapping_sub(behind).wrapping_add(1);
        }
        if self.stalled && self.in_flight() <= RESUME_IN_FLIGHT {
            self.stalled = false;
            self.last_probe = None;
            return true;
        }
        false
    }

    /// During a stall the receiver may not know that frames are missing, so it does not ask for
    /// them: send again the last unacknowledged keyframe (it can restart from there) and the
    /// newest frame (it then reports everything in between).
    fn probe(&mut self, now: Instant) -> Vec<Vec<u8>> {
        if !self.stalled
            || self
                .last_probe
                .is_some_and(|at| now.duration_since(at) < PROBE_INTERVAL)
        {
            return Vec::new();
        }
        self.last_probe = Some(now);
        let in_flight = self.in_flight();
        let newest = self.frame_id.wrapping_sub(1);
        let keyframe = self
            .history
            .iter()
            .rev()
            .take(in_flight as usize)
            .find(|sent| sent.keyframe)
            .map(|sent| sent.frame_id);
        let mut packets = Vec::new();
        for sent in &mut self.history {
            if Some(sent.frame_id) == keyframe || sent.frame_id == newest {
                sent.resent.fill(Some(now));
                packets.extend(sent.packets.iter().cloned());
            }
        }
        packets
    }

    fn rtp_time(&self, at: Duration) -> u32 {
        (at.as_micros() as u64 * self.clock / 1_000_000) as u32
    }

    /// Encrypt and packetise one frame; returns the packets to send.
    fn packetise(&mut self, frame: &[u8], at: Duration, keyframe: bool) -> Vec<Vec<u8>> {
        let rtp_ts = self.rtp_time(at);
        let mut data = frame.to_vec();
        encrypt(&self.key, &self.iv_mask, self.frame_id, &mut data);
        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![&data[..]]
        } else {
            data.chunks(MAX_PAYLOAD).collect()
        };
        let max_packet_id = (chunks.len() - 1) as u16;
        let reference = if keyframe {
            self.frame_id
        } else {
            self.frame_id.wrapping_sub(1)
        };
        let mut packets = Vec::with_capacity(chunks.len());
        for (packet_id, chunk) in chunks.iter().enumerate() {
            let mut packet = Vec::with_capacity(chunk.len() + 20);
            let marker = if packet_id as u16 == max_packet_id {
                0x80
            } else {
                0x00
            };
            packet.extend_from_slice(&[0x80, marker | self.payload_type]);
            packet.extend_from_slice(&self.sequence.to_be_bytes());
            packet.extend_from_slice(&rtp_ts.to_be_bytes());
            packet.extend_from_slice(&self.ssrc.to_be_bytes());
            // Cast header: key frame bit, reference frame id present, no extensions.
            packet.push(if keyframe { 0x80 } else { 0x00 } | 0x40);
            packet.push(self.frame_id as u8);
            packet.extend_from_slice(&(packet_id as u16).to_be_bytes());
            packet.extend_from_slice(&max_packet_id.to_be_bytes());
            packet.push(reference as u8);
            packet.extend_from_slice(chunk);
            self.sequence = self.sequence.wrapping_add(1);
            self.packets = self.packets.wrapping_add(1);
            self.octets = self.octets.wrapping_add(chunk.len() as u32);
            packets.push(packet);
        }
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(Sent {
            frame_id: self.frame_id,
            keyframe,
            resent: vec![None; packets.len()],
            packets: packets.clone(),
        });
        self.frame_id = self.frame_id.wrapping_add(1);
        self.frames += 1;
        packets
    }

    /// Sender report mapping this stream's clock to wall-clock time.
    fn sender_report(&self, at: Duration) -> Vec<u8> {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let ntp_seconds = (since_epoch.as_secs() + 2_208_988_800) as u32;
        let ntp_fraction = ((u64::from(since_epoch.subsec_nanos()) << 32) / 1_000_000_000) as u32;
        let mut report = vec![0x80, 200, 0x00, 0x06];
        report.extend_from_slice(&self.ssrc.to_be_bytes());
        report.extend_from_slice(&ntp_seconds.to_be_bytes());
        report.extend_from_slice(&ntp_fraction.to_be_bytes());
        report.extend_from_slice(&self.rtp_time(at).to_be_bytes());
        report.extend_from_slice(&self.packets.to_be_bytes());
        report.extend_from_slice(&self.octets.to_be_bytes());
        report
    }

    /// Packets of `frame` to resend: one packet id, or all of them for 0xFFFF, except those
    /// already sent again a moment ago.
    fn lost(&mut self, frame: u8, packet: u16, bitmask: u8, now: Instant) -> Vec<Vec<u8>> {
        let Some(sent) = self
            .history
            .iter_mut()
            .rev()
            .find(|sent| sent.frame_id as u8 == frame)
        else {
            return Vec::new();
        };
        let wanted: Vec<usize> = if packet == 0xFFFF {
            (0..sent.packets.len()).collect()
        } else {
            std::iter::once(packet)
                .chain(
                    (0..8u16)
                        .filter(|bit| bitmask & (1 << bit) != 0)
                        .map(|bit| packet.wrapping_add(bit + 1)),
                )
                .map(usize::from)
                .collect()
        };
        let mut packets = Vec::new();
        for id in wanted {
            let Some(data) = sent.packets.get(id) else {
                continue;
            };
            if sent.resent[id].is_some_and(|at| now.duration_since(at) < RESEND_INTERVAL) {
                continue;
            }
            sent.resent[id] = Some(now);
            packets.push(data.clone());
        }
        packets
    }
}

pub struct Mirroring {
    receiver: SocketAddr,
    udp: UdpSocket,
    video: Option<Output>,
    audio: Option<Output>,
    started: Instant,
    app_session_id: String,
    control: SocketAddr,
    stop: Arc<AtomicBool>,
    /// The receiver closed the mirroring app.
    ended: Arc<AtomicBool>,
    keepalive: Option<JoinHandle<()>>,
    last_report: Option<Instant>,
    stats: MirrorStats,
    keyframe_wanted: bool,
    last_feedback: Option<Instant>,
}

/// Launch the mirroring receiver and negotiate the offered streams. Another running app is
/// a `SessionConflict` unless `replace_running_app` is set (only after the user agreed).
pub fn start(
    address: SocketAddr,
    offer: &Offer,
    replace_running_app: bool,
) -> Result<Mirroring, CastError> {
    if offer.video.is_none() && offer.audio.is_none() {
        return Err(CastError {
            code: ErrorCode::InvalidSource,
            message: "Proporre almeno un flusso audio o video.",
        });
    }
    let mut channel = Channel::open(address)?;
    let status: Value = channel.request(
        RECEIVER,
        PLATFORM,
        json!({"type": "GET_STATUS"}),
        "RECEIVER_STATUS",
    )?;
    let busy = status["status"]["applications"]
        .as_array()
        .is_some_and(|apps| {
            apps.iter().any(|app| {
                app["isIdleScreen"] != true
                    && app["appId"] != "E8C28D3C"
                    && app["appId"] != MIRRORING_APP
            })
        });
    if busy && !replace_running_app {
        return Err(CastError {
            code: ErrorCode::SessionConflict,
            message: "Il ricevitore Google Cast è già occupato.",
        });
    }
    let launched: Value = channel.request_within(
        RECEIVER,
        PLATFORM,
        json!({"type": "LAUNCH", "appId": MIRRORING_APP}),
        "RECEIVER_STATUS",
        APP_TIMEOUT,
    )?;
    let app = launched["status"]["applications"]
        .as_array()
        .and_then(|apps| apps.iter().find(|app| app["appId"] == MIRRORING_APP))
        .cloned()
        .ok_or_else(rejected)?;
    let transport = app["transportId"].as_str().ok_or_else(rejected)?.to_owned();
    let app_session_id = app["sessionId"].as_str().ok_or_else(rejected)?.to_owned();
    channel.connect(&transport)?;

    let mut video = offer
        .video
        .as_ref()
        .map(|_| Output::new(96, 90_000))
        .transpose()?;
    let mut audio = offer
        .audio
        .as_ref()
        .map(|a| Output::new(127, u64::from(a.sample_rate)))
        .transpose()?;
    let mut streams = Vec::new();
    if let (Some(v), Some(out)) = (&offer.video, &video) {
        streams.push(json!({
            "index": 0, "type": "video_source", "codecName": v.codec, "rtpProfile": "cast",
            "rtpPayloadType": out.payload_type, "ssrc": out.ssrc, "targetDelay": offer.target_delay_ms,
            "aesKey": hex(&out.key), "aesIvMask": hex(&out.iv_mask), "timeBase": "1/90000",
            "receiverRtcpEventLog": false, "maxFrameRate": format!("{}/1", v.fps), "maxBitRate": v.max_bitrate,
            "resolutions": [{"width": v.width, "height": v.height}],
        }));
    }
    if let (Some(a), Some(out)) = (&offer.audio, &audio) {
        streams.push(json!({
            "index": 1, "type": "audio_source", "codecName": a.codec, "rtpProfile": "cast",
            "rtpPayloadType": out.payload_type, "ssrc": out.ssrc, "targetDelay": offer.target_delay_ms,
            "aesKey": hex(&out.key), "aesIvMask": hex(&out.iv_mask), "timeBase": format!("1/{}", a.sample_rate),
            "receiverRtcpEventLog": false, "bitRate": a.bitrate, "sampleRate": a.sample_rate, "channels": a.channels,
        }));
    }
    let request = json!({"type": "OFFER", "offer": {"castMode": "mirroring", "receiverGetStatus": true, "supportedStreams": streams}});
    let answer: Value =
        channel.request_keyed(WEBRTC, &transport, request, "ANSWER", APP_TIMEOUT, "seqNum")?;
    if answer["result"] != "ok" {
        return Err(CastError {
            code: ErrorCode::ReceiverRejected,
            message: "Il ricevitore ha rifiutato i formati proposti.",
        });
    }
    let accepted: Vec<u64> = answer["answer"]["sendIndexes"]
        .as_array()
        .map(|i| i.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    if !accepted.contains(&0) {
        video = None;
    }
    if !accepted.contains(&1) {
        audio = None;
    }
    if video.is_none() && audio.is_none() {
        return Err(CastError {
            code: ErrorCode::ReceiverRejected,
            message: "Il ricevitore non accetta nessuno dei flussi proposti.",
        });
    }
    let port = answer["answer"]["udpPort"]
        .as_u64()
        .filter(|p| (1..=65535).contains(p))
        .ok_or_else(rejected)? as u16;

    let receiver = SocketAddr::new(address.ip(), port);
    let bind: SocketAddr = match address.ip() {
        IpAddr::V4(_) => "0.0.0.0:0".parse().expect("addr"),
        IpAddr::V6(_) => "[::]:0".parse().expect("addr"),
    };
    let udp = UdpSocket::bind(bind).map_err(|_| unreachable())?;
    udp.connect(receiver).map_err(|_| unreachable())?;
    udp.set_nonblocking(true).map_err(|_| unreachable())?;

    let stop = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(AtomicBool::new(false));
    let keepalive = {
        let stop = stop.clone();
        let ended = ended.clone();
        thread::Builder::new()
            .name("unycast-cast-keepalive".into())
            .spawn(move || {
                if channel.serve_heartbeats(&stop, &transport, PING_INTERVAL) {
                    ended.store(true, Ordering::Relaxed);
                }
            })
            .map_err(|_| unreachable())?
    };
    Ok(Mirroring {
        receiver,
        udp,
        video,
        audio,
        started: Instant::now(),
        app_session_id,
        control: address,
        stop,
        ended,
        keepalive: Some(keepalive),
        last_report: None,
        stats: MirrorStats::default(),
        keyframe_wanted: false,
        last_feedback: None,
    })
}

impl Mirroring {
    pub fn receiver(&self) -> SocketAddr {
        self.receiver
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// When the receiver last acknowledged frames (None before the first acknowledgement).
    pub fn last_feedback(&self) -> Option<Instant> {
        self.last_feedback
    }

    /// The receiver closed the app (remote control, another app): the session is over.
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> MirrorStats {
        let mut stats = self.stats;
        stats.dropped_frames = [&self.video, &self.audio]
            .into_iter()
            .flatten()
            .map(|o| o.dropped)
            .sum();
        stats.video_frames = self.video.as_ref().map_or(0, |o| o.frames);
        stats.audio_frames = self.audio.as_ref().map_or(0, |o| o.frames);
        stats.last_video_ack = self.video.as_ref().and_then(|o| o.last_ack);
        stats.last_audio_ack = self.audio.as_ref().and_then(|o| o.last_ack);
        stats
    }

    /// True once after the receiver lost a picture: the host should send a keyframe next.
    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_wanted)
    }

    /// Send one encoded video frame; `at` is its capture time on the session clock.
    pub fn send_video(
        &mut self,
        frame: &[u8],
        at: Duration,
        keyframe: bool,
    ) -> Result<(), CastError> {
        let Some(out) = self.video.as_mut() else {
            return Ok(());
        };
        if out.admit(keyframe) {
            for packet in out.packetise(frame, at, keyframe) {
                self.send_udp(&packet);
            }
        }
        self.after_send(at);
        Ok(())
    }

    /// Send one encoded audio frame (AAC raw access unit or Opus packet).
    pub fn send_audio(&mut self, frame: &[u8], at: Duration) -> Result<(), CastError> {
        let Some(out) = self.audio.as_mut() else {
            return Ok(());
        };
        // Audio frames decode independently: every one is a key frame.
        if out.admit(true) {
            for packet in out.packetise(frame, at, true) {
                self.send_udp(&packet);
            }
        }
        self.after_send(at);
        Ok(())
    }

    fn after_send(&mut self, at: Duration) {
        if self
            .last_report
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            for out in [&self.video, &self.audio].into_iter().flatten() {
                let report = out.sender_report(at);
                self.send_udp(&report);
            }
            self.last_report = Some(Instant::now());
        }
        self.drain_rtcp();
        let now = Instant::now();
        let probes: Vec<Vec<u8>> = [self.video.as_mut(), self.audio.as_mut()]
            .into_iter()
            .flatten()
            .flat_map(|out| out.probe(now))
            .collect();
        self.stats.retransmitted_packets += probes.len() as u64;
        for packet in probes {
            self.send_udp(&packet);
        }
    }

    fn drain_rtcp(&mut self) {
        let mut buffer = [0u8; 2048];
        while let Ok(size) = self.udp.recv(&mut buffer) {
            self.stats.rtcp_packets += 1;
            for (kind, fmt, media_ssrc, packet) in rtcp_packets(&buffer[..size]) {
                if kind == 206 && fmt == 15 && packet.len() >= 20 && &packet[12..16] == b"CAST" {
                    self.on_cast_feedback(media_ssrc, &packet[16..]);
                } else if kind == 206
                    && fmt == 1
                    && self.video.as_ref().is_some_and(|o| o.ssrc == media_ssrc)
                {
                    // Picture loss indication.
                    self.keyframe_wanted = true;
                    self.stats.keyframe_requests += 1;
                }
            }
        }
    }

    /// Cast feedback: [ack frame id][loss field count][target delay 16][loss fields: frame 8, packet 16, bitmask 8].
    fn on_cast_feedback(&mut self, media_ssrc: u32, body: &[u8]) {
        let now = Instant::now();
        let video = self.video.as_ref().map(|o| o.ssrc);
        let resend = {
            let Some(out) = [self.video.as_mut(), self.audio.as_mut()]
                .into_iter()
                .flatten()
                .find(|o| o.ssrc == media_ssrc)
            else {
                return;
            };
            if out.acknowledge(body[0]) && video == Some(media_ssrc) {
                // The receiver is back: do not wait for the next periodic keyframe.
                self.keyframe_wanted = true;
            }
            self.last_feedback = Some(now);
            let count = usize::from(body[1]);
            let mut resend = Vec::new();
            for field in body[4..].chunks_exact(4).take(count) {
                resend.extend(out.lost(
                    field[0],
                    u16::from_be_bytes([field[1], field[2]]),
                    field[3],
                    now,
                ));
            }
            resend
        };
        self.stats.retransmitted_packets += resend.len() as u64;
        for packet in resend {
            self.send_udp(&packet);
        }
    }

    fn send_udp(&self, packet: &[u8]) {
        for _ in 0..50 {
            match self.udp.send(packet) {
                Ok(_) => return,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(_) => return,
            }
        }
    }

    /// Stop the mirroring app started by this session.
    pub fn stop(mut self) -> Result<(), CastError> {
        self.stop.store(true, Ordering::Relaxed);
        let mut channel = Channel::open(self.control)?;
        let _: Value = channel.request_within(
            RECEIVER,
            PLATFORM,
            json!({"type": "STOP", "sessionId": self.app_session_id}),
            "RECEIVER_STATUS",
            APP_TIMEOUT,
        )?;
        let _ = self.keepalive.take();
        Ok(())
    }
}

/// Compound RTCP packet split into (packet type, format/count, media SSRC, packet). Packets
/// shorter than 12 bytes (receiver reports without blocks, BYE, ...) are valid RTCP but carry no
/// media SSRC: they are skipped, never indexed.
fn rtcp_packets(mut rest: &[u8]) -> Vec<(u8, u8, u32, &[u8])> {
    let mut out = Vec::new();
    while rest.len() >= 4 {
        let length = (usize::from(u16::from_be_bytes([rest[2], rest[3]])) + 1) * 4;
        if length > rest.len() {
            break;
        }
        let packet = &rest[..length];
        if packet.len() >= 12 {
            let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
            out.push((packet[1], packet[0] & 0x1F, ssrc, packet));
        }
        rest = &rest[length..];
    }
    out
}

/// AES-128-CTR over the whole frame; nonce = IV mask with the frame id XOR-ed into bytes 8..12.
fn encrypt(key: &[u8; 16], iv_mask: &[u8; 16], frame_id: u32, data: &mut [u8]) {
    use aes::cipher::{KeyIvInit, StreamCipher};
    let mut nonce = *iv_mask;
    for (byte, id) in nonce[8..12].iter_mut().zip(frame_id.to_be_bytes()) {
        *byte ^= id;
    }
    let mut cipher = ctr::Ctr128BE::<aes::Aes128>::new(key.into(), &nonce.into());
    cipher.apply_keystream(data);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unreachable() -> CastError {
    CastError {
        code: ErrorCode::NetworkUnreachable,
        message: "Impossibile aprire il canale media verso il ricevitore.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_compound_rtcp_without_reading_past_short_packets() {
        // Empty receiver report (4 bytes), BYE with one SSRC (8 bytes), then a PLI (12 bytes).
        let mut buf = vec![0x80, 201, 0, 0];
        buf.extend([0x81, 203, 0, 1, 1, 2, 3, 4]);
        buf.extend([0x81, 206, 0, 2, 0, 0, 0, 9, 0, 0, 0, 7]);
        let packets = rtcp_packets(&buf);
        assert_eq!(packets.len(), 1);
        assert_eq!((packets[0].0, packets[0].1, packets[0].2), (206, 1, 7));
        // Truncated or tiny input: nothing, no panic.
        assert!(rtcp_packets(&[0x80, 201]).is_empty());
        assert!(rtcp_packets(&[0x80, 206, 0, 9, 0, 0]).is_empty());
    }

    #[test]
    fn packetises_with_cast_header_and_encrypts_per_frame() {
        let mut out = Output::new(96, 90_000).unwrap();
        let frame = vec![7u8; 3000];
        let packets = out.packetise(&frame, Duration::from_millis(100), true);
        assert_eq!(packets.len(), 3);
        let first = &packets[0];
        assert_eq!(first[0], 0x80);
        assert_eq!(first[1] & 0x7F, 96);
        assert_eq!(packets[2][1] & 0x80, 0x80, "marker on the last packet");
        assert_eq!(first[12] & 0xC0, 0xC0, "key frame with reference id");
        assert_eq!(
            u16::from_be_bytes([first[16], first[17]]),
            2,
            "max packet id"
        );
        // Decrypting the joined payloads restores the frame.
        let mut data: Vec<u8> = packets.iter().flat_map(|p| p[19..].to_vec()).collect();
        encrypt(&out.key, &out.iv_mask, 0, &mut data);
        assert_eq!(data, frame);
        assert_eq!(out.frame_id, 1);
    }

    #[test]
    fn resends_reported_packets_from_history() {
        let mut out = Output::new(96, 90_000).unwrap();
        out.packetise(&vec![1u8; 5000], Duration::ZERO, true);
        let now = Instant::now();
        assert_eq!(out.lost(0, 0xFFFF, 0, now).len(), 5);
        assert!(
            out.lost(0, 0xFFFF, 0, now + RESEND_INTERVAL / 2).is_empty(),
            "a repeated report does not send the same packets twice"
        );
        assert_eq!(
            out.lost(0, 1, 0b0000_0101, now + RESEND_INTERVAL).len(),
            3,
            "packet 1, plus 2 and 4 from the bitmask"
        );
        assert!(out.lost(9, 0, 0, now + RESEND_INTERVAL).is_empty());
    }

    #[test]
    fn follows_acknowledgements_across_the_8_bit_wrap() {
        let mut out = Output::new(96, 90_000).unwrap();
        out.acknowledge(255);
        assert_eq!(out.in_flight(), 0);
        for i in 0..1000u32 {
            assert!(out.admit(i == 0), "frame {i}");
            out.packetise(&[0; 10], Duration::ZERO, i == 0);
            if i > 20 {
                out.acknowledge((i - 20) as u8);
                assert_eq!(out.in_flight(), 20);
                // An older report changes nothing.
                out.acknowledge((i - 21) as u8);
                assert_eq!(out.in_flight(), 20);
            }
        }
        assert_eq!(out.dropped, 0);
    }

    /// One stream of a mirroring receiver, with the rules that matter here: frames too far ahead
    /// are ignored, missing ones are reported only once a later frame is known.
    struct FakeStream {
        ssrc: u32,
        /// Next frame to play.
        next: u32,
        /// One past the newest frame known.
        known: u32,
        highest: u32,
        frames: std::collections::HashMap<u32, (bool, usize, std::collections::HashSet<u16>)>,
        /// Newer receivers jump to a complete keyframe; older ones want every frame.
        skips: bool,
        jumps: u32,
    }

    impl FakeStream {
        fn new(ssrc: u32, skips: bool) -> Self {
            Self {
                ssrc,
                next: 0,
                known: 0,
                highest: 0,
                frames: Default::default(),
                skips,
                jumps: 0,
            }
        }

        fn packet(&mut self, data: &[u8]) {
            // Nearest frame to the highest seen, as the receiver expands the 8-bit id.
            let id =
                self.highest as i64 + i64::from(data[13].wrapping_sub(self.highest as u8) as i8);
            if id < 0 {
                return;
            }
            let id = id as u32;
            self.highest = self.highest.max(id);
            if id < self.next || id >= self.next + 120 {
                return;
            }
            self.known = self.known.max(id + 1);
            let total = usize::from(u16::from_be_bytes([data[16], data[17]])) + 1;
            self.frames
                .entry(id)
                .or_insert_with(|| (data[12] & 0x80 != 0, total, Default::default()))
                .2
                .insert(u16::from_be_bytes([data[14], data[15]]));
            loop {
                let complete = |id: &u32| {
                    self.frames
                        .get(id)
                        .is_some_and(|(_, n, got)| got.len() == *n)
                };
                if complete(&self.next) {
                    self.frames.remove(&self.next);
                    self.next += 1;
                    continue;
                }
                let jump = (self.next..self.known)
                    .find(|id| self.skips && complete(id) && self.frames[id].0);
                let Some(id) = jump else { break };
                self.jumps += 1;
                self.next = id;
            }
        }

        fn feedback(&self) -> Vec<u8> {
            let mut fields = Vec::new();
            for id in (self.next..self.known).take(60) {
                match self.frames.get(&id) {
                    None => fields.push([id as u8, 0xFF, 0xFF, 0]),
                    Some((_, total, got)) => {
                        for packet in (0..*total as u16).filter(|p| !got.contains(p)) {
                            let [a, b] = packet.to_be_bytes();
                            fields.push([id as u8, a, b, 0]);
                        }
                    }
                }
            }
            fields.truncate(200);
            let mut out = vec![0x8F, 206];
            out.extend((4 + fields.len() as u16).to_be_bytes());
            out.extend([0, 0, 0, 1]);
            out.extend(self.ssrc.to_be_bytes());
            out.extend(b"CAST");
            out.extend([
                (self.next as u8).wrapping_sub(1),
                fields.len() as u8,
                1,
                0x90,
            ]);
            out.extend(fields.concat());
            out
        }
    }

    fn recovers_after_blocked_network(skips: bool) {
        let tv = UdpSocket::bind("127.0.0.1:0").unwrap();
        tv.set_nonblocking(true).unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.connect(tv.local_addr().unwrap()).unwrap();
        udp.set_nonblocking(true).unwrap();
        let sender = udp.local_addr().unwrap();
        let mut session = Mirroring {
            receiver: tv.local_addr().unwrap(),
            udp,
            video: Some(Output::new(96, 90_000).unwrap()),
            audio: Some(Output::new(127, 48_000).unwrap()),
            started: Instant::now(),
            app_session_id: String::new(),
            control: sender,
            stop: Default::default(),
            ended: Default::default(),
            keepalive: None,
            last_report: None,
            stats: MirrorStats::default(),
            keyframe_wanted: false,
            last_feedback: None,
        };
        let mut streams = [
            FakeStream::new(session.video.as_ref().unwrap().ssrc, skips),
            FakeStream::new(session.audio.as_ref().unwrap().ssrc, skips),
        ];
        let mut tick = 0u64;
        // One tick is one video frame (33 ms of media) and three audio frames every two.
        let mut run = |session: &mut Mirroring,
                       streams: &mut [FakeStream; 2],
                       ticks: u64,
                       online: bool,
                       pause: Duration| {
            for _ in 0..ticks {
                let at = Duration::from_millis(tick * 33);
                let keyframe = tick.is_multiple_of(30) || session.take_keyframe_request();
                session.send_video(&[7; 3000], at, keyframe).unwrap();
                for _ in 0..1 + tick % 2 {
                    session.send_audio(&[7; 300], at).unwrap();
                }
                tick += 1;
                let mut buffer = [0u8; 2048];
                while let Ok(size) = tv.recv(&mut buffer) {
                    let ssrc = u32::from_be_bytes(buffer[8..12].try_into().unwrap());
                    if online && buffer[1] != 200 {
                        for stream in streams.iter_mut().filter(|s| s.ssrc == ssrc) {
                            stream.packet(&buffer[..size]);
                        }
                    }
                }
                if online {
                    for stream in streams.iter() {
                        tv.send_to(&stream.feedback(), sender).unwrap();
                    }
                }
                thread::sleep(pause);
            }
        };
        let step = Duration::from_millis(2);
        run(&mut session, &mut streams, 100, true, step);
        assert_eq!(session.stats().dropped_frames, 0);
        assert!(streams[0].next >= 98 && streams[1].next >= 145);
        // Twelve seconds without network, then it comes back.
        run(&mut session, &mut streams, 360, false, Duration::ZERO);
        assert!(session.stats().dropped_frames > 0);
        run(&mut session, &mut streams, 400, true, step);
        assert_eq!(streams.iter().any(|s| s.jumps > 0), skips);
        for (out, stream) in [&session.video, &session.audio]
            .into_iter()
            .flatten()
            .zip(&streams)
        {
            assert!(!out.stalled && !out.needs_keyframe);
            assert!(
                out.frame_id - stream.next <= 3,
                "sent {}, played {}",
                out.frame_id,
                stream.next
            );
        }
    }

    #[test]
    fn a_receiver_that_skips_to_keyframes_recovers_after_blocked_network() {
        recovers_after_blocked_network(true);
    }

    #[test]
    fn a_receiver_that_wants_every_frame_recovers_after_blocked_network() {
        recovers_after_blocked_network(false);
    }
}
