use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tracing::{info, warn};
use url::Url;

static JOB_EGRESS_ALLOWLIST: OnceLock<RwLock<Option<HashSet<String>>>> = OnceLock::new();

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

fn is_restricted_port(port: u16) -> bool {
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

/// Returns true for non-public and special-use IP ranges denied by the Python proxy.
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

/// Resolves every host answer and returns one of those checked addresses for the pinned connection.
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

fn parse_target_url(target: &str) -> Result<Url> {
    let url = Url::parse(target).context("invalid application URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!(
            "Unsupported or dangerous URL scheme '{}': only http and https are allowed",
            url.scheme()
        );
    }
    let authority = target
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default())
        .unwrap_or_default();
    if !url.username().is_empty() || url.password().is_some() || authority.contains('@') {
        bail!("Application URL userinfo is not allowed");
    }
    if url.host_str().is_none() {
        bail!("Application URL has no hostname");
    }
    Ok(url)
}

/// Checks URL syntax and all DNS answers before navigation; CONNECT repeats the policy at connect time.
pub async fn validate_target_url(target: &str) -> Result<()> {
    let url = parse_target_url(target)?;
    let host = url.host_str().context("application URL has no hostname")?;
    let port = url
        .port_or_known_default()
        .context("application URL has no destination port")?;
    resolve_and_validate_egress(host, port).await?;
    Ok(())
}

/// The proxy supports CONNECT only, so Chromium navigation must use HTTPS rather than plain HTTP.
pub async fn validate_browser_url(target: &str) -> Result<()> {
    let url = parse_target_url(target)?;
    if url.scheme() != "https" {
        bail!("Plain HTTP forwarding is disabled; browser navigation requires HTTPS");
    }
    validate_target_url(target).await
}

fn job_egress_allowlist() -> &'static RwLock<Option<HashSet<String>>> {
    JOB_EGRESS_ALLOWLIST.get_or_init(|| RwLock::new(None))
}

/// Restricts proxy CONNECT requests to the current job and its tenant-bound ATS redirects.
pub fn set_job_egress_allowlist(job_url: &str, adapter: &str) -> Result<()> {
    let url = parse_target_url(job_url)?;
    if url.scheme() != "https" {
        bail!("job egress allowlist requires HTTPS");
    }
    let host = url
        .host_str()
        .context("job URL has no hostname")?
        .to_ascii_lowercase();
    let port = url.port_or_known_default().context("job URL has no port")?;
    let mut allowlist = HashSet::from([format!("{host}:{port}")]);
    let redirect_hosts: &[&str] = match adapter {
        "greenhouse" => &["boards.greenhouse.io", "job-boards.greenhouse.io"],
        "lever" => &["jobs.lever.co", "jobs.eu.lever.co"],
        "ashby" => &["jobs.ashbyhq.com"],
        _ => &[],
    };
    allowlist.extend(redirect_hosts.iter().map(|host| format!("{host}:443")));
    *job_egress_allowlist().write().unwrap() = Some(allowlist);
    Ok(())
}

pub fn clear_job_egress_allowlist() {
    *job_egress_allowlist().write().unwrap() = None;
}

fn job_destination_allowed(host: &str, port: u16) -> bool {
    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    job_egress_allowlist()
        .read()
        .unwrap()
        .as_ref()
        .is_some_and(|allowlist| allowlist.contains(&format!("{host}:{port}")))
}

pub fn configured_proxy_port() -> u16 {
    std::env::var("PROXY_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8899)
}

/// Fails closed unless the local policy-enforcing proxy is accepting connections.
pub async fn ensure_proxy_listening(port: u16) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(2),
        TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))),
    )
    .await
    .context("timed out waiting for outbound security proxy")??;
    Ok(())
}

/// Synchronous pre-launch check that the local policy-enforcing proxy is accepting connections.
pub fn ensure_proxy_listening_sync(port: u16) -> Result<()> {
    std::net::TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    )
    .context("outbound security proxy is not listening")?;
    Ok(())
}

pub async fn bind_outbound_security_proxy(port: u16) -> Result<TcpListener> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    info!(port, "Outbound SSRF security proxy listening on 127.0.0.1");
    Ok(listener)
}

pub async fn serve_outbound_security_proxy(listener: TcpListener) -> Result<()> {
    loop {
        let (stream, _peer) = listener.accept().await?;
        tokio::spawn(async move {
            if let Err(e) = handle_proxy_conn(stream).await {
                warn!(error = %e, "Proxy connection denied/closed");
            }
        });
    }
}

pub async fn run_outbound_security_proxy(port: u16) -> Result<()> {
    serve_outbound_security_proxy(bind_outbound_security_proxy(port).await?).await
}

/// Plain HTTP forwarding is disabled; only CONNECT tunnels are supported for HTTPS egress.
async fn handle_proxy_conn(mut client: TcpStream) -> Result<()> {
    let mut reader = BufReader::new(&mut client);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).await? == 0 {
        return Ok(());
    }
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }

    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_proxy_error(&mut client, 400, "Bad Request: malformed proxy request").await;
    }
    let method = parts[0];
    let target = parts[1];

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port_str) = target.rsplit_once(':').unwrap_or((target, "443"));
        let port: u16 = match port_str.parse() {
            Ok(port) => port,
            Err(_) => {
                return write_proxy_error(&mut client, 400, "Bad Request: invalid CONNECT port")
                    .await;
            }
        };
        if !job_destination_allowed(host, port) {
            return write_proxy_error(
                &mut client,
                403,
                "Destination is not allowed for the current job",
            )
            .await;
        }
        match resolve_and_validate_egress(host, port).await {
            Ok(addr) => {
                let mut upstream = TcpStream::connect(addr).await?;
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await?;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            }
            Err(e) => {
                write_proxy_error(&mut client, 403, &format!("Direct egress denied: {e}")).await?;
            }
        }
    } else {
        write_proxy_error(
            &mut client,
            405,
            "Plain HTTP forwarding is disabled; this proxy accepts CONNECT tunnels only",
        )
        .await?;
    }
    Ok(())
}

async fn write_proxy_error(client: &mut TcpStream, status: u16, message: &str) -> Result<()> {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
        message.len()
    );
    client.write_all(response.as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    static EGRESS_ALLOWLIST_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn proxy_returns_403_for_connect_outside_the_job_allowlist() {
        let _guard = EGRESS_ALLOWLIST_TEST_LOCK.lock().await;
        set_job_egress_allowlist("https://jobs.example/acme/role", "generic").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_proxy_conn(stream).await.unwrap();
        });
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"CONNECT other.example:443 HTTP/1.1\r\nHost: other.example:443\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut client, &mut response)
            .await
            .unwrap();
        assert!(response.starts_with(b"HTTP/1.1 403 Forbidden"));
        server.await.unwrap();
        clear_job_egress_allowlist();
    }

    #[test]
    fn blocks_special_use_and_private_ranges() {
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "169.254.169.254",
            "100.64.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "203.0.113.1",
            "240.0.0.1",
            "::1",
            "fc00::1",
            "64:ff9b::808:808",
            "64:ff9b:1::1",
            "100::1",
            "2001:db8::1",
            "2001::1",
            "2002::1",
            "3fff::1",
            "fd00:ec2::254",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "::ffff:8.8.8.8",
            "2001:4860:4860::8888",
        ] {
            assert!(!is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn proxy_allowlist_is_scoped_to_the_current_job_origin_and_port() {
        let _guard = EGRESS_ALLOWLIST_TEST_LOCK.lock().await;
        assert!(set_job_egress_allowlist("https://jobs.example:8443/acme/role", "generic").is_ok());
        assert!(job_destination_allowed("jobs.example", 8443));
        assert!(!job_destination_allowed("jobs.example", 443));
        assert!(!job_destination_allowed("other.example", 8443));
        assert!(
            set_job_egress_allowlist("https://boards.greenhouse.io/acme/jobs/1", "greenhouse")
                .is_ok()
        );
        assert!(job_destination_allowed("job-boards.greenhouse.io", 443));
        assert!(!job_destination_allowed("jobs.lever.co", 443));
        clear_job_egress_allowlist();
        assert!(!job_destination_allowed("jobs.example", 8443));
    }

    #[test]
    fn restricts_internal_service_ports() {
        for port in [
            22, 25, 5900, 5901, 6080, 8000, 8899, 9222, 2375, 2376, 3306, 5432, 6379, 27017,
        ] {
            assert!(is_restricted_port(port), "{port}");
        }
        for port in [80, 443, 8080, 8443] {
            assert!(!is_restricted_port(port), "{port}");
        }
    }

    #[test]
    fn checks_all_dns_answers_before_pinning_one_address() {
        let fake_resolver_answers = vec![
            "8.8.8.8:443".parse().unwrap(),
            "169.254.169.254:443".parse().unwrap(),
        ];
        assert!(checked_resolved_addrs("jobs.example", 443, fake_resolver_answers).is_err());

        let fake_public_answers =
            vec!["8.8.8.8:80".parse().unwrap(), "1.1.1.1:80".parse().unwrap()];
        assert_eq!(
            checked_resolved_addrs("jobs.example", 443, fake_public_answers).unwrap(),
            "8.8.8.8:443".parse().unwrap()
        );
    }

    #[tokio::test]
    async fn rejects_dangerous_urls_userinfo_destinations_and_ports() {
        for target in [
            "file:///etc/passwd",
            "data:text/plain,hello",
            "chrome://settings",
            "about:blank",
            "javascript:alert(1)",
            "ftp://example.com/",
            "blob:https://example.com/id",
            "https://user:password@example.com/",
            "https://@example.com/",
            "https://127.0.0.1/",
            "https://[::ffff:169.254.169.254]/",
            "https://example.test:8899/",
        ] {
            assert!(validate_target_url(target).await.is_err(), "{target}");
        }
        assert!(validate_browser_url("http://8.8.8.8/").await.is_err());
        assert!(validate_browser_url("https://8.8.8.8/").await.is_ok());
        assert!(resolve_and_validate_egress("localhost", 443).await.is_err());
        assert!(resolve_and_validate_egress("example.test", 22)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn plain_http_forwarding_is_rejected_with_an_explicit_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_proxy_conn(stream).await.unwrap();
        });
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut client, &mut response)
            .await
            .unwrap();
        assert!(response.starts_with(b"HTTP/1.1 405 Method Not Allowed"));
        assert!(response
            .windows(b"Plain HTTP forwarding is disabled".len())
            .any(|window| window == b"Plain HTTP forwarding is disabled"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn worker_startup_requires_a_listening_proxy() {
        assert!(ensure_proxy_listening(0).await.is_err());
        assert!(super::ensure_proxy_listening_sync(0).is_err());

        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = occupied.local_addr().unwrap().port();
        assert!(ensure_proxy_listening(port).await.is_ok());
        assert!(super::ensure_proxy_listening_sync(port).is_ok());
        assert!(bind_outbound_security_proxy(port).await.is_err());
        drop(occupied);
        assert!(super::ensure_proxy_listening_sync(port).is_err());
    }
}
