use anyhow::{bail, Result};
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use ipnet::IpNet;
use job_applier_core::utils::get_secret;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};

pub const MAX_VIEWER_WS_LIFETIME_SECS: u64 = 300;

#[derive(Debug, Clone)]
pub struct EdgeAuthConfig {
    pub cf_access_enabled: bool,
    pub cf_access_aud: String,
    pub cf_access_team_domain: String,
    pub cf_access_allowed_identities: HashSet<String>,
    pub public_origin: String,
    pub allowed_origins: HashSet<String>,
    pub allowed_hosts: HashSet<String>,
    pub trusted_proxies: Vec<IpNet>,
    pub local_gateway_viewer_token: String,
}

fn cf_access_enabled(enabled: &str, runtime_mode: &str) -> bool {
    if enabled.trim().is_empty() {
        runtime_mode.trim().eq_ignore_ascii_case("service")
    } else {
        matches!(
            enabled.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    }
}

fn validate_service_access(enabled: &str, runtime_mode: &str, allow_insecure: &str) -> Result<()> {
    let insecure_override = matches!(
        allow_insecure.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    );
    if runtime_mode.trim().eq_ignore_ascii_case("service")
        && !enabled.trim().is_empty()
        && !cf_access_enabled(enabled, runtime_mode)
    {
        if insecure_override {
            tracing::error!("BREAK GLASS: Cloudflare Access is DISABLED in service mode by JOB_APPLIER_ALLOW_INSECURE_NO_ACCESS");
        } else {
            bail!("Cloudflare Access cannot be disabled in service mode without JOB_APPLIER_ALLOW_INSECURE_NO_ACCESS=true");
        }
    }
    Ok(())
}

fn host_header_allowed(headers: &HeaderMap, config: &EdgeAuthConfig) -> bool {
    headers
        .get("host")
        .is_none_or(|host| host.to_str().is_ok_and(|host| config.host_allowed(host)))
}

pub fn normalize_team_domain(domain: &str) -> String {
    let clean = domain
        .trim()
        .to_lowercase()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_matches('/')
        .to_string();
    if clean.is_empty() {
        return String::new();
    }
    if clean.ends_with(".cloudflareaccess.com") {
        format!("https://{clean}")
    } else {
        format!("https://{clean}.cloudflareaccess.com")
    }
}

impl EdgeAuthConfig {
    pub fn from_env() -> Self {
        let runtime_mode = std::env::var("JOB_APPLIER_RUNTIME_MODE").unwrap_or_default();
        let enabled = get_secret("CF_ACCESS_ENABLED", "");
        let cf_access_enabled = cf_access_enabled(&enabled, &runtime_mode);

        let cf_access_aud = get_secret("CF_ACCESS_AUD", "");
        let cf_access_team_domain = normalize_team_domain(&get_secret("CF_ACCESS_TEAM_DOMAIN", ""));
        let cf_access_allowed_identities = get_secret("CF_ACCESS_ALLOWED_IDENTITIES", "")
            .split([';', ','])
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let public_origin = std::env::var("PUBLIC_ORIGIN")
            .unwrap_or_else(|_| "https://jobs.archnet.lol".to_string());
        let allowed_origins = std::env::var("ALLOWED_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(|origin| origin.trim().trim_end_matches('/').to_lowercase())
            .filter(|origin| !origin.is_empty())
            .collect();

        let allowed_hosts: HashSet<String> = std::env::var("ALLOWED_HOSTS")
            .unwrap_or_else(|_| {
                "jobs.archnet.lol,jobs.aslan.net,aslan.archnet.lol,localhost,127.0.0.1,web,gateway"
                    .to_string()
            })
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let trusted_proxies = vec![
            "127.0.0.0/8".parse().unwrap(),
            "::1/128".parse().unwrap(),
            "172.16.0.0/12".parse().unwrap(),
            "10.0.0.0/8".parse().unwrap(),
        ];

        Self {
            cf_access_enabled,
            cf_access_aud,
            cf_access_team_domain,
            cf_access_allowed_identities,
            public_origin,
            allowed_origins,
            allowed_hosts,
            trusted_proxies,
            local_gateway_viewer_token: get_secret("LOCAL_GATEWAY_VIEWER_TOKEN", ""),
        }
    }

    pub fn is_trusted_proxy(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|net| net.contains(&ip))
    }

    pub fn validate(&self) -> Result<()> {
        validate_service_access(
            &get_secret("CF_ACCESS_ENABLED", ""),
            &std::env::var("JOB_APPLIER_RUNTIME_MODE").unwrap_or_default(),
            &get_secret("JOB_APPLIER_ALLOW_INSECURE_NO_ACCESS", ""),
        )?;
        if !self.cf_access_enabled {
            return Ok(());
        }
        if self.cf_access_aud.trim().is_empty()
            || self.cf_access_team_domain.trim().is_empty()
            || self.cf_access_allowed_identities.is_empty()
            || self
                .cf_access_allowed_identities
                .iter()
                .any(|identity| identity.contains('*') || identity.starts_with('@'))
        {
            bail!(
                "Cloudflare Access requires a team domain, audience, and exact identity allowlist"
            );
        }
        Ok(())
    }

    pub fn host_allowed(&self, host_header: &str) -> bool {
        let host = host_header
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        self.allowed_hosts.contains(&host)
    }

    pub fn origin_allowed(&self, origin: &str) -> bool {
        let origin = origin.trim_end_matches('/').to_lowercase();
        if origin == self.public_origin.trim_end_matches('/').to_lowercase()
            || self.allowed_origins.contains(&origin)
            || [
                "http://127.0.0.1:8000",
                "http://localhost:8000",
                "http://127.0.0.1:8001",
                "http://localhost:8001",
                "http://127.0.0.1:8089",
                "http://localhost:8089",
                "http://localhost:3000",
                "http://testserver",
            ]
            .contains(&origin.as_str())
        {
            return true;
        }
        self.allowed_hosts.iter().any(|host| {
            !["localhost", "127.0.0.1", "web", "gateway", "testserver"].contains(&host.as_str())
                && !host.contains(':')
                && origin == format!("https://{host}")
        })
    }
}

#[derive(Clone, Copy)]
pub struct SessionExpiry(pub u64);

#[derive(Debug, Deserialize, Serialize)]
pub struct CfAccessClaims {
    pub email: Option<String>,
    pub sub: Option<String>,
    pub iss: String,
    pub aud: Value,
    pub exp: usize,
    pub iat: Option<usize>,
    pub nbf: Option<usize>,
}

struct JwksKeys {
    keys: HashMap<String, DecodingKey>,
    fetched_at: Instant,
    last_refresh: Instant,
}

#[derive(Clone)]
pub struct JwksCache {
    keys: Arc<RwLock<JwksKeys>>,
    refresh_lock: Arc<Mutex<()>>,
    http: reqwest::Client,
}

impl Default for JwksCache {
    fn default() -> Self {
        Self::new()
    }
}

impl JwksCache {
    pub fn new() -> Self {
        Self::with_keys(HashMap::new(), false)
    }

    fn with_keys(keys: HashMap<String, DecodingKey>, loaded: bool) -> Self {
        let now = Instant::now();
        Self {
            keys: Arc::new(RwLock::new(JwksKeys {
                keys,
                fetched_at: if loaded {
                    now
                } else {
                    now - Duration::from_secs(3600)
                },
                last_refresh: now - Duration::from_secs(3600),
            })),
            refresh_lock: Arc::new(Mutex::new(())),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .expect("jwks http client"),
        }
    }

    fn parse_keys(payload: &Value) -> Result<HashMap<String, DecodingKey>> {
        let mut new_map = HashMap::new();
        if let Some(arr) = payload.get("keys").and_then(Value::as_array) {
            for key in arr {
                let key_kid = key.get("kid").and_then(Value::as_str).unwrap_or("");
                let n = key.get("n").and_then(Value::as_str).unwrap_or("");
                let e = key.get("e").and_then(Value::as_str).unwrap_or("");
                if key.get("kty").and_then(Value::as_str) == Some("RSA")
                    && key.get("alg").and_then(Value::as_str) == Some("RS256")
                    && !key_kid.is_empty()
                    && !n.is_empty()
                    && !e.is_empty()
                {
                    if let Ok(decoding_key) = DecodingKey::from_rsa_components(n, e) {
                        new_map.insert(key_kid.to_string(), decoding_key);
                    }
                }
            }
        }
        if new_map.is_empty() {
            bail!("JWKS response contained no valid RSA keys");
        }
        Ok(new_map)
    }

    #[cfg(feature = "test-jwks")]
    fn from_test_file(path: &std::path::Path) -> Result<Self> {
        let payload: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        Ok(Self::with_keys(Self::parse_keys(&payload)?, true))
    }

    pub async fn get_key(&self, certs_url: &str, kid: &str) -> Result<DecodingKey> {
        {
            let guard = self.keys.read().await;
            if guard.fetched_at.elapsed() < Duration::from_secs(3600) {
                if let Some(key) = guard.keys.get(kid) {
                    return Ok(key.clone());
                }
            }
        }

        let _refresh = self.refresh_lock.lock().await;
        {
            let guard = self.keys.read().await;
            if guard.fetched_at.elapsed() < Duration::from_secs(3600) {
                if let Some(key) = guard.keys.get(kid) {
                    return Ok(key.clone());
                }
            }
            if guard.last_refresh.elapsed() < Duration::from_secs(60) {
                bail!("JWKS refresh rate limited");
            }
        }
        self.keys.write().await.last_refresh = Instant::now();

        let resp = self.http.get(certs_url).send().await?;
        let payload: Value = resp.error_for_status()?.json().await?;
        let new_map = Self::parse_keys(&payload)?;
        let found = new_map.get(kid).cloned();
        let mut guard = self.keys.write().await;
        guard.keys = new_map;
        guard.fetched_at = Instant::now();
        found.ok_or_else(|| anyhow::anyhow!("JWKS key id '{kid}' not found"))
    }
}

#[derive(Clone)]
pub struct EdgeAuthState {
    pub config: Arc<EdgeAuthConfig>,
    pub jwks: JwksCache,
}

impl EdgeAuthState {
    pub fn from_env() -> Self {
        #[cfg(feature = "test-jwks")]
        let jwks = match std::env::var_os("JOB_APPLIER_TEST_JWKS_FILE") {
            Some(path) => JwksCache::from_test_file(std::path::Path::new(&path))
                .expect("JOB_APPLIER_TEST_JWKS_FILE must contain a valid JWKS"),
            None => JwksCache::new(),
        };
        #[cfg(not(feature = "test-jwks"))]
        let jwks = JwksCache::new();
        Self {
            config: Arc::new(EdgeAuthConfig::from_env()),
            jwks,
        }
    }

    pub async fn verify_cf_jwt(&self, token: &str) -> Result<(String, u64, u64)> {
        let header = decode_header(token)?;
        if header.alg != Algorithm::RS256 {
            bail!("Unsupported JWT alg: {:?}", header.alg);
        }
        let kid = header
            .kid
            .ok_or_else(|| anyhow::anyhow!("JWT missing kid header"))?;
        let certs_url = format!("{}/cdn-cgi/access/certs", self.config.cf_access_team_domain);
        let key = self.jwks.get_key(&certs_url, &kid).await?;

        self.config.validate()?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.config.cf_access_team_domain]);
        validation.set_audience(&[&self.config.cf_access_aud]);
        validation.required_spec_claims = ["exp", "iss", "aud"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        validation.leeway = 60;
        validation.validate_nbf = true;

        let token_data = decode::<CfAccessClaims>(token, &key, &validation)?;
        let claims = token_data.claims;
        let audience_matches = match &claims.aud {
            Value::String(audience) => audience == &self.config.cf_access_aud,
            Value::Array(audiences) => audiences
                .iter()
                .any(|audience| audience.as_str() == Some(self.config.cf_access_aud.as_str())),
            _ => false,
        };
        if !audience_matches {
            bail!("JWT audience missing or does not match");
        }
        let now = chrono::Utc::now().timestamp().max(0) as usize;
        if claims.exp <= now {
            bail!("JWT has expired");
        }
        if claims.nbf.is_some_and(|nbf| nbf > now.saturating_add(60))
            || claims.iat.is_some_and(|iat| iat > now.saturating_add(60))
        {
            bail!("JWT nbf or iat is too far in the future");
        }
        let email = claims
            .email
            .or(claims.sub)
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if email.is_empty() || !self.config.cf_access_allowed_identities.contains(&email) {
            bail!("Identity '{email}' not in allowlist");
        }

        let ttl = claims.exp.saturating_sub(now) as u64;
        Ok((
            email,
            ttl.min(MAX_VIEWER_WS_LIFETIME_SECS),
            claims.exp as u64,
        ))
    }
}

pub fn extract_cf_jwt(headers: &HeaderMap) -> Option<String> {
    if let Some(val) = headers
        .get("cf-access-jwt-assertion")
        .and_then(|v| v.to_str().ok())
    {
        if !val.trim().is_empty() {
            return Some(val.trim().to_string());
        }
    }
    if let Some(cookie) = headers.get("cookie").and_then(|v| v.to_str().ok()) {
        for part in cookie.split(';') {
            let trimmed = part.trim();
            if let Some(val) = trimmed.strip_prefix("CF_Authorization=") {
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn csrf_origin_allowed(headers: &HeaderMap, config: &EdgeAuthConfig) -> bool {
    if let Some(origin) = headers.get("origin") {
        return origin
            .to_str()
            .ok()
            .is_some_and(|origin| config.origin_allowed(origin));
    }
    if let Some(referer) = headers.get("referer") {
        return referer
            .to_str()
            .ok()
            .and_then(|referer| url::Url::parse(referer).ok())
            .is_some_and(|url| config.origin_allowed(&url.origin().ascii_serialization()));
    }
    let has_access_cookie = headers
        .get("cookie")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|cookie| {
            cookie
                .split(';')
                .any(|part| part.trim().starts_with("CF_Authorization="))
        });
    !config.cf_access_enabled && !has_access_cookie
}

pub async fn edge_auth_middleware(
    State(auth): State<EdgeAuthState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());

    // Match Python's hidden 404 for clients outside the container loopback.
    if path == "/api/health/internal" {
        if peer_ip.is_some_and(|ip| ip.is_loopback()) {
            return next.run(req).await;
        }
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Internal health endpoint is not publicly reachable"})),
        )
            .into_response();
    }

    // Match Python's optional Host behavior, but reject malformed non-ASCII values.
    if !host_header_allowed(req.headers(), &auth.config) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Disallowed Host header"})),
        )
            .into_response();
    }

    // Cloudflare Access JWT enforcement when enabled
    if auth.config.cf_access_enabled {
        let Some(token) = extract_cf_jwt(req.headers()) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Missing Cloudflare Access JWT"})),
            )
                .into_response();
        };
        match auth.verify_cf_jwt(&token).await {
            Ok((_, _, expires_at)) => {
                req.extensions_mut().insert(SessionExpiry(expires_at));
            }
            Err(error) => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"detail": format!("Access JWT rejected: {error}")})),
                )
                    .into_response();
            }
        }
    }

    // CSRF Origin verification follows authentication, matching the Access middleware contract.
    if matches!(
        method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && !csrf_origin_allowed(req.headers(), &auth.config)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "CSRF origin mismatch"})),
        )
            .into_response();
    }

    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const TEST_PRIVATE_KEY: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAsjvhtO7zI5Nl2XJU1GFepU087xdbFW7+MZzb/QEPaku5CMO+\nVWQLsAUX+B5fOGHHrQIWwnc2CG0mIqO2SuYp4b8yFfl9dsFCjkgJKDtCh+fzp0cy\nByH32Bx7mTTQhVwW4oiaXe+VrLftF6MZ8HAOpzYF83HEVqRlE2Ie8aDzVVzTR2qo\n19dOmdglYJI+wgKIFpNDGIQMSCXenvdVFha2X2V3c00ZnkFu4q0Luo9OOUhPTSnn\nodpBEdNNquGTD6sMbJljjrX+XCh/JYxzKBML31NnUvkRVT3wfusqKa777oYsey9q\nAOflow8buE8cVXp7Dn7ZxeAZ3urLikyoFdEYqQIDAQABAoIBADqmlelyUDQ+xt89\nTkjtGbYPqqOK7gApnCA7W/DvrmDuNh96OmHjIC12H6MYa4EkPA7khxTLIc64DDqN\n4OjYwKN2xUaR6QVxJzOm5MyGY6hRXc6IESBjvykwhkOuK4gW+7jj9tg+hORnSe/j\nTh/e4BOKJX8sys0wH8q3GTOuISTPbxDD33gHHz58k6C91hZo16m4MjFkj3lPH8LH\nxwbP+9fbKTm1eni/OGp7sIfVETz92HxlQYa1oQE/J4zO6ZAW8lWJ3lEVuNtYmcom\neeu7VQ2svSAkhyhEJq7pMSwQ29PqPJmhGF2en+SxQKmPpumJ8Ods3K5GsGlavh+A\nxHkc5XkCgYEA9U04MGJvwWEOnRo3kUiH9qJYjSBgrwjcUcFRgfxC9V/Y9EvC6oFu\nycezCC9GXVxXl2F1DZgIwc+MYlxqelCC9AvgOfhcjN1lKECF+jq3MlFgw1k9Asnm\nwoSSs/5oSKs7uYyN7uu44bPTmBVU84zHmvV9QY2Ju8irGW4etwXyuMMCgYEAugHa\nuINhh7HebFDgu8+r7M2RlJgey7E2r+ilNaq0+kmPxpevK6TKp3WSQNll2EQ/o9U6\nCkHDKS/mSJXrnQs3i6611yWgVbqrEATDkbXcbBKLT1QAlPTy9Q7V6I/2Mg4D3FID\nuK6ugr5iLB4MFAUoOOWV+Z2+M+wYPokd3oWJciMCgYEAyyvHE0Qkve1uli6lwZ5q\nhpuWbmVXzwGuwcQ1h0zyBJv7bPPnICZOJbBSl7/YLvGR1t8wfS7kaepGox1aT66p\nmArSEBGmTkH9S+aNUWEaZQHD/GjIQKwLhicZ/x0DMNUqpZdF45K30bEI21knwIVk\nufMEaKwbXT5qgKiVpg+2JtMCgYEAk5M9EP9Ltfks2wsgAmI1qV8/jYFTjZBALziJ\nOxcBF0Kdy5Y06I+KKWpiawkQgJFFXJqjvdeHG3phXl1z3dk0bKJkqxmzJ9E+PytI\nbqa3Bxd/Z6TiAUyGJl9q32S4k+YCsh5vzWrqEdky0oXUV13wF5QvdSft7Av5AESR\naibQcbkCgYBTeB8rdvqH27nPUS88Z4FV/1v26k03RIdHZjf3BL/KbfP/Yf8RGmCa\nrD6oeQ9mTblriVECCNYisc8JdTLoeiKIOt2TcM2bGaNj1NX/Hj5A8nGCXAqhuBOH\nWLbpQkxH/1Q7ddp0Z8k5bv5ZIFvjXsEM29mspqIFRcmWgVn1GfrAzg==\n-----END RSA PRIVATE KEY-----\n";
    const TEST_PUBLIC_KEY: &str = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAsjvhtO7zI5Nl2XJU1GFepU087xdbFW7+MZzb/QEPaku5CMO+VWQLsAUX+B5fOGHHrQIWwnc2CG0mIqO2SuYp4b8yFfl9dsFCjkgJKDtCh+fzp0cyByH32Bx7mTTQhVwW4oiaXe+VrLftF6MZ8HAOpzYF83HEVqRlE2Ie8aDzVVzTR2qo19dOmdglYJI+wgKIFpNDGIQMSCXenvdVFha2X2V3c00ZnkFu4q0Luo9OOUhPTSnnodpBEdNNquGTD6sMbJljjrX+XCh/JYxzKBML31NnUvkRVT3wfusqKa777oYsey9qAOflow8buE8cVXp7Dn7ZxeAZ3urLikyoFdEYqQIDAQAB\n-----END PUBLIC KEY-----\n";

    async fn test_auth_state() -> EdgeAuthState {
        let cache = JwksCache::new();
        let key = DecodingKey::from_rsa_pem(TEST_PUBLIC_KEY.as_bytes()).unwrap();
        {
            let mut keys = cache.keys.write().await;
            keys.keys.insert("test-key".into(), key);
            keys.fetched_at = Instant::now();
        }
        EdgeAuthState {
            config: Arc::new(EdgeAuthConfig {
                cf_access_enabled: true,
                cf_access_aud: "test-audience".into(),
                cf_access_team_domain: "https://team.cloudflareaccess.com".into(),
                cf_access_allowed_identities: ["user@example.test".into()].into(),
                public_origin: "https://jobs.example.test".into(),
                allowed_origins: HashSet::new(),
                allowed_hosts: HashSet::new(),
                trusted_proxies: Vec::new(),
                local_gateway_viewer_token: String::new(),
            }),
            jwks: cache,
        }
    }

    fn jwt(claims: &Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("test-key".into());
        encode(
            &header,
            claims,
            &EncodingKey::from_rsa_pem(TEST_PRIVATE_KEY.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    fn valid_claims() -> Value {
        json!({
            "iss": "https://team.cloudflareaccess.com",
            "aud": "test-audience",
            "exp": chrono::Utc::now().timestamp() as usize + 300,
            "email": "USER@example.test"
        })
    }

    async fn mock_jwks(body: &'static str, requests: Arc<AtomicUsize>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            requests.fetch_add(1, Ordering::SeqCst);
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        format!("http://{address}/jwks")
    }

    fn headers(name: &str, value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            name.parse::<axum::http::HeaderName>().unwrap(),
            value.parse().unwrap(),
        );
        headers
    }

    #[test]
    fn viewer_origins_match_configured_hosts_and_local_apps() {
        let config = EdgeAuthConfig {
            cf_access_enabled: false,
            cf_access_aud: String::new(),
            cf_access_team_domain: String::new(),
            cf_access_allowed_identities: HashSet::new(),
            public_origin: "https://dev.example.test".into(),
            allowed_origins: [
                "http://127.0.0.1:8002".into(),
                "http://localhost:8002".into(),
                "http://127.0.0.1:8090".into(),
                "http://localhost:8090".into(),
            ]
            .into(),
            allowed_hosts: ["dev.example.test".into(), "testserver".into()].into(),
            trusted_proxies: Vec::new(),
            local_gateway_viewer_token: String::new(),
        };
        assert!(config.origin_allowed("https://dev.example.test/"));
        assert!(config.origin_allowed("http://localhost:8001"));
        for origin in [
            "http://127.0.0.1:8002",
            "http://localhost:8002",
            "http://127.0.0.1:8090",
            "http://localhost:8090",
        ] {
            assert!(config.origin_allowed(origin));
            assert!(csrf_origin_allowed(&headers("origin", origin), &config));
        }
        for origin in [
            "http://127.0.0.1:8003",
            "http://localhost:8091",
            "http://127.0.0.1:80020",
            "http://127.0.0.1:8002.evil.test",
        ] {
            assert!(!config.origin_allowed(origin));
        }
        assert!(!config.origin_allowed("https://evil.example.test"));
        assert!(!config.origin_allowed("https://dev.example.test.evil.test"));
        assert!(csrf_origin_allowed(
            &headers("origin", "https://dev.example.test"),
            &config
        ));
        assert!(csrf_origin_allowed(&HeaderMap::new(), &config));
        assert!(!csrf_origin_allowed(
            &headers("origin", "https://dev.example.test.evil.test"),
            &config
        ));
        let mut protected = config.clone();
        protected.cf_access_enabled = true;
        assert!(!csrf_origin_allowed(&HeaderMap::new(), &protected));
        assert!(csrf_origin_allowed(
            &headers("referer", "https://dev.example.test/path"),
            &protected
        ));
    }

    #[tokio::test]
    async fn only_internal_loopback_health_bypasses_access_jwt() {
        use axum::routing::get;
        use tower::ServiceExt;

        let state = EdgeAuthState {
            config: Arc::new(EdgeAuthConfig {
                cf_access_enabled: true,
                cf_access_aud: "audience".into(),
                cf_access_team_domain: "https://team.cloudflareaccess.com".into(),
                cf_access_allowed_identities: ["user@example.test".into()].into(),
                public_origin: "https://dev.example.test".into(),
                allowed_origins: HashSet::new(),
                allowed_hosts: HashSet::new(),
                trusted_proxies: Vec::new(),
                local_gateway_viewer_token: String::new(),
            }),
            jwks: JwksCache::new(),
        };
        let app = axum::Router::new()
            .route("/api/test", get(|| async { "ok" }))
            .route("/api/health/internal", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                state,
                edge_auth_middleware,
            ));
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/test")
                    .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/health/internal")
                    .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/health/internal")
                    .extension(ConnectInfo("192.0.2.1:1234".parse::<SocketAddr>().unwrap()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn host_header_rejects_non_ascii_and_disallowed_hosts() {
        let config = EdgeAuthConfig {
            cf_access_enabled: false,
            cf_access_aud: String::new(),
            cf_access_team_domain: String::new(),
            cf_access_allowed_identities: HashSet::new(),
            public_origin: String::new(),
            allowed_origins: HashSet::new(),
            allowed_hosts: ["jobs.example.test".into()].into(),
            trusted_proxies: Vec::new(),
            local_gateway_viewer_token: String::new(),
        };
        let mut headers = HeaderMap::new();
        assert!(host_header_allowed(&headers, &config));
        headers.insert("host", "evil.example.test".parse().unwrap());
        assert!(!host_header_allowed(&headers, &config));
        headers.insert(
            "host",
            axum::http::HeaderValue::from_bytes(b"bad\xff").unwrap(),
        );
        assert!(!host_header_allowed(&headers, &config));
    }

    #[test]
    fn access_configuration_defaults_on_in_service_mode() {
        assert!(cf_access_enabled("", "service"));
        assert!(!cf_access_enabled("false", "service"));
        assert!(!cf_access_enabled("", "development"));
    }

    #[test]
    fn service_mode_requires_access_unless_break_glass_is_explicit() {
        assert!(validate_service_access("", "service", "").is_ok());
        assert!(validate_service_access("false", "service", "").is_err());
        assert!(validate_service_access("false", "service", "true").is_ok());
        assert!(validate_service_access("false", "development", "").is_ok());
    }

    #[test]
    fn access_configuration_requires_complete_exact_allowlist() {
        let mut config = EdgeAuthConfig {
            cf_access_enabled: true,
            cf_access_aud: "audience".into(),
            cf_access_team_domain: "https://team.cloudflareaccess.com".into(),
            cf_access_allowed_identities: ["user@example.test".into()].into(),
            public_origin: "https://dev.example.test".into(),
            allowed_origins: HashSet::new(),
            allowed_hosts: HashSet::new(),
            trusted_proxies: Vec::new(),
            local_gateway_viewer_token: String::new(),
        };
        assert!(config.validate().is_ok());
        config.cf_access_allowed_identities.clear();
        assert!(config.validate().is_err());
        config
            .cf_access_allowed_identities
            .insert("*@example.test".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn csrf_mutations_require_an_exact_configured_origin_or_referer() {
        let config = EdgeAuthConfig {
            cf_access_enabled: false,
            cf_access_aud: String::new(),
            cf_access_team_domain: String::new(),
            cf_access_allowed_identities: HashSet::new(),
            public_origin: "https://dev.example.test".into(),
            allowed_origins: HashSet::new(),
            allowed_hosts: ["dev.example.test".into()].into(),
            trusted_proxies: Vec::new(),
            local_gateway_viewer_token: String::new(),
        };
        assert!(csrf_origin_allowed(
            &headers("origin", "https://dev.example.test"),
            &config
        ));
        assert!(!csrf_origin_allowed(
            &headers("origin", "https://dev.example.test.evil.test"),
            &config
        ));
        assert!(!csrf_origin_allowed(
            &headers("origin", "https://dev.example.test/path"),
            &config
        ));
        let mut both = headers("origin", "https://evil.example.test");
        both.insert("referer", "https://dev.example.test/form".parse().unwrap());
        assert!(!csrf_origin_allowed(&both, &config));
        assert!(csrf_origin_allowed(
            &headers("referer", "https://dev.example.test/form"),
            &config
        ));
        assert!(!csrf_origin_allowed(
            &headers("referer", "https://dev.example.test.evil.test/form"),
            &config
        ));
        assert!(csrf_origin_allowed(&HeaderMap::new(), &config));
        assert!(!csrf_origin_allowed(
            &headers("cookie", "CF_Authorization=session"),
            &config
        ));
    }

    #[cfg(feature = "test-jwks")]
    #[tokio::test]
    async fn test_jwks_file_preloads_keys_for_normal_jwt_verification() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            r#"{"keys":[{"kid":"test-key","kty":"RSA","alg":"RS256","n":"sjvhtO7zI5Nl2XJU1GFepU087xdbFW7-MZzb_QEPaku5CMO-VWQLsAUX-B5fOGHHrQIWwnc2CG0mIqO2SuYp4b8yFfl9dsFCjkgJKDtCh-fzp0cyByH32Bx7mTTQhVwW4oiaXe-VrLftF6MZ8HAOpzYF83HEVqRlE2Ie8aDzVVzTR2qo19dOmdglYJI-wgKIFpNDGIQMSCXenvdVFha2X2V3c00ZnkFu4q0Luo9OOUhPTSnnodpBEdNNquGTD6sMbJljjrX-XCh_JYxzKBML31NnUvkRVT3wfusqKa777oYsey9qAOflow8buE8cVXp7Dn7ZxeAZ3urLikyoFdEYqQ","e":"AQAB"}]}"#,
        )
        .unwrap();
        let mut state = test_auth_state().await;
        state.jwks = JwksCache::from_test_file(file.path()).unwrap();
        assert_eq!(
            state.verify_cf_jwt(&jwt(&valid_claims())).await.unwrap().0,
            "user@example.test"
        );
    }

    #[tokio::test]
    async fn jwt_requires_matching_audience_issuer_expiry_and_validity_window() {
        let state = test_auth_state().await;
        let now = chrono::Utc::now().timestamp().max(0) as usize;

        let mut accepted = valid_claims();
        accepted["aud"] = json!(["other-audience", "test-audience"]);
        accepted["nbf"] = json!(now + 30);
        assert_eq!(
            state.verify_cf_jwt(&jwt(&accepted)).await.unwrap().0,
            "user@example.test"
        );

        let mut rejected = Vec::new();
        let mut bad = valid_claims();
        bad["aud"] = json!("wrong-audience");
        rejected.push(bad);
        let mut bad = valid_claims();
        bad["aud"] = json!({"audience": "test-audience"});
        rejected.push(bad);
        let mut bad = valid_claims();
        bad["iss"] = json!("https://attacker.cloudflareaccess.com");
        rejected.push(bad);
        let mut bad = valid_claims();
        bad.as_object_mut().unwrap().remove("iss");
        rejected.push(bad);
        let mut bad = valid_claims();
        bad.as_object_mut().unwrap().remove("aud");
        rejected.push(bad);
        let mut bad = valid_claims();
        bad.as_object_mut().unwrap().remove("exp");
        rejected.push(bad);
        let mut bad = valid_claims();
        bad["exp"] = json!(now - 30);
        rejected.push(bad);
        let mut bad = valid_claims();
        bad["nbf"] = json!(now + 61);
        rejected.push(bad);
        let mut bad = valid_claims();
        bad["iat"] = json!(now + 61);
        rejected.push(bad);
        let mut bad = valid_claims();
        bad["email"] = json!("other@example.test");
        rejected.push(bad);

        for claims in rejected {
            assert!(state.verify_cf_jwt(&jwt(&claims)).await.is_err());
        }
    }

    #[tokio::test]
    async fn jwks_refresh_is_single_flight_and_rate_limited_for_unknown_kids() {
        let requests = Arc::new(AtomicUsize::new(0));
        let url = mock_jwks(
            r#"{"keys":[{"kid":"known","kty":"RSA","alg":"RS256","n":"sjvhtO7zI5Nl2XJU1GFepU087xdbFW7-MZzb_QEPaku5CMO-VWQLsAUX-B5fOGHHrQIWwnc2CG0mIqO2SuYp4b8yFfl9dsFCjkgJKDtCh-fzp0cyByH32Bx7mTTQhVwW4oiaXe-VrLftF6MZ8HAOpzYF83HEVqRlE2Ie8aDzVVzTR2qo19dOmdglYJI-wgKIFpNDGIQMSCXenvdVFha2X2V3c00ZnkFu4q0Luo9OOUhPTSnnodpBEdNNquGTD6sMbJljjrX-XCh_JYxzKBML31NnUvkRVT3wfusqKa777oYsey9qAOflow8buE8cVXp7Dn7ZxeAZ3urLikyoFdEYqQ","e":"AQAB"}]}"#,
            requests.clone(),
        )
        .await;
        let cache = JwksCache::new();
        let tasks = (0..8)
            .map(|_| {
                let cache = cache.clone();
                let url = url.clone();
                tokio::spawn(async move { cache.get_key(&url, "known").await.is_ok() })
            })
            .collect::<Vec<_>>();
        for task in tasks {
            assert!(task.await.unwrap());
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(cache.get_key(&url, "unknown").await.is_err());
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn invalid_jwks_does_not_replace_a_healthy_cached_keyset() {
        let cache = JwksCache::new();
        {
            let mut keys = cache.keys.write().await;
            keys.keys.insert(
                "healthy".into(),
                DecodingKey::from_rsa_pem(TEST_PUBLIC_KEY.as_bytes()).unwrap(),
            );
            keys.fetched_at = Instant::now() - Duration::from_secs(3_601);
            keys.last_refresh = Instant::now() - Duration::from_secs(3_601);
        }
        let requests = Arc::new(AtomicUsize::new(0));
        let url = mock_jwks(r#"{"keys":[]}"#, requests.clone()).await;
        assert!(cache.get_key(&url, "rotated").await.is_err());
        let keys = cache.keys.read().await;
        assert!(keys.keys.contains_key("healthy"));
        assert!(keys.fetched_at.elapsed() >= Duration::from_secs(3_601));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_normalize_team_domain() {
        assert_eq!(
            normalize_team_domain("aged-sunset-0292"),
            "https://aged-sunset-0292.cloudflareaccess.com"
        );
        assert_eq!(
            normalize_team_domain("https://myteam.cloudflareaccess.com/"),
            "https://myteam.cloudflareaccess.com"
        );
    }
}
