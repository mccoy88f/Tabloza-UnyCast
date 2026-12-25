//! Experiment: AirPlay 2 remote-control session (SETUP + event channel) before `/play`.

use super::*;

pub(crate) fn play_ap2(
    address: SocketAddr,
    url: &str,
    start_position: f64,
    credentials: Option<&Credentials>,
) -> Result<Playback, CastError> {
    let mut connection = Connection::authenticated(address, credentials)?;
    let session = new_session_id()?;
    let local = connection.socket.local_addr().map_err(|_| internal())?.ip();
    let uri = format!("rtsp://{local}/{}", &session[..8]);
    let timing = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|_| internal())?;
    let timing_port = timing.local_addr().map_err(|_| internal())?.port();
    // Minimal AirPlay NTP timing responder: answer 0xD2 requests with 0xD3 replies.
    if let Ok(responder) = timing.try_clone() {
        std::thread::spawn(move || {
            let ntp_now = || {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                let secs = now.as_secs() + 2_208_988_800;
                let frac = ((u64::from(now.subsec_nanos())) << 32) / 1_000_000_000;
                let mut b = [0u8; 8];
                b[..4].copy_from_slice(&(secs as u32).to_be_bytes());
                b[4..].copy_from_slice(&(frac as u32).to_be_bytes());
                b
            };
            let mut buffer = [0u8; 128];
            let mut seen = 0;
            while let Ok((read, from)) = responder.recv_from(&mut buffer) {
                let received = ntp_now();
                if seen < 3 {
                    eprintln!(
                        "[ap2] timing packet {read}B type=0x{:02x} from {from}",
                        buffer[1]
                    );
                    seen += 1;
                }
                if read >= 32 && buffer[1] & 0x7F == 0x52 {
                    let mut reply = [0u8; 32];
                    reply[0] = 0x80;
                    reply[1] = 0xD3;
                    reply[2..4].copy_from_slice(&buffer[2..4]);
                    reply[8..16].copy_from_slice(&buffer[24..32]);
                    reply[16..24].copy_from_slice(&received);
                    reply[24..32].copy_from_slice(&ntp_now());
                    let _ = responder.send_to(&reply, from);
                }
            }
        });
    }
    let group = new_session_id()?;
    let setup = bplist::dictionary(&[
        ("deviceID", bplist::Value::Text(device_id())),
        ("sessionUUID", bplist::Value::Text(&session)),
        ("timingProtocol", bplist::Value::Text("NTP")),
        ("timingPort", bplist::Value::Int(u32::from(timing_port))),
        ("isMultiSelectAirPlay", bplist::Value::Bool(true)),
        ("groupContainsGroupLeader", bplist::Value::Bool(false)),
        ("groupUUID", bplist::Value::Text(&group)),
        ("macAddress", bplist::Value::Text(device_id())),
        ("model", bplist::Value::Text("iPhone14,2")),
        ("name", bplist::Value::Text(cast_core::SENDER_NAME)),
        ("osName", bplist::Value::Text("iPhone OS")),
        ("sourceVersion", bplist::Value::Text("550.10")),
        ("senderSupportsRelay", bplist::Value::Bool(false)),
        ("statsCollectionEnabled", bplist::Value::Bool(false)),
    ]);
    let dacp = "A1B2C3D4E5F60718";
    let _ = connection
        .socket
        .set_read_timeout(Some(Duration::from_secs(30)));
    let reply = connection.request(
        "SETUP",
        &uri,
        &session,
        Some(("application/x-apple-binary-plist", &setup)),
        &[
            ("DACP-ID", dacp),
            ("Client-Instance", dacp),
            ("Active-Remote", "1234567890"),
            ("X-Apple-ProtocolVersion", "1"),
        ],
    );
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            eprintln!("[ap2] SETUP failed: {}", error.message);
            return Err(error);
        }
    };
    eprintln!("[ap2] SETUP head:\n{}", reply.head.trim());
    if let Some(value) = reply
        .head
        .lines()
        .find_map(|l| l.strip_prefix("Session:"))
        .map(|v| v.split(';').next().unwrap_or("").trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        connection.rtsp_session = Some(value);
    }
    let event_port = bplist::integer(&reply.raw, "eventPort");
    eprintln!(
        "[ap2] SETUP -> {} eventPort={event_port:?} body={}B",
        reply.status,
        reply.raw.len()
    );
    if let (Some(port), Some(shared)) = (event_port, connection.shared.clone()) {
        let target = SocketAddr::new(address.ip(), port as u16);
        std::thread::spawn(move || {
            let Ok(mut socket) = TcpStream::connect_timeout(&target, TIMEOUT) else {
                eprintln!("[ap2] event connect failed");
                return;
            };
            let Some(mut channel) = secure::Secure::events(&shared) else {
                return;
            };
            let mut inbox = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let Ok(read) = socket.read(&mut chunk) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                let Some(plain) = channel.open(&chunk[..read]) else {
                    eprintln!("[ap2] event decrypt failed");
                    break;
                };
                inbox.extend_from_slice(&plain);
                while let Some(end) = inbox.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&inbox[..end]).into_owned();
                    let length = head
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(n, _)| n.trim().eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if inbox.len() < end + 4 + length {
                        break;
                    }
                    let body = inbox[end + 4..end + 4 + length].to_vec();
                    inbox.drain(..end + 4 + length);
                    let cseq = head
                        .lines()
                        .find_map(|l| l.strip_prefix("CSeq:"))
                        .map(str::trim)
                        .unwrap_or("0")
                        .to_owned();
                    eprintln!(
                        "[ap2] event: {} ({}B) {}",
                        head.lines().next().unwrap_or(""),
                        body.len(),
                        String::from_utf8_lossy(&body)
                            .chars()
                            .filter(|c| c.is_ascii_graphic() || *c == ' ')
                            .take(200)
                            .collect::<String>()
                    );
                    let reply = format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 0\r\nAudio-Latency: 0\r\n\r\n"
                    );
                    let _ = socket.write_all(&channel.seal(reply.as_bytes()));
                }
            }
            eprintln!("[ap2] event channel closed");
        });
        std::thread::sleep(Duration::from_millis(300));
    }
    let _keep_timing = timing;
    let item = new_session_id()?;
    let plist = bplist::dictionary(&[
        ("Content-Location", bplist::Value::Text(url)),
        (
            "Start-Position-Seconds",
            bplist::Value::Real(start_position),
        ),
        ("Start-Position", bplist::Value::Real(start_position)),
        ("uuid", bplist::Value::Text(&item)),
        ("sessionID", bplist::Value::Int(1)),
        ("X-Apple-Session-ID", bplist::Value::Text(&session)),
        ("streamType", bplist::Value::Int(1)),
        ("mediaType", bplist::Value::Text("file")),
        ("rate", bplist::Value::Real(1.0)),
        ("volume", bplist::Value::Real(1.0)),
        ("clientBundleID", bplist::Value::Text("com.apple.TVRemote")),
        ("clientProcName", bplist::Value::Text("com.apple.TVRemote")),
        ("SenderMACAddress", bplist::Value::Text(device_id())),
        ("model", bplist::Value::Text("iPhone14,2")),
        ("mightSupportStorePastisKeys", bplist::Value::Bool(false)),
        ("playbackRestrictions", bplist::Value::Int(0)),
    ]);
    expect_ok(connection.request(
        "POST",
        "/play",
        &session,
        Some(("application/x-apple-binary-plist", &plist)),
        &[],
    )?)?;
    Ok(Playback {
        address,
        session,
        paired: true,
        credentials: credentials.cloned(),
        connection: Mutex::new(Some(connection)),
        stopped: None,
    })
}
