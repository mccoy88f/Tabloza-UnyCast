//! Bounded snapshots of Google Cast, DLNA and AirPlay advertisements.

mod snapshot;
mod ssdp;
pub use snapshot::{DiscoveryFailure, DiscoverySnapshot, discover_all};
pub use ssdp::discover_dlna;

use cast_core::{
    Capability, CastError, Device, Endpoint, ErrorCode, Mode, Protocol, Support, UnsupportedReason,
};
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

const CAST_SERVICE: &str = "_googlecast._tcp.local.";
const AIRPLAY_SERVICE: &str = "_airplay._tcp.local.";
const MAX_DEVICES: usize = 256;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Browse for the supplied duration and return the advertisements still present.
pub fn discover_google_cast(timeout: Duration) -> Result<Vec<Device>, CastError> {
    discover_mdns(CAST_SERVICE, timeout, device_from_service)
}

/// Browse for AirPlay receiver advertisements.
pub fn discover_airplay(timeout: Duration) -> Result<Vec<Device>, CastError> {
    discover_mdns(AIRPLAY_SERVICE, timeout, airplay_from_service)
}

type ServiceParser = fn(&ResolvedService) -> Option<Device>;

fn discover_mdns(
    service_type: &str,
    timeout: Duration,
    parse: ServiceParser,
) -> Result<Vec<Device>, CastError> {
    let daemon = ServiceDaemon::new().map_err(|_| CastError {
        code: ErrorCode::DiscoveryDenied,
        message: "Impossibile avviare la discovery mDNS.",
    })?;

    let result = browse(&daemon, service_type, timeout, parse);
    let shutdown = daemon
        .shutdown()
        .ok()
        .and_then(|status| status.recv_timeout(SHUTDOWN_TIMEOUT).ok());
    result.and_then(|devices| {
        if shutdown == Some(mdns_sd::DaemonStatus::Shutdown) {
            Ok(devices)
        } else {
            Err(CastError {
                code: ErrorCode::Internal,
                message: "Chiusura della discovery mDNS non confermata.",
            })
        }
    })
}

fn browse(
    daemon: &ServiceDaemon,
    service_type: &str,
    timeout: Duration,
    parse: ServiceParser,
) -> Result<Vec<Device>, CastError> {
    let events = daemon.browse(service_type).map_err(|_| CastError {
        code: ErrorCode::DiscoveryDenied,
        message: "Impossibile avviare la ricerca mDNS dei ricevitori.",
    })?;
    let started = Instant::now();
    let mut devices = BTreeMap::new();

    loop {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        match events.recv_timeout(remaining) {
            Ok(event) => apply_event(&mut devices, event, parse),
            Err(mdns_sd::RecvTimeoutError::Timeout) => break,
            Err(mdns_sd::RecvTimeoutError::Disconnected) => {
                return Err(CastError {
                    code: ErrorCode::Internal,
                    message: "Il servizio mDNS si è interrotto durante la ricerca.",
                });
            }
        }
    }

    Ok(devices.into_values().collect())
}

fn apply_event(devices: &mut BTreeMap<String, Device>, event: ServiceEvent, parse: ServiceParser) {
    match event {
        ServiceEvent::ServiceResolved(service) => {
            let key = service.get_fullname().to_ascii_lowercase();
            if devices.len() < MAX_DEVICES || devices.contains_key(&key) {
                if let Some(device) = parse(&service) {
                    devices.insert(key, device);
                } else {
                    devices.remove(&key);
                }
            }
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
            devices.remove(&fullname.to_ascii_lowercase());
        }
        _ => {}
    }
}

fn device_from_service(service: &ResolvedService) -> Option<Device> {
    let mut device = device_from_record(
        service.get_fullname(),
        service.get_property_val_str("fn"),
        service.get_port(),
        service.get_addresses_v4(),
    )?;
    if !cast_has_video(service.get_property_val_str("ca")) {
        mark_audio_only(&mut device);
    }
    Some(device)
}

/// Google Cast `ca` TXT record: bit 0 is video output. Speakers and audio groups do not set it.
/// Unknown (no record or unreadable) counts as video, so nothing is hidden by mistake.
fn cast_has_video(ca: Option<&str>) -> bool {
    ca.and_then(|value| value.trim().parse::<u32>().ok())
        .is_none_or(|bits| bits & 1 != 0)
}

/// Audio-only receiver: no web pages and no mirroring; media stays possible (audio).
fn mark_audio_only(device: &mut Device) {
    for endpoint in &mut device.endpoints {
        for capability in &mut endpoint.capabilities {
            match capability.mode {
                Mode::Web | Mode::Mirror => capability.support = Support::Unsupported,
                Mode::Media => capability.audio = Some(true),
            }
        }
    }
}

fn device_from_record(
    fullname: &str,
    name: Option<&str>,
    port: u16,
    addresses: impl IntoIterator<Item = Ipv4Addr>,
) -> Option<Device> {
    mdns_device(
        Protocol::GoogleCast,
        "google-cast",
        fullname,
        name,
        port,
        addresses,
        &[Mode::Web, Mode::Media, Mode::Mirror],
    )
}

fn airplay_from_service(service: &ResolvedService) -> Option<Device> {
    let fullname = service.get_fullname();
    let name = fullname
        .to_ascii_lowercase()
        .strip_suffix(&format!(".{AIRPLAY_SERVICE}"))
        .and_then(|instance| fullname.get(..instance.len()));
    let mut device = mdns_device(
        Protocol::AirPlay,
        "air-play",
        fullname,
        name,
        service.get_port(),
        service.get_addresses_v4(),
        &[Mode::Media, Mode::Mirror],
    )?;
    // Video from a URL needs the Video (bit 0) and HTTP Live Streams (bit 4) features.
    // Unknown when the receiver does not announce its features.
    let features = service.get_property_val_str("features");
    let (media, mirror) = if airplay2(service.get_property_val_str("srcvers")) {
        (Support::Unsupported, airplay_mirroring_support(features))
    } else {
        let video = airplay_video_support(features, service.get_property_val_str("pw"));
        (video, video)
    };
    let needs_fairplay = mirror == Support::Unsupported && airplay_needs_fairplay(features);
    for endpoint in &mut device.endpoints {
        for capability in &mut endpoint.capabilities {
            capability.support = match capability.mode {
                Mode::Mirror => mirror,
                _ => media,
            };
            if capability.mode == Mode::Mirror && needs_fairplay {
                capability.reason = Some(UnsupportedReason::FairPlay);
            }
        }
    }
    Some(device)
}

/// AirPlay 2 receivers (Apple TV with tvOS 11+, Macs, TVs with AirPlay built in) announce a
/// `srcvers` of 300 or more and require pairing: this library mirrors to them, but
/// plays no video from a URL there. AirPlay 1 receivers (older Apple TVs, receiver apps) announce 220.x. Unknown version: not AirPlay 2.
fn airplay2(srcvers: Option<&str>) -> bool {
    srcvers
        .and_then(|v| v.trim().split('.').next())
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 300)
}

/// Support for AirPlay 2 screen mirroring: announced (bit 7), and without Apple FairPlay (bit 14)
/// or with HomeKit pairing (bit 46), as Macs and recent Apple TVs.
fn airplay_mirroring_support(features: Option<&str>) -> Support {
    let bit = |features: u64, n: u32| features & (1 << n) != 0;
    if features
        .and_then(airplay_features)
        .is_some_and(|f| bit(f, 7) && (!bit(f, 14) || bit(f, 46)))
    {
        Support::Unknown
    } else {
        Support::Unsupported
    }
}

/// Mirroring announced (bit 7) with FairPlay (bit 14) and no HomeKit pairing (bit 46): there is no
/// other way in. No bit says that FairPlay is mandatory: Macs announce it and work without, so
/// receivers with bit 46 are left to the attempt.
fn airplay_needs_fairplay(features: Option<&str>) -> bool {
    features
        .and_then(airplay_features)
        .is_some_and(|f| f & 1 << 7 != 0 && f & 1 << 14 != 0 && f & 1 << 46 == 0)
}

/// The `features` record, low word first (`0x7F8AD0,0x38BCF46`).
fn airplay_features(features: &str) -> Option<u64> {
    let word = |text: &str| {
        let text = text.trim();
        u64::from_str_radix(text.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
    };
    let (low, high) = features.split_once(',').unwrap_or((features, "0"));
    // An unreadable second word says nothing about the first.
    Some(word(high).unwrap_or(0) << 32 | word(low)?)
}

/// Support for AirPlay video from a URL, from the `features` and `pw` TXT records.
fn airplay_video_support(features: Option<&str>, password: Option<&str>) -> Support {
    // A password (`pw=true`) does not settle it: receiver apps keep accepting video from a URL
    // and protect only mirroring. The play attempt decides.
    let _ = password;
    let Some(low) = features.and_then(airplay_features) else {
        return Support::Unknown;
    };
    if low & 0b1 != 0 && low & 0b1_0000 != 0 {
        Support::Unknown
    } else {
        Support::Unsupported
    }
}

fn mdns_device(
    protocol: Protocol,
    prefix: &str,
    fullname: &str,
    name: Option<&str>,
    port: u16,
    addresses: impl IntoIterator<Item = Ipv4Addr>,
    modes: &[Mode],
) -> Option<Device> {
    let mut addresses: Vec<Ipv4Addr> = addresses
        .into_iter()
        .filter(|address| {
            !address.is_unspecified() && !address.is_multicast() && !address.is_broadcast()
        })
        .collect();
    addresses.sort_unstable();
    addresses.dedup();
    if port == 0 || addresses.is_empty() {
        return None;
    }

    let id = format!("{prefix}:{}", fullname.to_ascii_lowercase());
    let name = name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(fullname)
        .to_owned();
    let endpoints = addresses
        .into_iter()
        .map(|ip| {
            let address = SocketAddr::from((ip, port));
            Endpoint {
                protocol,
                id: format!("{id}:{address}"),
                address,
                description_url: None,
                capabilities: modes
                    .iter()
                    .map(|&mode| Capability {
                        mode,
                        support: Support::Unknown,
                        audio: None,
                        reason: None,
                    })
                    .collect(),
            }
        })
        .collect();
    Some(Device {
        id,
        name,
        endpoints,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_airplay_video_support_from_txt() {
        use super::airplay_video_support as f;
        assert_eq!(
            f(Some("0x5A7FFEF7,0x400"), Some("false")),
            super::Support::Unknown
        );
        assert_eq!(
            f(Some("0x5A7FFEF7,0x400"), Some("true")),
            super::Support::Unknown
        );
        assert_eq!(f(Some("0x2"), None), super::Support::Unsupported);
        assert_eq!(f(None, None), super::Support::Unknown);
    }

    use super::*;

    const FULLNAME: &str = "Sala._googlecast._tcp.local.";
    const IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 21);

    #[test]
    fn resolves_unique_endpoints_without_claiming_support() {
        let device = device_from_record(
            FULLNAME,
            Some("Sala riunioni"),
            8009,
            [IP, Ipv4Addr::UNSPECIFIED, IP],
        )
        .expect("valid advertisement");

        assert_eq!(device.name, "Sala riunioni");
        assert_eq!(device.endpoints.len(), 1);
        assert_eq!(device.endpoints[0].address, SocketAddr::from((IP, 8009)));
        assert_eq!(device.endpoints[0].capabilities.len(), 3);
        assert!(device.endpoints[0].capabilities.iter().all(|capability| {
            capability.support == Support::Unknown && capability.audio.is_none()
        }));
    }

    #[test]
    fn recognises_airplay2_from_srcvers() {
        assert!(airplay2(Some("960.13.1")));
        assert!(airplay2(Some("366.0")));
        assert!(!airplay2(Some("220.68")));
        assert!(!airplay2(None));
        assert!(!airplay2(Some("x")));
    }

    #[test]
    fn offers_mirroring_to_airplay2_receivers() {
        let f = |features| airplay_mirroring_support(Some(features));
        assert_eq!(f("0x7F8AD0,0x38BCF46"), Support::Unknown, "Samsung");
        assert_eq!(f("0x4A7FCFD5,0x38174FDE"), Support::Unknown, "Mac");
        assert_eq!(f("0x4A7FDFD5,0x3C177FDE"), Support::Unknown, "Apple TV 4K");
        assert_eq!(f("0x5A7FFFF7,0x1E"), Support::Unsupported, "Apple TV 3");
        assert_eq!(f("0x445F8A00,0x1C340"), Support::Unsupported, "speaker");
        assert_eq!(airplay_mirroring_support(None), Support::Unsupported);
    }

    #[test]
    fn tells_receivers_that_need_fairplay_from_speakers() {
        let f = |features| super::airplay_needs_fairplay(Some(features));
        assert!(f("0x5A7FFFF7,0x1E"), "Apple TV 3");
        assert!(!f("0x7F8AD0,0x38BCF46"), "Samsung");
        assert!(!f("0x4A7FCFD5,0x38174FDE"), "Mac");
        assert!(!f("0x4A7FDFD5,0x3C177FDE"), "Apple TV 4K");
        assert!(!f("0x445F8A00,0x1C340"), "speaker");
        assert!(!super::airplay_needs_fairplay(None));
    }

    #[test]
    fn reads_cast_video_output_from_ca() {
        assert!(cast_has_video(Some("4101")));
        assert!(!cast_has_video(Some("2052")));
        assert!(cast_has_video(None));
        assert!(cast_has_video(Some("x")));
        let mut device =
            device_from_record(FULLNAME, None, 8009, [IP]).expect("valid advertisement");
        mark_audio_only(&mut device);
        let caps = &device.endpoints[0].capabilities;
        assert!(
            caps.iter()
                .filter(|c| c.mode != Mode::Media)
                .all(|c| c.support == Support::Unsupported)
        );
    }

    #[test]
    fn rejects_missing_endpoint() {
        assert!(device_from_record(FULLNAME, None, 0, [IP]).is_none());
        assert!(device_from_record(FULLNAME, None, 8009, [Ipv4Addr::BROADCAST]).is_none());
    }

    #[test]
    fn removes_records_case_insensitively() {
        let device = device_from_record(FULLNAME, None, 8009, [IP]).expect("valid advertisement");
        assert_eq!(device.name, FULLNAME);
        let mut devices = BTreeMap::from([(FULLNAME.to_ascii_lowercase(), device)]);
        apply_event(
            &mut devices,
            ServiceEvent::ServiceRemoved(CAST_SERVICE.to_owned(), FULLNAME.to_ascii_uppercase()),
            device_from_service,
        );
        assert!(devices.is_empty());
    }
}
