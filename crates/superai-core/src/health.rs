//! Health probe: bounded, redacted, protocol-aware, and opt-in (PRV-06/07).
//! Never persisted, never carries a secret; redirects are manual, cross-host auth stripping is real.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, RedactedString, Result};
use crate::failure::{HealthStatus, classify_health, should_strip_auth_for_redirect};
use crate::provider::{AuthStyle, ProbeDefinition, ProviderDefinition};
use crate::registry::now_iso8601;

/// Default probe timeout (bounded).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimum allowed timeout.
pub const MIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum allowed timeout.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum response body size the probe will accept (1 MiB).
pub const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// Maximum redirects followed before classifying as `RedirectLoop`.
pub const MAX_REDIRECTS: usize = 3;

/// Which endpoint a probe hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthProbeKind {
    /// `GET /health` or provider status endpoint.
    HttpStatus,
    /// `GET /models` / `/v1/models`.
    ModelList,
    /// Minimal authenticated request, only when provider documents it as safe.
    MinimalAuth,
    /// TCP connect for local providers (e.g. `localhost:11434`).
    TcpConnect,
    /// Harness diagnostic command that does not mutate or log in.
    DiagnosticCommand,
}

impl std::fmt::Display for HealthProbeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::HttpStatus => "http_status",
            Self::ModelList => "model_list",
            Self::MinimalAuth => "minimal_auth",
            Self::TcpConnect => "tcp_connect",
            Self::DiagnosticCommand => "diagnostic_command",
        };
        f.write_str(s)
    }
}

/// Bounded configuration for a single probe execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthConfig {
    /// Probe kind.
    pub kind: HealthProbeKind,
    /// Timeout for DNS + connect + read.
    pub timeout: Duration,
    /// Cap for response bytes.
    pub max_bytes: usize,
    /// Maximum redirects to follow.
    pub max_redirects: usize,
    /// Whether loopback/private hosts are allowed; when `false`, private
    /// ranges are rejected unless the provider opts into local.
    pub allow_private_network: bool,
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            kind: HealthProbeKind::HttpStatus,
            timeout: DEFAULT_TIMEOUT,
            max_bytes: MAX_RESPONSE_BYTES,
            max_redirects: MAX_REDIRECTS,
            allow_private_network: false,
        }
    }
}

impl HealthConfig {
    /// Validate that `timeout` is bounded and build the config.
    pub fn new(
        kind: HealthProbeKind,
        timeout: Duration,
        max_bytes: usize,
        allow_private_network: bool,
    ) -> Result<Self> {
        let timeout = validate_timeout(timeout)?;
        if max_bytes == 0 || max_bytes > 10 * MAX_RESPONSE_BYTES {
            return Err(CoreError::Validation {
                field: "max_bytes".to_owned(),
                reason: format!(
                    "max_bytes must be 1..={} (10 MiB), got {max_bytes}",
                    10 * MAX_RESPONSE_BYTES
                ),
            });
        }
        Ok(Self {
            kind,
            timeout,
            max_bytes,
            max_redirects: MAX_REDIRECTS,
            allow_private_network,
        })
    }
}

/// Observation returned by a probe, timestamped, redacted, and not persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheckResult {
    /// Provider id as string.
    pub provider: String,
    /// Base URL with secrets redacted.
    pub base_url_redacted: String,
    /// Whether the URL / probe is considered valid / healthy.
    pub valid: bool,
    /// Health classification.
    pub status: HealthStatus,
    /// Human reason (redacted, never contains raw secret).
    pub reason: String,
    /// Elapsed milliseconds for the probe (0 for validation-only).
    pub elapsed_ms: u64,
    /// ISO-8601 timestamp of observation.
    pub timestamp: String,
    /// Probe kind used.
    pub kind: HealthProbeKind,
    /// Timeout that was applied.
    pub timeout_ms: u64,
    /// Whether private network was allowed for this probe.
    pub allow_private_network: bool,
    /// Auth style (for display, never the key).
    pub auth_style: AuthStyle,
    /// Redirect chain stripped-auth flag, if applicable.
    pub stripped_auth_on_redirect: bool,
}

/// Ensure `timeout` is within `[MIN_TIMEOUT, MAX_TIMEOUT]`.
pub fn validate_timeout(timeout: Duration) -> Result<Duration> {
    if timeout < MIN_TIMEOUT {
        return Err(CoreError::Validation {
            field: "timeout".to_owned(),
            reason: format!(
                "timeout {}ms below minimum {}ms",
                timeout.as_millis(),
                MIN_TIMEOUT.as_millis()
            ),
        });
    }
    if timeout > MAX_TIMEOUT {
        return Err(CoreError::Validation {
            field: "timeout".to_owned(),
            reason: format!(
                "timeout {}ms exceeds maximum {}ms",
                timeout.as_millis(),
                MAX_TIMEOUT.as_millis()
            ),
        });
    }
    Ok(timeout)
}

fn is_valid_base_url_inner(url: &str) -> (bool, String) {
    if url.trim().is_empty() {
        return (false, "must not be empty".to_owned());
    }
    if url.chars().any(char::is_control) {
        return (false, "must not contain control characters".to_owned());
    }
    if url.contains(' ') {
        return (false, "must not contain spaces".to_owned());
    }
    let scheme_rest = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if let Some(rest) = url.strip_prefix("http://") {
        rest
    } else {
        return (false, "must start with https:// or http://".to_owned());
    };
    if scheme_rest.is_empty() {
        return (false, "missing host".to_owned());
    }
    let Some(host) = crate::registry::extract_host(url) else {
        return (false, "missing host".to_owned());
    };
    if host.is_empty() {
        return (false, "missing host".to_owned());
    }
    if host != "localhost" && !host.contains('.') {
        return (false, "host must contain '.' or be localhost".to_owned());
    }
    if url.starts_with("file://") {
        return (false, "file scheme not allowed".to_owned());
    }
    (true, "ok".to_owned())
}

/// Validate `url` for health probing, respecting private-network policy.
pub fn validate_base_url_for_probe(url: &str, allow_private: bool) -> Result<()> {
    let (valid, reason) = is_valid_base_url_inner(url);
    if !valid {
        return Err(CoreError::Validation {
            field: "base_url".to_owned(),
            reason,
        });
    }
    if !allow_private {
        let Some(host) = crate::registry::extract_host(url) else {
            return Err(CoreError::Validation {
                field: "base_url".to_owned(),
                reason: "invalid url scheme extraction".to_owned(),
            });
        };
        if crate::registry::is_private_host(&host) {
            return Err(CoreError::Validation {
                field: "base_url".to_owned(),
                reason: format!("private host `{host}` requires allow_private_network=true"),
            });
        }
    }
    if url.contains('\0') {
        return Err(CoreError::Validation {
            field: "base_url".to_owned(),
            reason: "must not contain NUL".to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn is_plain_http_loopback(url: &str) -> bool {
    if url
        .chars()
        .any(|c| char::is_control(c) || char::is_whitespace(c))
    {
        return false;
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let Some(authority) = rest.get(..end) else {
        return false;
    };
    if authority.contains(['@', '\\']) {
        return false;
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host != "127.0.0.1" {
        return false;
    }
    if let Some(port) = port
        && (port.is_empty()
            || port.starts_with('0')
            || !port.bytes().all(|b| b.is_ascii_digit())
            || !matches!(port.parse::<u16>(), Ok(n) if n > 0))
    {
        return false;
    }
    true
}

fn validate_local_gateway_url(url: &str) -> Result<()> {
    if is_plain_http_loopback(url) {
        return Ok(());
    }
    Err(CoreError::Validation {
        field: "probe.url".to_owned(),
        reason: format!(
            "local gateway probe `{}` must use plain http scheme on 127.0.0.1 host",
            redact_url(url)
        ),
    })
}

const SECRET_QUERY_KEYS: &[&str] = &[
    "api_key", "apikey", "api-key", "key", "token", "secret", "password", "auth", "bearer", "sk-",
];

fn redact_url_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_owned();
    };
    let auth_start = scheme_end + 3;
    let Some(rest) = url.get(auth_start..) else {
        return url.to_owned();
    };
    let auth_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let Some(authority) = rest.get(..auth_len) else {
        return url.to_owned();
    };
    let Some(at) = authority.rfind('@') else {
        return url.to_owned();
    };
    let Some(prefix) = url.get(..auth_start) else {
        return url.to_owned();
    };
    let Some(host) = authority.get(at + 1..) else {
        return url.to_owned();
    };
    let Some(tail) = rest.get(auth_len..) else {
        return url.to_owned();
    };
    format!("{prefix}{}@{host}{tail}", RedactedString::placeholder())
}

/// Redact query string secrets in a URL: any parameter whose key carries a
/// secret pattern has its value replaced with `[REDACTED]`.
#[expect(clippy::manual_let_else, reason = "explicit match clearer")]
pub fn redact_url(url: &str) -> String {
    let userinfo_redacted = redact_url_userinfo(url);
    let url = userinfo_redacted.as_str();
    let Some(qmark) = url.find('?') else {
        return url.to_owned();
    };
    let base = match url.get(0..qmark) {
        Some(v) => v,
        None => return url.to_owned(),
    };
    let query = match url.get(qmark + 1..) {
        Some(v) => v,
        None => return url.to_owned(),
    };
    let mut out_parts: Vec<String> = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v_opt) = match pair.find('=') {
            Some(idx) => {
                let k = pair.get(0..idx).unwrap_or_default();
                let v = pair.get(idx + 1..).unwrap_or_default();
                (k, Some(v))
            }
            None => (pair, None),
        };
        let klower = k.to_ascii_lowercase();
        let is_secret = SECRET_QUERY_KEYS.iter().any(|pat| klower.contains(*pat));
        if is_secret {
            out_parts.push(format!("{k}={}", RedactedString::placeholder()));
        } else if let Some(v) = v_opt {
            out_parts.push(format!("{k}={v}"));
        } else {
            out_parts.push(k.to_owned());
        }
    }
    if out_parts.is_empty() {
        base.to_owned()
    } else {
        format!("{}?{}", base, out_parts.join("&"))
    }
}

/// Redact header values that carry auth: `Authorization`, `x-api-key`,
/// `api-key`, and any name containing `token`/`secret`/`auth`.
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        let klower = k.to_ascii_lowercase();
        let is_auth = klower == "authorization"
            || klower == "x-api-key"
            || klower == "apikey"
            || klower == "api-key"
            || klower.contains("token")
            || klower.contains("secret")
            || klower.contains("auth");
        if is_auth {
            out.insert(k.clone(), RedactedString::placeholder().to_owned());
        } else {
            // Only auth headers are redacted; over-redacting other headers
            // would make the echo useless.
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// Validate provider base URL, timeout, and private policy; returns a
/// timestamped, redacted observation without touching the network.
#[expect(
    clippy::cast_possible_truncation,
    reason = "elapsed bounded to probe timeout"
)]
pub fn health_probe(provider: &ProviderDefinition, config: &HealthConfig) -> HealthCheckResult {
    let start = Instant::now();
    let redacted = redact_url(&provider.base_url);
    let effective_allow =
        config.allow_private_network || matches!(provider.auth_style, AuthStyle::None);
    let timeout_ok = validate_timeout(config.timeout).is_ok();
    let url_res = if provider.local_gateway {
        validate_local_gateway_url(&provider.base_url)
    } else {
        validate_base_url_for_probe(&provider.base_url, effective_allow)
    };
    let (valid, status, reason) = match (timeout_ok, url_res) {
        (false, _) => (
            false,
            HealthStatus::Timeout,
            "timeout out of bounds".to_owned(),
        ),
        (true, Ok(())) => (true, HealthStatus::Healthy, "ok".to_owned()),
        (true, Err(e)) => {
            let msg = format!("{e}");
            let lower = msg.to_ascii_lowercase();
            let status = if lower.contains("private") {
                HealthStatus::Healthy
            } else if lower.contains("scheme") || lower.contains("host") || lower.contains("empty")
            {
                HealthStatus::NotFound
            } else {
                classify_health(0, &msg)
            };
            (false, status, msg)
        }
    };
    HealthCheckResult {
        provider: provider.id.to_string(),
        base_url_redacted: redacted,
        valid,
        status,
        reason,
        elapsed_ms: (start.elapsed().as_millis() as u64),
        timestamp: now_iso8601(),
        kind: config.kind,
        timeout_ms: (config.timeout.as_millis() as u64),
        allow_private_network: effective_allow,
        auth_style: provider.auth_style.clone(),
        stripped_auth_on_redirect: false,
    }
}

/// Mock-network probe using a fake harness (no live I/O). Secrets in the
/// body are never copied to `reason` verbatim.
#[expect(
    clippy::cast_possible_truncation,
    reason = "elapsed bounded to probe timeout"
)]
pub fn health_probe_with_mock(
    provider: &ProviderDefinition,
    config: &HealthConfig,
    mock_status: u16,
    mock_body: &str,
    redirect_target: Option<&str>,
) -> HealthCheckResult {
    let start = Instant::now();
    let base_validation = health_probe(provider, config);
    if !base_validation.valid {
        return base_validation;
    }
    let redacted = redact_url(&provider.base_url);
    let build =
        |valid: bool, status: HealthStatus, reason: String, stripped_auth_on_redirect: bool| {
            HealthCheckResult {
                provider: provider.id.to_string(),
                base_url_redacted: redacted.clone(),
                valid,
                status,
                reason,
                elapsed_ms: (start.elapsed().as_millis() as u64),
                timestamp: now_iso8601(),
                kind: config.kind,
                timeout_ms: (config.timeout.as_millis() as u64),
                allow_private_network: config.allow_private_network,
                auth_style: provider.auth_style.clone(),
                stripped_auth_on_redirect,
            }
        };
    if mock_body.len() > config.max_bytes {
        return build(
            false,
            HealthStatus::Oversized,
            format!(
                "response {} bytes exceeds limit {}",
                mock_body.len(),
                config.max_bytes
            ),
            false,
        );
    }
    let mut stripped = false;
    if let Some(target) = redirect_target {
        stripped = should_strip_auth_for_redirect(&provider.base_url, target);
        if stripped && config.max_redirects == 0 {
            return build(
                false,
                HealthStatus::RedirectLoop,
                format!("redirect limit exceeded for {}", redact_url(target)),
                true,
            );
        }
    }
    let status = classify_health(mock_status, mock_body);
    // Never echo a body that may carry a secret or run long: summarize it.
    let reason_source = if mock_body.to_ascii_lowercase().contains("sk-") || mock_body.len() > 200 {
        format!(
            "classified as {status} (body redacted, {} bytes)",
            mock_body.len()
        )
    } else {
        mock_body.to_owned()
    };
    let valid = matches!(status, HealthStatus::Healthy);
    let reason = if reason_source.contains("sk-") {
        reason_source.replace("sk-", "[REDACTED]-")
    } else {
        reason_source
    };
    build(valid, status, reason, stripped)
}

/// Validate a raw URL string via health config (bounded, redacted).
pub fn health_probe_url(url: &str, config: &HealthConfig) -> HealthCheckResult {
    let fake_provider =
        crate::ids::ProviderId::new("url-probe").map(|id| ProviderDefinition::new(id, url));
    match fake_provider {
        Ok(provider) => health_probe(&provider, config),
        Err(e) => HealthCheckResult {
            provider: "url-probe".to_owned(),
            base_url_redacted: redact_url(url),
            valid: false,
            status: HealthStatus::NotFound,
            reason: format!("invalid probe provider id: {e}"),
            elapsed_ms: 0,
            timestamp: now_iso8601(),
            kind: config.kind,
            timeout_ms: u64::try_from(config.timeout.as_millis()).unwrap_or(u64::MAX),
            allow_private_network: config.allow_private_network,
            auth_style: AuthStyle::None,
            stripped_auth_on_redirect: false,
        },
    }
}

/// Derive the full probe URL from a base endpoint and probe definition;
/// `path_suffix` must start with `/` and introduce no query of its own.
pub fn derive_probe_url(base_url: &str, probe: &ProbeDefinition) -> Result<String> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(CoreError::Validation {
            field: "probe.url".to_owned(),
            reason: "base endpoint must not be empty".to_owned(),
        });
    }
    let suffix = probe.path_suffix.trim();
    let http_kind = matches!(
        probe.kind,
        HealthProbeKind::HttpStatus | HealthProbeKind::ModelList | HealthProbeKind::MinimalAuth
    );
    if http_kind {
        if !suffix.starts_with('/') {
            return Err(CoreError::Validation {
                field: "probe.path_suffix".to_owned(),
                reason: format!("path suffix `{suffix}` must start with '/'"),
            });
        }
        if suffix.contains('?') || suffix.chars().any(char::is_control) || suffix.contains(' ') {
            return Err(CoreError::Validation {
                field: "probe.path_suffix".to_owned(),
                reason: format!(
                    "path suffix `{suffix}` must not contain '?', spaces, or control characters"
                ),
            });
        }
    }
    if base.chars().any(char::is_control) {
        return Err(CoreError::Validation {
            field: "probe.url".to_owned(),
            reason: "base endpoint must not contain control characters".to_owned(),
        });
    }
    Ok(format!("{base}{suffix}"))
}

const AUTH_PLACEHOLDER: &str = "${AUTH}";

/// Build the raw wire headers (secret-bearing). `${AUTH}` resolves; any
/// other placeholder fails closed before network I/O. Display goes through [`redact_headers`].
pub fn build_probe_headers(
    provider: &ProviderDefinition,
    probe: &ProbeDefinition,
    auth: Option<&RedactedString>,
) -> Result<BTreeMap<String, String>> {
    let mut headers = BTreeMap::new();
    for (name, template) in &probe.headers {
        // Control chars in a header name or value are CRLF/header injection;
        // fail closed before any request is built.
        if name.chars().any(char::is_control)
            || template.chars().any(char::is_control)
            || name.contains(' ')
        {
            return Err(CoreError::Validation {
                field: "probe.headers".to_owned(),
                reason: format!(
                    "probe `{}` header `{name}` must not contain control characters or spaces",
                    probe.id
                ),
            });
        }
        let value = if template.contains(AUTH_PLACEHOLDER) {
            let Some(secret) = auth else {
                return Err(CoreError::Validation {
                    field: "probe.headers".to_owned(),
                    reason: format!(
                        "probe `{}` header `{name}` references auth but no key was supplied for this operation",
                        probe.id
                    ),
                });
            };
            template.replace(AUTH_PLACEHOLDER, secret.expose_secret())
        } else if template.contains("${") {
            return Err(CoreError::Validation {
                field: "probe.headers".to_owned(),
                reason: format!(
                    "probe `{}` header `{name}` uses an unsupported placeholder (only {AUTH_PLACEHOLDER} is defined)",
                    probe.id
                ),
            });
        } else {
            template.clone()
        };
        headers.insert(name.clone(), value);
    }
    if probe.uses_auth
        && let Some(secret) = auth
    {
        match provider.auth_style {
            AuthStyle::Bearer => {
                headers.insert(
                    "Authorization".to_owned(),
                    format!("Bearer {}", secret.expose_secret()),
                );
            }
            AuthStyle::XApiKey => {
                headers.insert("x-api-key".to_owned(), secret.expose_secret().to_owned());
            }
            AuthStyle::ApiKeyHeader => {
                headers.insert("api-key".to_owned(), secret.expose_secret().to_owned());
            }
            AuthStyle::None | AuthStyle::Unknown | AuthStyle::QueryParam => {
                // No header auth; provider validation keeps uses_auth off
                // AuthStyle::None providers.
            }
        }
    }
    Ok(headers)
}

/// Distinct failure classes for real probe execution (PRV-07), refining the
/// coarse [`HealthStatus`] on real-execution results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthFailureClass {
    /// DNS resolution failed (host not found).
    Dns,
    /// TLS handshake / certificate failure.
    Tls,
    /// Authentication rejected (401/403).
    Auth,
    /// Rate limited (429).
    RateLimit,
    /// Server error (5xx).
    Server,
    /// Timed out.
    Timeout,
    /// Model referenced by the probe was not found (404 on model endpoints).
    ModelNotFound,
    /// Redirect limit exceeded or redirect loop.
    Redirect,
    /// Other transport/network error.
    Network,
}

impl std::fmt::Display for HealthFailureClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Dns => "dns",
            Self::Tls => "tls",
            Self::Auth => "auth",
            Self::RateLimit => "rate_limit",
            Self::Server => "server",
            Self::Timeout => "timeout",
            Self::ModelNotFound => "model_not_found",
            Self::Redirect => "redirect",
            Self::Network => "network",
        };
        f.write_str(s)
    }
}

/// Result of a real probe execution: the bounded observation plus
/// execution detail; redacted, timestamped, never persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealProbeResult {
    /// The standard bounded observation.
    pub base: HealthCheckResult,
    /// Probe definition id that produced this observation.
    pub probe_id: String,
    /// HTTP method used.
    pub method: String,
    /// Redacted full URL actually probed.
    pub url_redacted: String,
    /// Redacted request headers (display-safe echo).
    pub headers_redacted: BTreeMap<String, String>,
    /// Distinct failure class, when the probe failed.
    pub failure_class: Option<HealthFailureClass>,
    /// Rate/cost warning from the probe definition, if any.
    pub rate_cost_warning: Option<String>,
}

/// Execute a probe definition for real (PRV-07): user-invoked, never polled.
/// URL re-validated, private hosts need local intent, redirects manual and capped, cross-host strips auth, bytes capped.
#[expect(
    clippy::too_many_lines,
    reason = "real executor inlines the bounded redirect loop deliberately"
)]
pub fn execute_probe(
    provider: &ProviderDefinition,
    probe: &ProbeDefinition,
    config: &HealthConfig,
    auth: Option<&RedactedString>,
) -> RealProbeResult {
    let start = Instant::now();
    let url = match derive_probe_url(&provider.base_url, probe)
        .and_then(|u| validate_execution_url(&u, provider, probe, config).map(|()| u))
    {
        Ok(u) => u,
        Err(e) => {
            return failed_before_network(provider, probe, config, "", e.to_string(), start);
        }
    };
    let timeout = probe
        .timeout_ms
        .map_or(config.timeout, Duration::from_millis);
    if let Err(e) = validate_timeout(timeout) {
        return failed_before_network(provider, probe, config, &url, e.to_string(), start);
    }
    let max_bytes = probe.max_response_bytes.unwrap_or(config.max_bytes);
    let headers = match build_probe_headers(provider, probe, auth) {
        Ok(h) => h,
        Err(e) => {
            return failed_before_network(provider, probe, config, &url, e.to_string(), start);
        }
    };
    let method = probe
        .method
        .clone()
        .unwrap_or_else(|| "GET".to_owned())
        .to_ascii_uppercase();

    let agent = build_probe_agent(
        timeout,
        provider.local_gateway || url.starts_with("http://"),
    );
    let auth_bearing_headers: BTreeSet<String> = probe
        .headers
        .iter()
        .filter(|(_, template)| template.contains(AUTH_PLACEHOLDER))
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect();
    let mut current_url = url;
    let mut send_auth = probe.uses_auth;
    let mut stripped_auth_on_redirect = false;
    let mut redirects_followed = 0usize;
    loop {
        let body_bytes: Option<Vec<u8>> = probe.body_template.as_deref().map(|body| {
            match auth.filter(|_| probe.uses_auth && send_auth) {
                Some(secret) => body.replace(AUTH_PLACEHOLDER, secret.expose_secret()),
                None => body.to_owned(),
            }
            .into_bytes()
        });
        let response = match dispatch_request(
            &agent,
            &method,
            &current_url,
            &headers,
            send_auth,
            &auth_bearing_headers,
            body_bytes.as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => {
                let class = map_ureq_failure_class(&e);
                let status = class_status(class);
                let reason = redact_ureq_reason(&e, &current_url);
                return RealProbeResult {
                    base: observation(
                        provider,
                        config,
                        &current_url,
                        false,
                        status,
                        reason,
                        start,
                        timeout,
                        effective_allow_private(provider, probe, config),
                        stripped_auth_on_redirect,
                    ),
                    probe_id: probe.id.clone(),
                    method,
                    url_redacted: redact_url(&current_url),
                    headers_redacted: redact_headers(&headers),
                    failure_class: Some(class),
                    rate_cost_warning: probe.rate_cost_warning.clone(),
                };
            }
        };
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            redirects_followed += 1;
            if redirects_followed > config.max_redirects {
                return RealProbeResult {
                    base: observation(
                        provider,
                        config,
                        &current_url,
                        false,
                        HealthStatus::RedirectLoop,
                        format!(
                            "redirect limit {} exceeded at {}",
                            config.max_redirects,
                            redact_url(&current_url)
                        ),
                        start,
                        timeout,
                        effective_allow_private(provider, probe, config),
                        stripped_auth_on_redirect,
                    ),
                    probe_id: probe.id.clone(),
                    method,
                    url_redacted: redact_url(&current_url),
                    headers_redacted: redact_headers(&headers),
                    failure_class: Some(HealthFailureClass::Redirect),
                    rate_cost_warning: probe.rate_cost_warning.clone(),
                };
            }
            let Some(location_raw) = response
                .headers()
                .get("Location")
                .and_then(|v| v.to_str().ok())
            else {
                return RealProbeResult {
                    base: observation(
                        provider,
                        config,
                        &current_url,
                        false,
                        HealthStatus::RedirectLoop,
                        format!(
                            "redirect without Location header at {}",
                            redact_url(&current_url)
                        ),
                        start,
                        timeout,
                        effective_allow_private(provider, probe, config),
                        stripped_auth_on_redirect,
                    ),
                    probe_id: probe.id.clone(),
                    method,
                    url_redacted: redact_url(&current_url),
                    headers_redacted: redact_headers(&headers),
                    failure_class: Some(HealthFailureClass::Redirect),
                    rate_cost_warning: probe.rate_cost_warning.clone(),
                };
            };
            let location = resolve_redirect_location(&current_url, location_raw);
            if should_strip_auth_for_redirect(&current_url, &location) {
                send_auth = false;
                stripped_auth_on_redirect = true;
            }
            if let Err(e) = validate_execution_url(&location, provider, probe, config) {
                return failed_before_network(
                    provider,
                    probe,
                    config,
                    &location,
                    e.to_string(),
                    start,
                );
            }
            current_url = location;
            continue;
        }
        if let Some(len_str) = response.headers().get("Content-Length")
            && let Ok(len) = len_str.to_str().unwrap_or_default().parse::<usize>()
            && len > max_bytes
        {
            return RealProbeResult {
                base: observation(
                    provider,
                    config,
                    &current_url,
                    false,
                    HealthStatus::Oversized,
                    format!("content-length {len} exceeds limit {max_bytes}"),
                    start,
                    timeout,
                    effective_allow_private(provider, probe, config),
                    stripped_auth_on_redirect,
                ),
                probe_id: probe.id.clone(),
                method,
                url_redacted: redact_url(&current_url),
                headers_redacted: redact_headers(&headers),
                failure_class: Some(HealthFailureClass::Network),
                rate_cost_warning: probe.rate_cost_warning.clone(),
            };
        }
        let mut body_bytes: Vec<u8> = Vec::new();
        let mut body = response.into_body();
        let reader = body.as_reader();
        let mut limited = reader.take((max_bytes as u64).saturating_add(1));
        let read_ok = limited.read_to_end(&mut body_bytes).is_ok();
        if !read_ok || body_bytes.len() > max_bytes {
            return RealProbeResult {
                base: observation(
                    provider,
                    config,
                    &current_url,
                    false,
                    HealthStatus::Oversized,
                    format!("response exceeds limit {max_bytes} bytes"),
                    start,
                    timeout,
                    effective_allow_private(provider, probe, config),
                    stripped_auth_on_redirect,
                ),
                probe_id: probe.id.clone(),
                method,
                url_redacted: redact_url(&current_url),
                headers_redacted: redact_headers(&headers),
                failure_class: Some(HealthFailureClass::Network),
                rate_cost_warning: probe.rate_cost_warning.clone(),
            };
        }
        let body = String::from_utf8_lossy(&body_bytes).to_string();
        let (valid, status_class, reason) = classify_probe_response(probe, status, &body);
        return RealProbeResult {
            base: observation(
                provider,
                config,
                &current_url,
                valid,
                status_class,
                reason,
                start,
                timeout,
                effective_allow_private(provider, probe, config),
                stripped_auth_on_redirect,
            ),
            probe_id: probe.id.clone(),
            method,
            url_redacted: redact_url(&current_url),
            headers_redacted: redact_headers(&headers),
            failure_class: if valid {
                None
            } else {
                Some(response_failure_class(probe, status, &body))
            },
            rate_cost_warning: probe.rate_cost_warning.clone(),
        };
    }
}

/// Classify an HTTP status + body against the probe's accepted predicates.
pub fn classify_probe_response(
    probe: &ProbeDefinition,
    status: u16,
    body: &str,
) -> (bool, HealthStatus, String) {
    if probe.accepted_status.contains(&status) {
        if let Some(needle) = probe.body_contains.as_deref()
            && !body.contains(needle)
        {
            return (
                false,
                HealthStatus::ServerError,
                format!(
                    "response body did not contain expected marker `{needle}` (schema mismatch)"
                ),
            );
        }
        return (true, HealthStatus::Healthy, "ok".to_owned());
    }
    let reason = format!("status {status} not in accepted set");
    (false, classify_health(status, body), reason)
}

/// Failure class for a non-accepted HTTP response (PRV-07 distinction).
pub fn response_failure_class(
    probe: &ProbeDefinition,
    status: u16,
    body: &str,
) -> HealthFailureClass {
    match status {
        401 | 403 => HealthFailureClass::Auth,
        429 => HealthFailureClass::RateLimit,
        404 => {
            if matches!(
                probe.kind,
                HealthProbeKind::ModelList | HealthProbeKind::MinimalAuth
            ) && body.to_ascii_lowercase().contains("model")
            {
                HealthFailureClass::ModelNotFound
            } else {
                map_status_class(classify_health(status, body))
            }
        }
        s if (500..600).contains(&s) => HealthFailureClass::Server,
        s => map_status_class(classify_health(s, body)),
    }
}

fn map_status_class(status: HealthStatus) -> HealthFailureClass {
    match status {
        HealthStatus::Timeout => HealthFailureClass::Timeout,
        HealthStatus::AuthError => HealthFailureClass::Auth,
        HealthStatus::RateLimited => HealthFailureClass::RateLimit,
        HealthStatus::TlsError => HealthFailureClass::Tls,
        HealthStatus::ServerError => HealthFailureClass::Server,
        HealthStatus::Oversized
        | HealthStatus::NotFound
        | HealthStatus::Healthy
        | HealthStatus::RedirectLoop
        | HealthStatus::DigestMismatch
        | HealthStatus::CrossHostRedirect => HealthFailureClass::Network,
    }
}

fn class_status(class: HealthFailureClass) -> HealthStatus {
    match class {
        HealthFailureClass::Timeout => HealthStatus::Timeout,
        HealthFailureClass::Auth => HealthStatus::AuthError,
        HealthFailureClass::RateLimit => HealthStatus::RateLimited,
        HealthFailureClass::Tls => HealthStatus::TlsError,
        HealthFailureClass::Server => HealthStatus::ServerError,
        HealthFailureClass::ModelNotFound
        | HealthFailureClass::Dns
        | HealthFailureClass::Network => HealthStatus::NotFound,
        HealthFailureClass::Redirect => HealthStatus::RedirectLoop,
    }
}

fn map_ureq_failure_class(err: &ureq::Error) -> HealthFailureClass {
    match err {
        ureq::Error::StatusCode(401 | 403) => HealthFailureClass::Auth,
        ureq::Error::StatusCode(429) => HealthFailureClass::RateLimit,
        ureq::Error::StatusCode(code) if (500..600).contains(code) => HealthFailureClass::Server,
        ureq::Error::HostNotFound => HealthFailureClass::Dns,
        ureq::Error::Timeout(_) => HealthFailureClass::Timeout,
        other => {
            let msg = format!("{other}").to_ascii_lowercase();
            if msg.contains("tls") || msg.contains("certificate") {
                HealthFailureClass::Tls
            } else {
                HealthFailureClass::Network
            }
        }
    }
}

fn redact_ureq_reason(err: &ureq::Error, url: &str) -> String {
    format!("{} for {}", err, redact_url(url))
}

fn effective_allow_private(
    provider: &ProviderDefinition,
    probe: &ProbeDefinition,
    config: &HealthConfig,
) -> bool {
    config.allow_private_network
        || probe.allow_private_network
        || matches!(provider.auth_style, AuthStyle::None)
}

fn validate_execution_url(
    url: &str,
    provider: &ProviderDefinition,
    probe: &ProbeDefinition,
    config: &HealthConfig,
) -> Result<()> {
    if provider.local_gateway {
        return validate_local_gateway_url(url);
    }
    if url.starts_with("file://") || !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(CoreError::Validation {
            field: "probe.url".to_owned(),
            reason: format!(
                "probe url must be https:// (or http:// for local intent), got `{url}`"
            ),
        });
    }
    let allow_private = effective_allow_private(provider, probe, config);
    if !url.starts_with("https://") && !allow_private {
        return Err(CoreError::Validation {
            field: "probe.url".to_owned(),
            reason: format!(
                "plain http probe `{}` requires declared local intent (allow_private_network)",
                redact_url(url)
            ),
        });
    }
    validate_base_url_for_probe(url, allow_private)
}

fn resolve_redirect_location(current_url: &str, location: &str) -> String {
    let loc = location.trim();
    let lower = loc.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return loc.to_owned();
    }
    let Some((scheme, rest)) = current_url.split_once("://") else {
        return loc.to_owned();
    };
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let Some(authority) = rest.get(..auth_end) else {
        return loc.to_owned();
    };
    let origin = format!("{scheme}://{authority}");
    if let Some(stripped) = loc.strip_prefix("//") {
        return format!("{scheme}://{stripped}");
    }
    if loc.starts_with('/') {
        return format!("{origin}{loc}");
    }
    let after_authority = rest.get(auth_end..).unwrap_or_default();
    let path_end = after_authority
        .find(['?', '#'])
        .unwrap_or(after_authority.len());
    let path_only = after_authority.get(..path_end).unwrap_or_default();
    if loc.starts_with('?') {
        return format!("{origin}{path_only}{loc}");
    }
    let mut dir: String = match path_only.rfind('/') {
        Some(idx) => path_only.get(..=idx).unwrap_or("/").to_owned(),
        None => "/".to_owned(),
    };
    let mut rel = loc;
    while let Some(stripped) = rel.strip_prefix("../") {
        rel = stripped;
        let trimmed = dir.trim_end_matches('/');
        if let Some(idx) = trimmed.rfind('/') {
            dir.truncate(idx + 1);
        } else {
            dir.clear();
            dir.push('/');
        }
    }
    if let Some(stripped) = rel.strip_prefix("./") {
        rel = stripped;
    }
    format!("{origin}{dir}{rel}")
}

#[expect(clippy::too_many_arguments, reason = "dispatch carries probe context")]
fn dispatch_request(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    send_auth: bool,
    auth_bearing_headers: &BTreeSet<String>,
    body: Option<&[u8]>,
) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    let is_auth_header = |name: &str| {
        let lower = name.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "authorization" | "x-api-key" | "api-key" | "cookie" | "proxy-authorization"
        ) || auth_bearing_headers.contains(&lower)
    };
    match method {
        "HEAD" => {
            let mut request = agent.head(url);
            for (name, value) in headers {
                if is_auth_header(name) && !send_auth {
                    continue;
                }
                request = request.header(name, value);
            }
            request.call()
        }
        "POST" => {
            let mut request = agent.post(url);
            for (name, value) in headers {
                if is_auth_header(name) && !send_auth {
                    continue;
                }
                request = request.header(name, value);
            }
            request.send(body.unwrap_or_default())
        }
        _ => {
            let mut request = agent.get(url);
            for (name, value) in headers {
                if is_auth_header(name) && !send_auth {
                    continue;
                }
                request = request.header(name, value);
            }
            request.call()
        }
    }
}

fn build_probe_agent(timeout: Duration, disable_proxy: bool) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .user_agent("superai-health-probe");
    if disable_proxy {
        builder = builder.proxy(None);
    }
    ureq::Agent::new_with_config(builder.build())
}

#[expect(
    clippy::too_many_arguments,
    reason = "observation carries probe context"
)]
fn observation(
    provider: &ProviderDefinition,
    config: &HealthConfig,
    url: &str,
    valid: bool,
    status: HealthStatus,
    reason: String,
    start: Instant,
    timeout: Duration,
    allow_private: bool,
    stripped: bool,
) -> HealthCheckResult {
    HealthCheckResult {
        provider: provider.id.to_string(),
        base_url_redacted: redact_url(url),
        valid,
        status,
        reason,
        elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        timestamp: now_iso8601(),
        kind: config.kind,
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        allow_private_network: allow_private,
        auth_style: provider.auth_style.clone(),
        stripped_auth_on_redirect: stripped,
    }
}

fn failed_before_network(
    provider: &ProviderDefinition,
    probe: &ProbeDefinition,
    config: &HealthConfig,
    url: &str,
    reason: String,
    start: Instant,
) -> RealProbeResult {
    let timeout = probe
        .timeout_ms
        .map_or(config.timeout, Duration::from_millis);
    RealProbeResult {
        base: observation(
            provider,
            config,
            url,
            false,
            HealthStatus::NotFound,
            reason,
            start,
            timeout,
            effective_allow_private(provider, probe, config),
            false,
        ),
        probe_id: probe.id.clone(),
        method: probe
            .method
            .clone()
            .unwrap_or_else(|| "GET".to_owned())
            .to_ascii_uppercase(),
        url_redacted: if url.is_empty() {
            redact_url(&provider.base_url)
        } else {
            redact_url(url)
        },
        headers_redacted: BTreeMap::new(),
        failure_class: Some(HealthFailureClass::Network),
        rate_cost_warning: probe.rate_cost_warning.clone(),
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::assertions_on_result_states,
        reason = "explicit Ok/Err checks in tests"
    )]
    use super::*;
    use crate::ids::ProviderId;
    use crate::provider::{ModelInfo, ProviderDefaults};

    fn test_provider(base_url: &str, auth: AuthStyle) -> ProviderDefinition {
        ProviderDefinition {
            auth_style: auth,
            model_list: vec![ModelInfo {
                id: "m1".to_owned(),
                display_name: None,
                status: crate::provider::ModelStatus::Active,
                alias: None,
                health_eligible: true,
                limits: crate::provider::ModelLimits::default(),
                input_modalities: Vec::new(),
                output_modalities: Vec::new(),
                supports_tools: false,
                supports_reasoning: false,
            }],
            defaults: ProviderDefaults {
                default_model: Some("m1".to_owned()),
                model_roles: Vec::new(),
            },
            ..ProviderDefinition::new(ProviderId::new("test-prov").unwrap(), base_url)
        }
    }

    #[test]
    fn timeout_is_bounded() {
        assert!(validate_timeout(Duration::from_millis(500)).is_err());
        assert!(validate_timeout(Duration::from_secs(1)).is_ok());
        assert!(validate_timeout(Duration::from_secs(5)).is_ok());
        assert!(validate_timeout(Duration::from_secs(30)).is_ok());
        assert!(validate_timeout(Duration::from_secs(31)).is_err());
        assert!(
            HealthConfig::new(
                HealthProbeKind::HttpStatus,
                Duration::from_millis(500),
                1024,
                false
            )
            .is_err()
        );
        assert!(
            HealthConfig::new(
                HealthProbeKind::HttpStatus,
                Duration::from_secs(5),
                0,
                false
            )
            .is_err()
        );
        assert!(
            HealthConfig::new(
                HealthProbeKind::HttpStatus,
                Duration::from_secs(5),
                1024,
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn url_validation_accepts_valid_and_rejects_invalid() {
        let cfg = HealthConfig::default();
        let ok = test_provider("https://api.example.com", AuthStyle::Bearer);
        let res = health_probe(&ok, &cfg);
        assert!(res.valid, "expected valid: {}", res.reason);
        assert_eq!(res.status, HealthStatus::Healthy);
        assert!(!res.base_url_redacted.contains("sk-"));

        let bad = test_provider("file:///etc/passwd", AuthStyle::Bearer);
        let res2 = health_probe(&bad, &cfg);
        assert!(!res2.valid);
        assert!(!res2.reason.is_empty());

        let url_only = health_probe_url("https://api.example.com/v1", &cfg);
        assert!(url_only.valid);
        let url_bad = health_probe_url("ftp://example.com", &cfg);
        assert!(!url_bad.valid);
    }

    #[test]
    fn private_host_requires_allow_flag() {
        let cfg_deny = HealthConfig {
            allow_private_network: false,
            ..HealthConfig::default()
        };
        let cfg_allow = HealthConfig {
            allow_private_network: true,
            ..HealthConfig::default()
        };
        let local_bearer = test_provider("http://localhost:8080", AuthStyle::Bearer);
        let res_deny = health_probe(&local_bearer, &cfg_deny);
        assert!(
            !res_deny.valid,
            "private should be rejected when not allowed for bearer: {}",
            res_deny.reason
        );
        let res_allow = health_probe(&local_bearer, &cfg_allow);
        assert!(
            res_allow.valid,
            "private should be allowed when flag true: {}",
            res_allow.reason
        );

        let remote = test_provider("https://api.example.com", AuthStyle::Bearer);
        let res_remote = health_probe(&remote, &cfg_deny);
        assert!(res_remote.valid);
    }

    /// The probe URL gate refuses SSRF shorthands without local intent:
    /// digit forms, metadata IPs, userinfo/IPv6 spellings, decoy tails.
    #[test]
    fn private_host_detection_covers_ssrf_shorthands() {
        for url in [
            "https://127.1:8443",
            "https://localhost./v1",
            "https://169.254.169.254/meta",
            "https://x@169.254.169.254/meta",
            "https://user:pass@127.0.0.1/",
            "https://x@2130706433/",
            "https://[::ffff:127.0.0.1]/",
            "https://[::ffff:10.0.0.5]:8443/",
            "https://[::1]/",
            // The authority ends at '?', '#', or '\': the public-looking
            // tail after the delimiter is query/fragment/path, not the host.
            "https://127.0.0.1?@x.example.com/",
            "https://169.254.169.254#@api.example.com/",
            "https://127.1?@api.example.com/",
            "https://127.0.0.1\\@x.example.com/",
            "https://169.254.169.254\\@api.example.com/",
            "https://127.1\\@api.example.com/",
            // Extra slashes after the scheme leave an empty host, which
            // the gate counts as private and refuses.
            "https:///127.0.0.1/",
            "https://\\127.0.0.1/",
            // Real parsers strip tabs before host parsing; the gate
            // rejects control chars before extraction instead.
            "https://127.0.0.1\t?@x.example.com/",
        ] {
            assert!(
                validate_base_url_for_probe(url, false).is_err(),
                "{url} must be refused without allow_private_network"
            );
        }
        assert!(validate_base_url_for_probe("https://api.example.com", false).is_ok());
        // Mirror spelling: the '@' is inside the query, so the host really is public.
        assert!(validate_base_url_for_probe("https://x.example.com?@127.0.0.1/", false).is_ok());
    }

    /// Every redirect hop re-validates its Location through the same gate
    /// the redirect loop uses, so private bounces are refused mid-hop.
    #[test]
    fn redirect_hop_revalidates_private_host_extraction() {
        let cfg = HealthConfig::default();
        let provider = test_provider("https://api.example.com", AuthStyle::Bearer);
        let probe = model_list_probe();
        for hop in [
            "https://x@169.254.169.254/latest/meta-data",
            "https://attacker@127.0.0.1:8080/",
            "https://[::ffff:10.0.0.5]/",
            "https://127.0.0.1?@x.example.com/",
            "https://169.254.169.254#@api.example.com/",
            "https://127.0.0.1\\@x.example.com/",
        ] {
            let err = validate_execution_url(hop, &provider, &probe, &cfg)
                .expect_err("{hop} must be refused at the redirect hop");
            assert!(format!("{err}").contains("private host"), "got: {err}");
        }
        assert!(
            validate_execution_url("https://api.example.com/v2", &provider, &probe, &cfg).is_ok()
        );
    }

    #[test]
    fn redact_url_query_secrets() {
        let url = "https://api.example.com/v1/models?api_key=sk-superai-test-sentinel-12345-fake&model=foo&token=secret123";
        let redacted = redact_url(url);
        assert!(!redacted.contains("sk-superai-test-sentinel-12345-fake"));
        assert!(!redacted.contains("secret123"));
        assert!(redacted.contains("[REDACTED]"));
        assert!(redacted.contains("model=foo"));
        assert_eq!(
            redact_url("https://api.example.com"),
            "https://api.example.com"
        );
        assert_eq!(
            redact_url("https://api.example.com?foo=bar"),
            "https://api.example.com?foo=bar"
        );
    }

    fn http_request_complete(buf: &[u8]) -> bool {
        let Some(header_end) = buf.windows(4).position(|window| window == b"\r\n\r\n") else {
            return false;
        };
        let header_text =
            String::from_utf8_lossy(buf.get(..header_end).unwrap_or(&[])).into_owned();
        let content_len = header_text
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                lower
                    .strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        buf.len() >= header_end + 4 + content_len
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read as _;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap_or(());
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n: usize = stream.read(&mut chunk).unwrap_or_default();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(chunk.get(..n).unwrap_or(&[]));
            if http_request_complete(&buf) {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn serve_http_responses(
        listener: &std::net::TcpListener,
        responses: Vec<String>,
        tx: &std::sync::mpsc::Sender<String>,
    ) {
        use std::io::Write as _;
        for response in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let request = read_http_request(&mut stream);
            drop(tx.send(request));
            if stream.write_all(response.as_bytes()).is_err() {
                break;
            }
            drop(stream.flush());
        }
    }

    fn start_http_server(
        responses: Vec<String>,
    ) -> (
        String,
        std::sync::mpsc::Receiver<String>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let handle = std::thread::spawn(move || serve_http_responses(&listener, responses, &tx));
        (origin, rx, handle)
    }

    fn http_response(status_line: &str, headers: &[String], body: &str) -> String {
        let mut out = format!("HTTP/1.1 {status_line}\r\n");
        for header in headers {
            out.push_str(header);
            out.push_str("\r\n");
        }
        out.push_str("Content-Length: ");
        out.push_str(&body.len().to_string());
        out.push_str("\r\nConnection: close\r\n\r\n");
        out.push_str(body);
        out
    }
    fn loopback_config() -> HealthConfig {
        HealthConfig {
            allow_private_network: true,
            ..HealthConfig::default()
        }
    }

    #[test]
    fn redact_url_strips_userinfo() {
        let redacted = redact_url("https://user:hunter2secret@api.example.com/v1?model=foo");
        assert!(!redacted.contains("hunter2secret"), "{redacted}");
        assert!(!redacted.contains("user:"), "{redacted}");
        assert!(redacted.contains("@api.example.com"), "{redacted}");
        assert!(redacted.contains("model=foo"), "{redacted}");
        let token_only = redact_url("https://toksecret123@api.example.com/v1");
        assert!(!token_only.contains("toksecret123"), "{token_only}");
        assert!(token_only.contains("@api.example.com"), "{token_only}");
    }

    #[test]
    fn resolve_redirect_location_handles_relative_forms() {
        assert_eq!(
            resolve_redirect_location("http://127.0.0.1:8080/old/path?x=1", "/v1/models"),
            "http://127.0.0.1:8080/v1/models"
        );
        assert_eq!(
            resolve_redirect_location("http://127.0.0.1:8080/old", "//127.0.0.1:9090/v1/models"),
            "http://127.0.0.1:9090/v1/models"
        );
        assert_eq!(
            resolve_redirect_location("https://api.example.com/a/b", "next"),
            "https://api.example.com/a/next"
        );
        assert_eq!(
            resolve_redirect_location("https://api.example.com/a/b", "https://other.example.com/x"),
            "https://other.example.com/x"
        );
    }

    #[test]
    fn cross_port_redirect_strips_auth_from_body_and_custom_headers() {
        let sentinel = "sk-superai-test-sentinel-12345-fake";
        let (origin2, rx2, handle2) =
            start_http_server(vec![http_response("200 OK", &[], "{\"data\":[]}")]);
        let (origin1, rx1, handle1) = start_http_server(vec![http_response(
            "302 Found",
            &[format!("Location: {origin2}/v1/models")],
            "",
        )]);
        let provider = test_provider(&origin1, AuthStyle::Bearer);
        let mut probe = model_list_probe();
        probe.method = Some("POST".to_owned());
        probe.path_suffix = "/submit".to_owned();
        probe
            .headers
            .insert("X-Custom-Auth".to_owned(), "${AUTH}".to_owned());
        probe
            .headers
            .insert("X-Api-Key".to_owned(), "${AUTH}".to_owned());
        probe.body_template = Some("{\"k\":\"${AUTH}\"}".to_owned());
        let secret = RedactedString::new(sentinel);
        let result = execute_probe(&provider, &probe, &loopback_config(), Some(&secret));
        assert!(result.base.valid, "{}", result.base.reason);
        assert!(result.base.stripped_auth_on_redirect);
        let request1 = rx1.recv().unwrap();
        let request2 = rx2.recv().unwrap();
        assert!(
            request1.contains(sentinel),
            "first hop carries auth: {request1}"
        );
        assert!(
            !request2.contains(sentinel),
            "second hop must not carry the secret: {request2}"
        );
        let lower2 = request2.to_ascii_lowercase();
        assert!(!lower2.contains("x-custom-auth"), "{request2}");
        assert!(!lower2.contains("x-api-key"), "{request2}");
        assert!(!lower2.contains("authorization"), "{request2}");
        assert!(request2.contains("/v1/models"), "{request2}");
        handle1.join().unwrap();
        handle2.join().unwrap();
    }

    #[test]
    fn loopback_404_model_list_classifies_model_not_found() {
        let body = "{\"error\":{\"message\":\"model glm-9 not found\"}}";
        let (origin, _rx, handle) =
            start_http_server(vec![http_response("404 Not Found", &[], body)]);
        let provider = test_provider(&origin, AuthStyle::Bearer);
        let probe = model_list_probe();
        let result = execute_probe(&provider, &probe, &loopback_config(), None);
        assert!(!result.base.valid);
        assert_eq!(
            result.failure_class,
            Some(HealthFailureClass::ModelNotFound)
        );
        handle.join().unwrap();
    }

    #[test]
    fn loopback_relative_redirect_reaches_target() {
        let (origin, rx, handle) = start_http_server(vec![
            http_response("302 Found", &["Location: /v1/models".to_owned()], ""),
            http_response("200 OK", &[], "{\"data\":[]}"),
        ]);
        let provider = test_provider(&origin, AuthStyle::Bearer);
        let mut probe = model_list_probe();
        probe.path_suffix = "/old".to_owned();
        let result = execute_probe(&provider, &probe, &loopback_config(), None);
        assert!(result.base.valid, "{}", result.base.reason);
        let _first = rx.recv().unwrap();
        let second = rx.recv().unwrap();
        assert!(second.contains("/v1/models"), "{second}");
        handle.join().unwrap();
    }

    #[test]
    fn loopback_redirect_without_location_fails_cleanly() {
        let (origin, rx, handle) = start_http_server(vec![http_response("302 Found", &[], "")]);
        let provider = test_provider(&origin, AuthStyle::Bearer);
        let probe = model_list_probe();
        let result = execute_probe(&provider, &probe, &loopback_config(), None);
        assert!(!result.base.valid);
        assert_eq!(result.failure_class, Some(HealthFailureClass::Redirect));
        assert!(
            result.base.reason.contains("Location"),
            "{}",
            result.base.reason
        );
        handle.join().unwrap();
        let requests: Vec<String> = rx.into_iter().collect();
        assert_eq!(requests.len(), 1, "{requests:?}");
    }

    #[test]
    fn redact_headers_drops_auth() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_owned(),
            "Bearer sk-superai-test-sentinel-12345-fake".to_owned(),
        );
        headers.insert("x-api-key".to_owned(), "sk-live-abc".to_owned());
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        let redacted = redact_headers(&headers);
        assert_eq!(
            redacted.get("Authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            redacted.get("x-api-key").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            redacted.get("Content-Type").map(String::as_str),
            Some("application/json")
        );
        for v in redacted.values() {
            assert!(!v.contains("sk-superai-test-sentinel-12345-fake"));
        }
    }

    #[test]
    fn classify_via_mock_harness() {
        let cfg = HealthConfig::default();
        let prov = test_provider("https://api.example.com", AuthStyle::Bearer);

        let r429 = health_probe_with_mock(&prov, &cfg, 429, "rate limit exceeded", None);
        assert_eq!(r429.status, HealthStatus::RateLimited);
        assert!(!r429.valid);

        let r401 = health_probe_with_mock(&prov, &cfg, 401, "unauthorized", None);
        assert_eq!(r401.status, HealthStatus::AuthError);

        let tls = health_probe_with_mock(
            &prov,
            &cfg,
            200,
            "tls error certificate verify failed",
            None,
        );
        assert_eq!(tls.status, HealthStatus::TlsError);

        let ok = health_probe_with_mock(&prov, &cfg, 200, "all good", None);
        assert_eq!(ok.status, HealthStatus::Healthy);
        assert!(ok.valid);

        let oversized_body = "x".repeat(cfg.max_bytes + 1);
        let over = health_probe_with_mock(&prov, &cfg, 200, &oversized_body, None);
        assert_eq!(over.status, HealthStatus::Oversized);
        assert!(!over.valid);
    }

    #[test]
    fn redirect_strips_auth_cross_host() {
        let cfg = HealthConfig::default();
        let prov = test_provider("https://api.example.com", AuthStyle::Bearer);
        let target_cross = "https://evil.example.com/other";
        let res = health_probe_with_mock(&prov, &cfg, 302, "redirect", Some(target_cross));
        assert!(res.stripped_auth_on_redirect, "cross-host should strip");
        assert_eq!(redact_url(target_cross), "https://evil.example.com/other");

        let same_host = "https://api.example.com/other";
        let res2 = health_probe_with_mock(&prov, &cfg, 302, "redirect", Some(same_host));
        assert!(!res2.stripped_auth_on_redirect);
    }

    #[test]
    fn sentinel_never_in_reason() {
        let cfg = HealthConfig::default();
        let prov = test_provider("https://api.example.com", AuthStyle::Bearer);
        let sentinel = "sk-superai-test-sentinel-12345-fake";
        let body_with_sentinel = format!("error with {sentinel} leaked");
        let res = health_probe_with_mock(&prov, &cfg, 200, &body_with_sentinel, None);
        assert!(
            !res.reason.contains(sentinel),
            "reason leaked sentinel: {}",
            res.reason
        );
        let prov_sentinel = test_provider(
            &format!("https://api.example.com?api_key={sentinel}"),
            AuthStyle::Bearer,
        );
        let res2 = health_probe(&prov_sentinel, &cfg);
        assert!(!res2.base_url_redacted.contains(sentinel));
        assert!(res2.base_url_redacted.contains("[REDACTED]") || !res2.valid);
    }

    fn model_list_probe() -> ProbeDefinition {
        ProbeDefinition {
            id: "models".to_owned(),
            kind: HealthProbeKind::ModelList,
            path_suffix: "/v1/models".to_owned(),
            method: Some("GET".to_owned()),
            headers: BTreeMap::new(),
            body_template: None,
            uses_auth: true,
            timeout_ms: Some(5000),
            max_response_bytes: Some(4096),
            accepted_status: vec![200],
            body_contains: Some("data".to_owned()),
            allow_private_network: false,
            rate_cost_warning: Some("counted against limits".to_owned()),
        }
    }

    #[test]
    fn derive_probe_url_joins_and_validates() {
        let probe = model_list_probe();
        let url = derive_probe_url("https://api.example.com/", &probe).unwrap();
        assert_eq!(url, "https://api.example.com/v1/models");
        let mut p2 = probe.clone();
        p2.path_suffix = "/a/b/c".to_owned();
        assert_eq!(
            derive_probe_url("https://api.example.com", &p2).unwrap(),
            "https://api.example.com/a/b/c"
        );
        // Non-http kinds ignore the suffix (TCP connect derives host:port).
        let mut tcp = probe.clone();
        tcp.kind = HealthProbeKind::TcpConnect;
        tcp.path_suffix = String::new();
        assert_eq!(
            derive_probe_url("http://localhost:11434", &tcp).unwrap(),
            "http://localhost:11434"
        );
        let mut bad = probe.clone();
        bad.path_suffix = "v1/models".to_owned();
        assert!(derive_probe_url("https://api.example.com", &bad).is_err());
        let mut q = probe;
        q.path_suffix = "/v1/models?api_key=1".to_owned();
        let err = derive_probe_url("https://api.example.com", &q)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not contain"), "got: {err}");
    }

    #[test]
    fn build_probe_headers_auth_styles_and_placeholders() {
        let sentinel = "sk-superai-test-sentinel-12345-fake";
        let secret = RedactedString::new(sentinel);
        let mut probe = model_list_probe();
        probe
            .headers
            .insert("X-Custom".to_owned(), "literal".to_owned());
        probe
            .headers
            .insert("X-Auth-Template".to_owned(), "${AUTH}".to_owned());

        let mut prov = test_provider("https://api.example.com", AuthStyle::Bearer);
        prov.id = ProviderId::new("bearer-prov").unwrap();
        let headers = build_probe_headers(&prov, &probe, Some(&secret)).unwrap();
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some(format!("Bearer {sentinel}").as_str())
        );
        assert_eq!(headers.get("X-Custom").map(String::as_str), Some("literal"));
        // ${AUTH} placeholder resolves to the raw key on the wire map only.
        assert_eq!(
            headers.get("X-Auth-Template").map(String::as_str),
            Some(sentinel)
        );
        let redacted = redact_headers(&headers);
        assert!(!format!("{redacted:?}").contains(sentinel));

        let mut xprov = test_provider("https://api.example.com", AuthStyle::XApiKey);
        xprov.id = ProviderId::new("xkey-prov").unwrap();
        let headers = build_probe_headers(&xprov, &probe, Some(&secret)).unwrap();
        assert_eq!(headers.get("x-api-key").map(String::as_str), Some(sentinel));
        assert!(!headers.contains_key("Authorization"));

        // ${AUTH} without a supplied key fails closed BEFORE network.
        let err = build_probe_headers(&prov, &probe, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no key was supplied"), "got: {err}");

        let mut weird = probe.clone();
        weird
            .headers
            .insert("X-Env".to_owned(), "${SOMETHING}".to_owned());
        let err = build_probe_headers(&prov, &weird, Some(&secret))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsupported placeholder"), "got: {err}");

        // CRLF in a header name or value is header injection: refused before
        // any request exists.
        let mut injected = probe;
        injected.headers.insert(
            "X-Injected".to_owned(),
            "value\r\nAuthorization: Bearer evil".to_owned(),
        );
        let err = build_probe_headers(&prov, &injected, Some(&secret))
            .unwrap_err()
            .to_string();
        assert!(err.contains("control characters"), "got: {err}");
    }

    #[test]
    fn execute_probe_guards_reject_before_any_network() {
        let cfg = HealthConfig::default();
        let probe = model_list_probe();
        let secret = RedactedString::new("sk-superai-test-sentinel-12345-fake");

        // Unsupported scheme fails closed without I/O.
        let ftp = test_provider("ftp://files.example.com", AuthStyle::Bearer);
        let res = execute_probe(&ftp, &probe, &cfg, Some(&secret));
        assert!(!res.base.valid);
        assert_eq!(res.failure_class, Some(HealthFailureClass::Network));
        assert!(
            res.base.reason.contains("https://"),
            "got: {}",
            res.base.reason
        );

        // file:// never reaches the transport.
        let file = test_provider("file:///etc/passwd", AuthStyle::Bearer);
        let res = execute_probe(&file, &probe, &cfg, Some(&secret));
        assert!(!res.base.valid);

        let local = test_provider("http://localhost:8080", AuthStyle::Bearer);
        let res = execute_probe(&local, &probe, &cfg, Some(&secret));
        assert!(!res.base.valid);
        assert!(
            res.base.reason.contains("local intent"),
            "got: {}",
            res.base.reason
        );

        let http = test_provider("http://api.example.com", AuthStyle::Bearer);
        let res = execute_probe(&http, &probe, &cfg, Some(&secret));
        assert!(!res.base.valid);
        assert!(
            res.base.reason.contains("local intent"),
            "got: {}",
            res.base.reason
        );

        // Out-of-bounds probe timeout fails closed before I/O.
        let mut slow = probe.clone();
        slow.timeout_ms = Some(500);
        let https = test_provider("https://api.example.com", AuthStyle::Bearer);
        let res = execute_probe(&https, &slow, &cfg, Some(&secret));
        assert!(!res.base.valid);
        assert!(
            res.base.reason.contains("timeout"),
            "got: {}",
            res.base.reason
        );

        let mut needs_key = probe;
        needs_key
            .headers
            .insert("X-Auth-Template".to_owned(), "${AUTH}".to_owned());
        let res = execute_probe(&https, &needs_key, &cfg, None);
        assert!(!res.base.valid);
        assert!(res.base.reason.contains("no key was supplied"));

        // No secret ever appears in any result rendering.
        let dumped = format!("{res:?}");
        assert!(!dumped.contains("sk-superai-test-sentinel-12345-fake"));
    }

    #[test]
    fn classify_probe_response_predicates() {
        let probe = model_list_probe();
        let (valid, status, _) = classify_probe_response(&probe, 200, r#"{"data": []}"#);
        assert!(valid);
        assert_eq!(status, HealthStatus::Healthy);
        let (valid, _, reason) = classify_probe_response(&probe, 200, r#"{"oops": []}"#);
        assert!(!valid);
        assert!(reason.contains("schema mismatch"), "got: {reason}");
        assert_eq!(
            response_failure_class(&probe, 401, ""),
            HealthFailureClass::Auth
        );
        assert_eq!(
            response_failure_class(&probe, 429, ""),
            HealthFailureClass::RateLimit
        );
        assert_eq!(
            response_failure_class(&probe, 503, ""),
            HealthFailureClass::Server
        );
        assert_eq!(
            response_failure_class(&probe, 404, "model glm-9 not found"),
            HealthFailureClass::ModelNotFound
        );
        let mut status_probe = probe;
        status_probe.kind = HealthProbeKind::HttpStatus;
        assert_eq!(
            response_failure_class(&status_probe, 404, "model glm-9 not found"),
            HealthFailureClass::Network
        );
    }

    #[test]
    fn failure_class_display_is_stable() {
        assert_eq!(HealthFailureClass::Dns.to_string(), "dns");
        assert_eq!(
            HealthFailureClass::ModelNotFound.to_string(),
            "model_not_found"
        );
    }

    #[test]
    fn timeout_bounded_in_probe() {
        let prov = test_provider("https://api.example.com", AuthStyle::Bearer);
        let bad_cfg = HealthConfig {
            timeout: Duration::from_millis(10),
            ..HealthConfig::default()
        };
        let res = health_probe(&prov, &bad_cfg);
        assert!(!res.valid);
        assert!(res.reason.to_ascii_lowercase().contains("timeout"));
        assert_eq!(res.status, HealthStatus::Timeout);
    }

    #[test]
    fn local_gateway_probe_allows_only_plain_http_on_loopback() {
        let cfg = HealthConfig::default();
        let mut probe = model_list_probe();
        probe.uses_auth = false;

        let mut gw = test_provider(
            "http://127.0.0.1:3456/providers/alpha/v1",
            AuthStyle::Bearer,
        );
        gw.local_gateway = true;

        let ok = health_probe(&gw, &cfg);
        assert!(ok.valid, "{}", ok.reason);
        assert!(!ok.allow_private_network);
        assert!(
            validate_execution_url(
                "http://127.0.0.1:3456/providers/alpha/v1/models",
                &gw,
                &probe,
                &cfg
            )
            .is_ok()
        );
        assert!(validate_execution_url("http://127.0.0.1/models", &gw, &probe, &cfg).is_ok());

        for refused in [
            "https://127.0.0.1:3456/providers/alpha/v1/models",
            "http://127.0.0.2:3456/hop",
            "http://10.255.255.1:9/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
            "http://localhost:3456/v1/models",
            "http://[::1]:3456/v1/models",
            "http://127.1:3456/v1/models",
            "http://2130706433:3456/v1/models",
            "http://user@127.0.0.1:3456/v1/models",
            "http://127.0.0.1\\@evil.example/v1/models",
            "http://127.0.0.1:0/v1/models",
            "http://127.0.0.1:080/v1/models",
            "https://api.example.com/v1/models",
        ] {
            let err = validate_execution_url(refused, &gw, &probe, &cfg)
                .expect_err("{refused} must be refused for local_gateway");
            assert!(err.to_string().contains("127.0.0.1"), "{refused}: {err}");

            let mut moved = gw.clone();
            moved.base_url = refused.to_owned();
            let res = health_probe(&moved, &cfg);
            assert!(!res.valid, "{refused} must fail health_probe");
        }

        let unmarked = test_provider(
            "http://127.0.0.1:3456/providers/alpha/v1",
            AuthStyle::Bearer,
        );
        assert!(!health_probe(&unmarked, &cfg).valid);
        assert!(
            validate_execution_url(
                "http://127.0.0.1:3456/providers/alpha/v1/models",
                &unmarked,
                &probe,
                &cfg,
            )
            .is_err()
        );
    }
}
