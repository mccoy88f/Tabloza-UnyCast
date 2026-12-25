use super::*;
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

const INFO_PLAYING: &str = "<plist><dict><key>duration</key><real>16</real><key>position</key><real>7.9</real><key>rate</key><real>1</real><key>readyToPlay</key><integer>1</integer></dict></plist>";

/// Fake receiver: answers each request on one kept-alive connection and reports what it saw.
fn receiver(answers: Vec<(u16, &'static str)>) -> (SocketAddr, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        for (status, body) in answers {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read(&mut byte).unwrap_or(0) == 0 {
                    return;
                }
                head.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&head).into_owned();
            let length = text
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut content = vec![0u8; length];
            socket.read_exact(&mut content).unwrap();
            tx.send(format!("{text}{}", String::from_utf8_lossy(&content)))
                .unwrap();
            // Like the Android receiver: /play answers without Content-Length.
            let reply = if body.is_empty() {
                format!("HTTP/1.1 {status} OK\r\nServer: AirTunes/220.68\r\n\r\n")
            } else {
                format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            socket.write_all(reply.as_bytes()).unwrap();
        }
    });
    (address, rx)
}

#[test]
fn plays_queries_and_stops_on_one_connection() {
    let (address, seen) = receiver(vec![(200, ""), (200, INFO_PLAYING), (200, "")]);
    let mut playback = play(address, "http://192.168.1.10:8080/t/live.m3u8", 0.0, None).unwrap();
    let request = seen.recv().unwrap();
    assert!(request.starts_with("POST /play HTTP/1.1"));
    assert!(request.contains("Content-Location: http://192.168.1.10:8080/t/live.m3u8"));
    assert!(request.contains("X-Apple-Session-ID: "));
    assert_eq!(playback.status().unwrap(), PlaybackState::Playing);
    assert!(seen.recv().unwrap().starts_with("GET /playback-info"));
    assert_eq!(playback.stop().unwrap(), StopOutcome::Stopped);
    assert!(seen.recv().unwrap().starts_with("POST /stop"));
    assert_eq!(playback.stop().unwrap(), StopOutcome::Stopped, "idempotent");
}

#[test]
fn tries_transient_pairing_and_reports_receivers_that_want_a_pin() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        // First connection: AirPlay 1 /play refused. Second: pair-setup M1 answered with an error.
        for reply in [
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n"
                .as_bytes()
                .to_vec(),
            {
                let body = pairing::tlv::encode(&[
                    (pairing::tlv::STATE, &[2]),
                    (pairing::tlv::ERROR, &[2]),
                ]);
                let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                    .into_bytes();
                r.extend(body);
                r
            },
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let read = socket.read(&mut buffer).unwrap();
            tx.send(String::from_utf8_lossy(&buffer[..read]).into_owned())
                .unwrap();
            socket.write_all(&reply).unwrap();
        }
    });
    let error = play(address, "http://192.168.1.10/a.m3u8", 0.0, None)
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::PairingRequired);
    assert!(rx.recv().unwrap().starts_with("POST /play"));
    let pairing = rx.recv().unwrap();
    assert!(pairing.starts_with("POST /pair-setup"));
    assert!(pairing.contains("X-Apple-HKP: 4"));
}

#[test]
fn reads_playback_states() {
    assert_eq!(state_from_info(""), PlaybackState::Idle);
    assert_eq!(state_from_info(INFO_PLAYING), PlaybackState::Playing);
    let paused = INFO_PLAYING.replace(
        "<key>rate</key><real>1</real>",
        "<key>rate</key><real>0</real>",
    );
    assert_eq!(state_from_info(&paused), PlaybackState::Paused);
    let loading = "<plist><dict><key>readyToPlay</key><false/></dict></plist>";
    assert_eq!(state_from_info(loading), PlaybackState::Loading);
}
