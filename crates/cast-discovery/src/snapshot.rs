use crate::{discover_airplay, discover_dlna, discover_google_cast};
use cast_core::{CastError, Device, ErrorCode, Protocol};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::thread;
use std::time::Duration;

#[derive(Debug, Serialize)]
pub struct DiscoverySnapshot {
    pub devices: Vec<Device>,
    pub errors: Vec<DiscoveryFailure>,
}

#[derive(Debug, Serialize)]
pub struct DiscoveryFailure {
    pub protocol: Protocol,
    pub error: CastError,
}

/// Run discovery providers concurrently and retain results from each
/// successful provider when others fail.
///
/// A unique one-to-one match on the advertised IP groups endpoints for this
/// snapshot. The match does not establish a persistent device identity.
///
/// The computer that searches is left out: a Mac with its AirPlay receiver on answers its own search.
pub fn discover_all(timeout: Duration) -> DiscoverySnapshot {
    thread::scope(|scope| {
        let workers = [
            thread::Builder::new().spawn_scoped(scope, || discover_google_cast(timeout)),
            thread::Builder::new().spawn_scoped(scope, || discover_airplay(timeout)),
            thread::Builder::new().spawn_scoped(scope, || discover_dlna(timeout)),
        ];
        let results = workers.map(|worker| {
            worker
                .ok()
                .and_then(|worker| worker.join().ok())
                .unwrap_or(Err(CastError {
                    code: ErrorCode::Internal,
                    message: "Impossibile completare la ricerca dei ricevitori.",
                }))
        });
        snapshot(results, &own_addresses())
    })
}

/// Addresses of this computer. Unreadable: none, and nothing is hidden.
fn own_addresses() -> BTreeSet<IpAddr> {
    if_addrs::get_if_addrs()
        .map(|interfaces| interfaces.iter().map(|i| i.ip()).collect())
        .unwrap_or_default()
}

/// Every address must be ours: computers with virtual machines or containers can share one
/// (`192.168.64.1`, `172.17.0.1`) and still be different receivers.
fn is_this_computer(device: &Device, own: &BTreeSet<IpAddr>) -> bool {
    !device.endpoints.is_empty()
        && device
            .endpoints
            .iter()
            .all(|endpoint| own.contains(&endpoint.address.ip()))
}

fn snapshot(
    results: [Result<Vec<Device>, CastError>; 3],
    own: &BTreeSet<IpAddr>,
) -> DiscoverySnapshot {
    let mut errors = Vec::new();
    let mut devices = Vec::new();
    // A grouped device keeps the first name and id: DLNA goes last, its search only gives an IP.
    for (protocol, result) in [Protocol::GoogleCast, Protocol::AirPlay, Protocol::Dlna]
        .into_iter()
        .zip(results)
    {
        match result {
            Ok(mut found) => {
                found.retain(|device| !is_this_computer(device, own));
                group_devices(&mut devices, found);
            }
            Err(error) => errors.push(DiscoveryFailure { protocol, error }),
        }
    }
    DiscoverySnapshot { devices, errors }
}

fn group_devices(existing: &mut Vec<Device>, incoming: Vec<Device>) {
    let existing_addresses = unique_devices_by_ip(existing);
    let incoming_addresses = unique_devices_by_ip(&incoming);
    let matches: Vec<_> = incoming
        .iter()
        .enumerate()
        .map(|(index, device)| {
            let mut candidates = device.endpoints.iter().filter_map(|endpoint| {
                let ip = endpoint.address.ip();
                if incoming_addresses.get(&ip) != Some(&Some(index)) {
                    return None;
                }
                existing_addresses.get(&ip).copied().flatten()
            });
            let candidate = candidates.next()?;
            candidates
                .all(|other| other == candidate)
                .then_some(candidate)
        })
        .collect();
    let mut match_counts = vec![0; existing.len()];
    for &index in matches.iter().flatten() {
        match_counts[index] += 1;
    }

    for (device, matched) in incoming.into_iter().zip(matches) {
        match matched {
            Some(index) if match_counts[index] == 1 => {
                existing[index].endpoints.extend(device.endpoints);
            }
            _ => existing.push(device),
        }
    }
}

fn unique_devices_by_ip(devices: &[Device]) -> BTreeMap<IpAddr, Option<usize>> {
    let mut addresses = BTreeMap::new();
    for (index, device) in devices.iter().enumerate() {
        for endpoint in &device.endpoints {
            let owner = addresses
                .entry(endpoint.address.ip())
                .or_insert(Some(index));
            if *owner != Some(index) {
                *owner = None;
            }
        }
    }
    addresses
}

#[cfg(test)]
mod tests {
    use super::*;
    use cast_core::Endpoint;
    use std::net::{Ipv4Addr, SocketAddr};

    fn device(id: &str, protocol: Protocol, addresses: &[u8]) -> Device {
        let port = match protocol {
            Protocol::GoogleCast => 8009,
            Protocol::Dlna => 8080,
            Protocol::AirPlay => 7000,
            _ => unreachable!(),
        };
        let endpoints = addresses
            .iter()
            .map(|&last| {
                let address = SocketAddr::from((Ipv4Addr::new(192, 168, 1, last), port));
                Endpoint {
                    id: format!("{id}:{address}"),
                    protocol,
                    address,
                    description_url: (protocol == Protocol::Dlna)
                        .then(|| format!("http://{address}/renderer.xml")),
                    capabilities: Vec::new(),
                }
            })
            .collect();
        Device {
            id: id.into(),
            name: id.into(),
            endpoints,
        }
    }

    fn found(results: [Result<Vec<Device>, CastError>; 3]) -> DiscoverySnapshot {
        snapshot(results, &BTreeSet::new())
    }

    #[test]
    fn leaves_out_the_computer_that_searches() {
        let own = [2, 64].map(|last| IpAddr::from([192, 168, 1, last])).into();
        let this_mac = device("This Mac", Protocol::AirPlay, &[2, 64]);
        // Same virtual machine address as ours, and one of its own on the network.
        let other_mac = device("Other Mac", Protocol::AirPlay, &[3, 64]);
        let tv = device("TV", Protocol::GoogleCast, &[4]);
        let server = device("DLNA on this Mac", Protocol::Dlna, &[2]);
        let result = snapshot(
            [
                Ok(vec![tv.clone()]),
                Ok(vec![this_mac, other_mac.clone()]),
                Ok(vec![server]),
            ],
            &own,
        );

        assert_eq!(result.devices, vec![tv, other_mac]);
    }

    #[test]
    fn knows_its_own_addresses() {
        assert!(own_addresses().contains(&IpAddr::from([127, 0, 0, 1])));
    }

    #[test]
    fn groups_a_unique_shared_ip_and_retains_each_endpoint() {
        let mut cast = device("TV del salotto", Protocol::GoogleCast, &[2, 3]);
        let dlna = device("DLNA receiver", Protocol::Dlna, &[3]);
        let other = device("Other receiver", Protocol::Dlna, &[4]);
        cast.endpoints.extend(dlna.endpoints.clone());
        let result = found([
            Ok(vec![device(
                "TV del salotto",
                Protocol::GoogleCast,
                &[2, 3],
            )]),
            Ok(vec![]),
            Ok(vec![dlna, other.clone()]),
        ]);

        assert_eq!(result.devices, vec![cast, other]);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn names_a_tv_found_over_airplay_and_dlna_after_airplay() {
        let airplay = device("Samsung", Protocol::AirPlay, &[3]);
        let dlna = device("DLNA 192.168.1.3", Protocol::Dlna, &[3]);
        let result = found([Ok(vec![]), Ok(vec![airplay]), Ok(vec![dlna])]);

        assert_eq!(result.devices.len(), 1);
        assert_eq!(result.devices[0].name, "Samsung");
        assert_eq!(result.devices[0].endpoints.len(), 2);
    }

    #[test]
    fn leaves_ambiguous_ip_matches_separate() {
        for (cast_ips, dlna_ips) in [
            (vec![vec![2], vec![2]], vec![vec![2]]),
            (vec![vec![2]], vec![vec![2], vec![2]]),
            (vec![vec![2, 3]], vec![vec![2], vec![3]]),
        ] {
            let cast = cast_ips
                .iter()
                .map(|ips| device("Cast", Protocol::GoogleCast, ips))
                .collect::<Vec<_>>();
            let dlna = dlna_ips
                .iter()
                .map(|ips| device("DLNA", Protocol::Dlna, ips))
                .collect::<Vec<_>>();
            let expected = cast.iter().chain(&dlna).cloned().collect::<Vec<_>>();

            assert_eq!(found([Ok(cast), Ok(vec![]), Ok(dlna)]).devices, expected);
        }
    }

    #[test]
    fn keeps_devices_when_the_other_protocol_fails() {
        let dlna = device("DLNA receiver", Protocol::Dlna, &[3]);
        let result = found([
            Err(CastError {
                code: ErrorCode::DiscoveryDenied,
                message: "Socket unavailable",
            }),
            Ok(vec![]),
            Ok(vec![dlna.clone()]),
        ]);

        assert_eq!(result.devices, vec![dlna]);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors[0].protocol, Protocol::GoogleCast);
        assert_eq!(result.errors[0].error.code, ErrorCode::DiscoveryDenied);
    }
}
