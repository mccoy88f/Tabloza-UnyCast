use cast_core::{Capability, CastError, Device, Endpoint, ErrorCode, Mode, Protocol, Support};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

const MEDIA_RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const MAX_RESULTS: usize = 256;
const MAX_PACKET: usize = 4096;

/// Search for IPv4 DLNA renderers through SSDP on the default network interface.
pub fn discover_dlna(timeout: Duration) -> Result<Vec<Device>, CastError> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|_| CastError {
        code: ErrorCode::DiscoveryDenied,
        message: "Impossibile aprire il socket SSDP.",
    })?;
    socket.set_multicast_ttl_v4(1).map_err(network_error)?;
    let target = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
    search(&socket, target, timeout)
}

fn search(
    socket: &UdpSocket,
    target: SocketAddrV4,
    timeout: Duration,
) -> Result<Vec<Device>, CastError> {
    if timeout.is_zero() {
        return Ok(Vec::new());
    }

    let mx = timeout.as_secs().clamp(1, 3);
    let request = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: {mx}\r\nST: {MEDIA_RENDERER}\r\n\r\n"
    );
    socket
        .send_to(request.as_bytes(), target)
        .map_err(network_error)?;

    let started = Instant::now();
    let mut devices = BTreeMap::new();
    let mut packet = [0; 65_507];

    while devices.len() < MAX_RESULTS {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        socket
            .set_read_timeout(Some(remaining))
            .map_err(network_error)?;
        match socket.recv_from(&mut packet) {
            Ok((size, SocketAddr::V4(source))) if size <= MAX_PACKET => {
                if let Some(device) = parse_response(&packet[..size], *source.ip()) {
                    let address = device.endpoints[0].address;
                    devices.insert((device.id.clone(), address), device);
                }
            }
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(network_error(error)),
        }
    }

    Ok(devices.into_values().collect())
}

fn network_error(_: std::io::Error) -> CastError {
    CastError {
        code: ErrorCode::NetworkUnreachable,
        message: "Ricerca SSDP non disponibile sulla rete corrente.",
    }
}

fn parse_response(packet: &[u8], source: Ipv4Addr) -> Option<Device> {
    let (headers, _) = std::str::from_utf8(packet).ok()?.split_once("\r\n\r\n")?;
    let mut lines = headers.split("\r\n");
    let mut status = lines.next()?.split_ascii_whitespace();
    if status.next()? != "HTTP/1.1" || status.next()? != "200" {
        return None;
    }

    let mut search_target = None;
    let mut usn = None;
    let mut location = None;
    for line in lines {
        let (key, value) = line.split_once(':')?;
        let field = if key.eq_ignore_ascii_case("st") {
            &mut search_target
        } else if key.eq_ignore_ascii_case("usn") {
            &mut usn
        } else if key.eq_ignore_ascii_case("location") {
            &mut location
        } else {
            continue;
        };
        if field.replace(value.trim()).is_some() {
            return None;
        }
    }

    if !search_target?.eq_ignore_ascii_case(MEDIA_RENDERER) {
        return None;
    }
    let (uuid, service_type) = usn?.split_once("::")?;
    let uuid = uuid.strip_prefix("uuid:")?;
    if uuid.is_empty()
        || uuid.len() > 128
        || !uuid
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || !service_type.eq_ignore_ascii_case(MEDIA_RENDERER)
    {
        return None;
    }

    // Only the sender's numeric IPv4 endpoint is surfaced. No LOCATION fetch is performed.
    let location = location?;
    let authority = location.strip_prefix("http://")?.split('/').next()?;
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()?),
        None => (authority, 80),
    };
    if host.parse::<Ipv4Addr>().ok()? != source || port == 0 {
        return None;
    }

    let address = SocketAddr::from((source, port));
    let id = format!("dlna:{}:{address}", uuid.to_ascii_lowercase());
    Some(Device {
        name: format!("DLNA {source}"),
        endpoints: vec![Endpoint {
            id: id.clone(),
            protocol: Protocol::Dlna,
            address,
            description_url: Some(location.to_owned()),
            capabilities: vec![Capability {
                mode: Mode::Media,
                support: Support::Unknown,
                audio: None,
                reason: None,
            }],
        }],
        id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(location: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nSt: {MEDIA_RENDERER}\r\nUSN: uuid:demo-1::{MEDIA_RENDERER}\r\nLOCATION: {location}\r\n\r\n"
        )
    }

    #[test]
    fn parses_renderer_with_numeric_sender_address() {
        let source = Ipv4Addr::new(192, 168, 1, 5);
        let device = parse_response(
            response("http://192.168.1.5:8080/desc.xml").as_bytes(),
            source,
        )
        .expect("valid renderer");
        assert_eq!(
            device.endpoints[0].address,
            SocketAddr::from((source, 8080))
        );
        assert_eq!(device.endpoints[0].protocol, Protocol::Dlna);
        assert_eq!(
            device.endpoints[0].description_url.as_deref(),
            Some("http://192.168.1.5:8080/desc.xml")
        );
        assert_eq!(
            device.endpoints[0].capabilities[0].support,
            Support::Unknown
        );
    }

    #[test]
    fn rejects_conflicting_or_ambiguous_advertisements() {
        let source = Ipv4Addr::new(192, 168, 1, 5);
        for location in [
            "http://192.168.1.6/desc.xml",
            "http://receiver.local/desc.xml",
            "http://192.168.1.5:0/desc.xml",
            "http://192.168.1.5@receiver.local/desc.xml",
        ] {
            assert!(parse_response(response(location).as_bytes(), source).is_none());
        }
        let duplicate = response("http://192.168.1.5/desc.xml").replace(
            "\r\n\r\n",
            "\r\nLocation: http://192.168.1.5/duplicate.xml\r\n\r\n",
        );
        assert!(parse_response(duplicate.as_bytes(), source).is_none());
        let server =
            response("http://192.168.1.5/desc.xml").replace("MediaRenderer", "MediaServer");
        assert!(parse_response(server.as_bytes(), source).is_none());
    }

    #[test]
    fn searches_and_deduplicates_over_udp() {
        let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let SocketAddr::V4(target) = server.local_addr().unwrap() else {
            unreachable!()
        };
        let fixture = std::thread::spawn(move || {
            let mut request = [0; 512];
            let (len, client) = server.recv_from(&mut request).unwrap();
            assert!(
                std::str::from_utf8(&request[..len])
                    .unwrap()
                    .contains(MEDIA_RENDERER)
            );
            let record = response("http://127.0.0.1:8080/description.xml");
            server.send_to(record.as_bytes(), client).unwrap();
            server.send_to(record.as_bytes(), client).unwrap();
        });
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let devices = search(&client, target, Duration::from_secs(1)).unwrap();
        fixture.join().unwrap();
        assert_eq!(devices.len(), 1);
    }
}
