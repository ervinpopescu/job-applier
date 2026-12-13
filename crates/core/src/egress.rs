use anyhow::{bail, Context, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use tokio::net::lookup_host;

const RESTRICTED_PORTS: [u16; 14] = [
    22, 25, 5900, 5901, 6080, 8000, 8899, 9222, 2375, 2376, 3306, 5432, 6379, 27017,
];
const RESTRICTED_HOSTNAMES: [&str; 9] = [
    "localhost",
    "localhost.localdomain",
    "broadcasthost",
    "local",
    "internal",
    "metadata.google.internal",
    "instance-data",
    "docker.for.mac.localhost",
    "docker.for.win.localhost",
];

pub fn is_restricted_port(port: u16) -> bool {
    RESTRICTED_PORTS.contains(&port)
}

fn is_restricted_hostname(host: &str) -> bool {
    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    RESTRICTED_HOSTNAMES
        .iter()
        .any(|restricted| host == *restricted || host.ends_with(&format!(".{restricted}")))
}

fn in_v4_network(ip: Ipv4Addr, network: Ipv4Addr, prefix: u32) -> bool {
    let mask = u32::MAX << (32 - prefix);
    u32::from(ip) & mask == u32::from(network) & mask
}

fn in_v6_network(ip: Ipv6Addr, network: Ipv6Addr, prefix: u32) -> bool {
    let mask = u128::MAX << (128 - prefix);
    u128::from(ip) & mask == u128::from(network) & mask
}

fn in_any_v6_network(ip: Ipv6Addr, networks: &[(Ipv6Addr, u32)]) -> bool {
    networks
        .iter()
        .any(|(network, prefix)| in_v6_network(ip, *network, *prefix))
}

/// Returns true for non-public and special-use IP ranges denied by outbound egress policy.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || in_v4_network(v4, Ipv4Addr::new(0, 0, 0, 0), 8)
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || in_v4_network(v4, Ipv4Addr::new(100, 64, 0, 0), 10)
                || in_v4_network(v4, Ipv4Addr::new(192, 0, 0, 0), 24)
                || in_v4_network(v4, Ipv4Addr::new(192, 0, 2, 0), 24)
                || in_v4_network(v4, Ipv4Addr::new(198, 18, 0, 0), 15)
                || in_v4_network(v4, Ipv4Addr::new(198, 51, 100, 0), 24)
                || in_v4_network(v4, Ipv4Addr::new(203, 0, 113, 0), 24)
                || in_v4_network(v4, Ipv4Addr::new(240, 0, 0, 0), 4)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            let iana_services = in_v6_network(v6, Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23)
                && !in_any_v6_network(
                    v6,
                    &[
                        (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 1), 128),
                        (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 2), 128),
                        (Ipv6Addr::new(0x2001, 3, 0, 0, 0, 0, 0, 0), 32),
                        (Ipv6Addr::new(0x2001, 4, 0x112, 0, 0, 0, 0, 0), 48),
                        (Ipv6Addr::new(0x2001, 0x20, 0, 0, 0, 0, 0, 0), 28),
                        (Ipv6Addr::new(0x2001, 0x30, 0, 0, 0, 0, 0, 0), 28),
                    ],
                );
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || iana_services
                || in_any_v6_network(
                    v6,
                    &[
                        (Ipv6Addr::new(0x0064, 0xff9b, 0, 0, 0, 0, 0, 0), 96),
                        (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
                        (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
                        (Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10),
                        (Ipv6Addr::new(0x0064, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
                        (Ipv6Addr::new(0x0100, 0, 0, 0, 0, 0, 0, 0), 64),
                        (Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0), 32),
                        (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
                        (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
                        (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 8),
                        (Ipv6Addr::new(0x0100, 0, 0, 0, 0, 0, 0, 0), 8),
                        (Ipv6Addr::new(0x0200, 0, 0, 0, 0, 0, 0, 0), 7),
                        (Ipv6Addr::new(0x0400, 0, 0, 0, 0, 0, 0, 0), 6),
                        (Ipv6Addr::new(0x0800, 0, 0, 0, 0, 0, 0, 0), 5),
                        (Ipv6Addr::new(0x1000, 0, 0, 0, 0, 0, 0, 0), 4),
                        (Ipv6Addr::new(0x4000, 0, 0, 0, 0, 0, 0, 0), 2),
                        (Ipv6Addr::new(0x6000, 0, 0, 0, 0, 0, 0, 0), 3),
                        (Ipv6Addr::new(0x8000, 0, 0, 0, 0, 0, 0, 0), 3),
                        (Ipv6Addr::new(0xa000, 0, 0, 0, 0, 0, 0, 0), 3),
                        (Ipv6Addr::new(0xc000, 0, 0, 0, 0, 0, 0, 0), 3),
                        (Ipv6Addr::new(0xe000, 0, 0, 0, 0, 0, 0, 0), 4),
                        (Ipv6Addr::new(0xf000, 0, 0, 0, 0, 0, 0, 0), 5),
                        (Ipv6Addr::new(0xf800, 0, 0, 0, 0, 0, 0, 0), 6),
                        (Ipv6Addr::new(0xfe00, 0, 0, 0, 0, 0, 0, 0), 9),
                    ],
                )
        }
    }
}

fn checked_resolved_addrs(host: &str, port: u16, addrs: Vec<SocketAddr>) -> Result<SocketAddr> {
    if addrs.is_empty() {
        bail!("DNS resolution returned no addresses for {host}");
    }
    for addr in &addrs {
        if is_blocked_ip(addr.ip()) {
            bail!(
                "SSRF egress blocked for special-use IP {} ({host})",
                addr.ip()
            );
        }
    }
    Ok(SocketAddr::new(addrs[0].ip(), port))
}

/// Resolves every host answer and returns one of those checked addresses for a pinned connection.
pub async fn resolve_and_validate_egress(host: &str, port: u16) -> Result<SocketAddr> {
    if is_restricted_port(port) {
        bail!("SSRF egress blocked for restricted destination port {port}");
    }
    if is_restricted_hostname(host) {
        bail!("SSRF egress blocked for internal hostname: {host}");
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return checked_resolved_addrs(host, port, vec![SocketAddr::new(ip, port)]);
    }
    let addrs: Vec<SocketAddr> = lookup_host((host, port))
        .await
        .with_context(|| format!("DNS resolution failed for {host}"))?
        .collect();
    checked_resolved_addrs(host, port, addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_special_use_addresses_and_service_ports() {
        for ip in ["127.0.0.1", "10.0.0.1", "169.254.169.254", "::1", "fc00::1"] {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        for port in [22, 25, 5900, 8000, 8899, 2375, 3306, 5432, 6379, 27017] {
            assert!(is_restricted_port(port), "{port}");
        }
        assert!(!is_restricted_port(443));
    }

    #[test]
    fn checks_all_synthetic_dns_answers_before_pinning_one() {
        let unsafe_answers = vec![
            "8.8.8.8:443".parse().unwrap(),
            "169.254.169.254:443".parse().unwrap(),
        ];
        assert!(checked_resolved_addrs("jobs.example", 443, unsafe_answers).is_err());
        let public_answers = vec![
            "8.8.8.8:443".parse().unwrap(),
            "1.1.1.1:443".parse().unwrap(),
        ];
        assert_eq!(
            checked_resolved_addrs("jobs.example", 443, public_answers).unwrap(),
            "8.8.8.8:443".parse().unwrap()
        );
    }
}
