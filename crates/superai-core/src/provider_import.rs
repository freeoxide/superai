//! Importing a provider definition from a running llmproxy into `~/.superai/providers`:
//! one bounded GET of a loopback gateway's model list, storing no credential.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use superai_config::document::DocumentKind;
use superai_config::snapshot::snapshot;
use superai_config::transaction::commit_file_expecting;

use crate::error::{CoreError, RedactedString};
use crate::health::{DEFAULT_TIMEOUT, HealthProbeKind, MAX_RESPONSE_BYTES};
use crate::ids::ProviderId;
use crate::provider::{
    AuthStyle, EndpointVariant, ModelInfo, ModelLimits, ModelStatus, ProbeDefinition, Protocol,
    ProviderDefinition, is_env_var_identifier, load_all_providers, user_providers_dir,
    validate_no_duplicates,
};
use crate::template_fetch::{BoundedFetch, USER_AGENT};

/// Longest provider name accepted, so the id stays a short file name.
const MAX_NAME_LEN: usize = 64;

/// Why an import refused or failed. No variant carries a credential, the
/// gateway address as given, or text from the body.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The address is not plain http on `127.0.0.1`, or carries a path,
    /// userinfo, query or fragment.
    #[error("gateway refused: {reason}")]
    Gateway {
        /// What is wrong with it.
        reason: String,
    },
    /// The provider name cannot be a route segment, an id and a file name.
    #[error("provider name {name:?} refused: {reason}")]
    Name {
        /// The name as given, escaped.
        name: String,
        /// What is wrong with it.
        reason: String,
    },
    /// The variable name is not a plain identifier a harness can substitute.
    #[error("env var name {name:?} is not a plain identifier")]
    EnvVar {
        /// The name as given, escaped.
        name: String,
    },
    /// The gateway did not answer in time or could not be reached.
    #[error("gateway unreachable: {reason}")]
    Unreachable {
        /// Transport failure.
        reason: String,
    },
    /// The gateway answered with a redirect; the import follows none.
    #[error("gateway answered {status}, a redirect; the import follows none")]
    Redirect {
        /// Status code it answered with.
        status: u16,
    },
    /// The gateway wants a client key, and the import sends none.
    #[error("gateway answered 401: it wants a client key, and the import sends none")]
    ClientKeyRequired,
    /// The client key as given cannot go in an Authorization header.
    #[error("client key refused: {reason}")]
    ClientKey {
        /// What is wrong with it; static text, never any part of the key.
        reason: String,
    },
    /// The gateway answered 401 to the client key it was given.
    #[error("gateway answered 401: the client key was refused")]
    ClientKeyRejected,
    /// Any other answer that is not a success.
    #[error("gateway answered http {status}")]
    Status {
        /// Status code it answered with.
        status: u16,
    },
    /// The model list is larger than the cap.
    #[error("model list exceeds {max_bytes} bytes")]
    TooLarge {
        /// Cap that was exceeded.
        max_bytes: usize,
    },
    /// The body is not the gateway's model list.
    #[error("body is not a model list: {reason}")]
    NotAModelList {
        /// Error category and position; never text from the body.
        reason: String,
    },
    /// Every model was dropped, or the gateway lists none.
    #[error("gateway lists no model to import")]
    NoModels,
    /// A definition of this id is stored already; an import never writes over a file.
    #[error("provider `{id}` is imported already, at {path}")]
    AlreadyImported {
        /// Id of the stored definition.
        id: String,
        /// Where it is stored.
        path: String,
    },
    /// Validating the definition, loading the stored ones or writing the file failed.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// What an import left behind.
#[derive(Debug)]
pub struct ImportedProvider {
    /// The file the definition was stored in.
    pub path: PathBuf,
    /// The definition as stored.
    pub provider: ProviderDefinition,
    /// Each model left out of the catalog with its reason; ids are escaped.
    pub dropped: Vec<String>,
}

/// Optional client key for a gateway in client-keys mode; sent only as a
/// bearer header on the loopback GET and never stored.
#[derive(Debug, Default)]
pub struct ImportOptions {
    /// The client key, when the gateway wants one.
    pub client_key: Option<RedactedString>,
}

/// Import the provider `name` that the llmproxy on loopback origin `gateway` serves, with one
/// GET, as `llmproxy-<name>` under `<home>/.superai/providers`; `env_var` names the key variable.
pub fn import_provider(
    gateway: &str,
    name: &str,
    env_var: &str,
    home: &Path,
) -> Result<ImportedProvider, ImportError> {
    import_provider_with_options(gateway, name, env_var, home, ImportOptions::default())
}

/// [`import_provider`] with `options`; a client key is validated before any
/// request and goes only in the Authorization header of the loopback GET.
pub fn import_provider_with_options(
    gateway: &str,
    name: &str,
    env_var: &str,
    home: &Path,
    options: ImportOptions,
) -> Result<ImportedProvider, ImportError> {
    let ImportOptions { client_key } = options;
    if let Some(key) = &client_key {
        validate_client_key(key.expose_secret())?;
    }
    let url = ModelsUrl::parse(gateway, name)?;
    if !is_env_var_identifier(env_var) {
        return Err(ImportError::EnvVar {
            name: env_var.to_owned(),
        });
    }
    let bytes = get_model_list(
        &url,
        &BoundedFetch {
            max_bytes: MAX_RESPONSE_BYTES,
            timeout: DEFAULT_TIMEOUT,
        },
        client_key.as_ref(),
    )?;
    let list: ModelList =
        serde_json::from_slice(&bytes).map_err(|e| ImportError::NotAModelList {
            reason: shape_reason(&e),
        })?;
    let catalog = catalog(list.data)?;
    let provider = definition(&url, env_var, &catalog, client_key.is_some())?;
    provider.validate()?;
    let path = store(&provider, home)?;
    Ok(ImportedProvider {
        path,
        provider,
        dropped: catalog.dropped,
    })
}

/// The one URL an import reads: a loopback origin, then `/providers/<name>/v1/models`. It exists
/// only through [`ModelsUrl::parse`], which refuses every other shape.
#[derive(Debug)]
struct ModelsUrl {
    /// Plain http on `127.0.0.1`, with no userinfo, query or fragment; a host that merely
    /// starts with `127.0.0.1` is a DNS name, not loopback.
    origin: String,
    /// The provider, as the gateway spells its route.
    name: String,
}

impl ModelsUrl {
    /// `gateway` is the origin the gateway listens on, `name` the provider to read.
    fn parse(gateway: &str, name: &str) -> Result<Self, ImportError> {
        if let Some(reason) = name_flaw(name) {
            return Err(ImportError::Name {
                name: name.to_owned(),
                reason,
            });
        }
        if let Err(e) = ProviderId::new(&format!("llmproxy-{name}")) {
            return Err(ImportError::Name {
                name: name.to_owned(),
                reason: e.to_string(),
            });
        }
        let path = format!("providers/{name}/v1/models");
        let url = format!("{}/{path}", gateway.trim_end_matches('/'));
        let (origin, found) = split_loopback_url(&url)?;
        if found != path {
            return Err(ImportError::Gateway {
                reason: "must be an origin with no path, query or fragment".to_owned(),
            });
        }
        Ok(Self {
            origin,
            name: name.to_owned(),
        })
    }

    fn url(&self) -> String {
        format!("{}/providers/{}/v1/models", self.origin, self.name)
    }
}

/// The loopback origin of `url`, and what follows it. `127.0.0.1` only: the definition
/// validators refuse a bracketed host, so `[::1]` could not be stored.
fn split_loopback_url(url: &str) -> Result<(String, &str), ImportError> {
    let refused = |reason: &str| ImportError::Gateway {
        reason: reason.to_owned(),
    };
    let not_loopback = || refused("must be plain http on 127.0.0.1");
    if url
        .chars()
        .any(|c| char::is_control(c) || char::is_whitespace(c))
    {
        return Err(refused("must not contain whitespace or control characters"));
    }
    let rest = url.strip_prefix("http://").ok_or_else(not_loopback)?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.contains(['@', '?', '#', '\\']) {
        return Err(refused("must carry no userinfo, query or fragment"));
    }
    let bad_port = || refused("port must be 1..=65535");
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host != "127.0.0.1" {
        return Err(not_loopback());
    }
    if let Some(port) = port
        && (port.is_empty()
            || port.starts_with('0')
            || !port.bytes().all(|b| b.is_ascii_digit())
            || !matches!(port.parse::<u16>(), Ok(n) if n > 0))
    {
        return Err(bad_port());
    }
    Ok((format!("http://{authority}"), path))
}

/// Why `name` cannot be a route segment, an id and a file name.
fn name_flaw(name: &str) -> Option<String> {
    if name.is_empty() {
        Some("must not be empty".to_owned())
    } else if name.len() > MAX_NAME_LEN {
        Some(format!("is longer than {MAX_NAME_LEN} characters"))
    } else if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        Some("may hold only lowercase letters, digits, `-` and `_`".to_owned())
    } else {
        None
    }
}

/// A key that cannot go in an Authorization header is refused here, before
/// any request; the reason is static text and never echoes the key.
fn validate_client_key(key: &str) -> Result<(), ImportError> {
    let refused = |reason: &str| ImportError::ClientKey {
        reason: reason.to_owned(),
    };
    if key.len() > 4096 {
        return Err(refused("client key exceeds 4096 bytes"));
    }
    if key.trim().is_empty() {
        return Err(refused("client key must not be empty"));
    }
    if key != key.trim() {
        return Err(refused(
            "client key must not have leading or trailing whitespace",
        ));
    }
    if !key.is_ascii() {
        return Err(refused("client key must be ASCII"));
    }
    if key.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(refused(
            "client key must not contain whitespace or control characters",
        ));
    }
    Ok(())
}

/// One bounded GET; a client key, when given, goes only in its Authorization
/// header. Every status comes back as a response, so a 401 can name the key.
fn get_model_list(
    url: &ModelsUrl,
    limits: &BoundedFetch,
    client_key: Option<&RedactedString>,
) -> Result<Vec<u8>, ImportError> {
    let too_large = || ImportError::TooLarge {
        max_bytes: limits.max_bytes,
    };
    let mut request = agent(limits.timeout).get(url.url().as_str());
    if let Some(key) = client_key {
        request = request.header("Authorization", format!("Bearer {}", key.expose_secret()));
    }
    let mut response = request.call().map_err(|e| ImportError::Unreachable {
        reason: format!("{e}"),
    })?;
    let status = response.status().as_u16();
    if status == 401 {
        return Err(if client_key.is_some() {
            ImportError::ClientKeyRejected
        } else {
            ImportError::ClientKeyRequired
        });
    }
    if (300..400).contains(&status) {
        return Err(ImportError::Redirect { status });
    }
    if !(200..300).contains(&status) {
        return Err(ImportError::Status { status });
    }
    if let Some(len) = content_length(response.headers())
        && len > limits.max_bytes
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    let reader = response.body_mut().as_reader();
    let mut limited = reader.take(limits.max_bytes as u64 + 1);
    limited
        .read_to_end(&mut body)
        .map_err(|e| ImportError::Unreachable {
            reason: format!("read failed: {e}"),
        })?;
    if body.len() > limits.max_bytes {
        return Err(too_large());
    }
    Ok(body)
}

fn agent(timeout: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        // A proxy named in the environment would take the loopback request off this machine.
        .proxy(None)
        .user_agent(USER_AGENT)
        .build();
    ureq::Agent::new_with_config(config)
}

fn content_length(headers: &ureq::http::HeaderMap) -> Option<usize> {
    headers
        .get("Content-Length")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse().ok())
}

/// serde's message quotes body values; only the category and position survive.
fn shape_reason(error: &serde_json::Error) -> String {
    format!(
        "{:?} error at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    )
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<Card>,
}

#[derive(Deserialize)]
struct Card {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    context_length: Option<u32>,
}

struct Catalog {
    models: Vec<ModelInfo>,
    dropped: Vec<String>,
}

fn catalog(cards: Vec<Card>) -> Result<Catalog, ImportError> {
    let mut kept: Vec<Card> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut dropped = Vec::new();
    for card in cards {
        let flaw = if card.id.trim().is_empty() {
            "is blank"
        } else if card.id.chars().any(char::is_control) {
            "contains a control character"
        } else if !seen.insert(card.id.to_lowercase()) {
            "is listed twice"
        } else {
            kept.push(card);
            continue;
        };
        dropped.push(format!("model {:?} {flaw}", card.id));
    }
    if kept.is_empty() {
        return Err(ImportError::NoModels);
    }
    let models = kept
        .into_iter()
        .map(|card| ModelInfo {
            display_name: card
                .display_name
                .filter(|name| !name.trim().is_empty() && !name.chars().any(char::is_control)),
            limits: ModelLimits {
                context_tokens: card.context_length.filter(|n| *n > 0).map(u64::from),
                ..ModelLimits::default()
            },
            id: card.id,
            status: ModelStatus::Active,
            alias: None,
            health_eligible: true,
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            supports_tools: false,
            supports_reasoning: false,
        })
        .collect();
    Ok(Catalog { models, dropped })
}

fn definition(
    url: &ModelsUrl,
    env_var: &str,
    catalog: &Catalog,
    uses_auth: bool,
) -> Result<ProviderDefinition, ImportError> {
    let name = url.name.as_str();
    let messages_base = format!("{}/providers/{name}", url.origin);
    let openai_base = format!("{messages_base}/v1");
    let variant = |name: &str, base_url: &str, protocol: Protocol| EndpointVariant {
        name: name.to_owned(),
        base_url: base_url.to_owned(),
        protocols: vec![protocol],
    };
    let endpoints = vec![
        variant("anthropic", &messages_base, Protocol::Anthropic),
        variant("responses", &openai_base, Protocol::OpenAiResponses),
    ];
    let mut provider =
        ProviderDefinition::new(ProviderId::new(&format!("llmproxy-{name}"))?, openai_base);
    provider.display_name = String::from(name);
    provider.protocol = Protocol::OpenAiChat;
    provider.auth_style = AuthStyle::Bearer;
    provider.auth.env_var_names = vec![env_var.to_owned()];
    provider.local_gateway = true;
    catalog.models.clone_into(&mut provider.model_list);
    provider.endpoints = endpoints;
    provider.verified_at = import_day();
    provider.health_probes = vec![model_list_probe(uses_auth)];
    Ok(provider)
}

fn model_list_probe(uses_auth: bool) -> ProbeDefinition {
    ProbeDefinition {
        id: "model-list".to_owned(),
        kind: HealthProbeKind::ModelList,
        path_suffix: "/models".to_owned(),
        method: Some("GET".to_owned()),
        headers: BTreeMap::new(),
        body_template: None,
        uses_auth,
        timeout_ms: None,
        max_response_bytes: None,
        accepted_status: vec![200],
        body_contains: Some("data".to_owned()),
        allow_private_network: false,
        rate_cost_warning: None,
    }
}

/// The UTC day of the import, `YYYY-MM-DD`.
fn import_day() -> Option<String> {
    crate::registry::now_iso8601()
        .get(..10)
        .map(ToOwned::to_owned)
}

/// Store the definition as `<home>/.superai/providers/<id>.json`, never over a file that is
/// there and never beside one it would duplicate: either leaves a catalog that refuses to load.
fn store(provider: &ProviderDefinition, home: &Path) -> Result<PathBuf, ImportError> {
    let path = user_providers_dir(home).join(format!("{}.json", provider.id.as_str()));
    let seen = snapshot(&path);
    if seen.exists {
        return Err(ImportError::AlreadyImported {
            id: provider.id.to_string(),
            path: path.display().to_string(),
        });
    }
    let mut all = load_all_providers(Some(home))?;
    all.push(provider.clone());
    validate_no_duplicates(&all)?;
    let bytes = serde_json::to_vec_pretty(provider).map_err(|e| CoreError::Validation {
        field: "provider".to_owned(),
        reason: format!("cannot serialize the definition: {e}"),
    })?;
    commit_file_expecting(
        "provider-import",
        &path,
        &bytes,
        DocumentKind::StrictJson,
        Some(&seen),
    )
    .map_err(CoreError::Config)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use super::*;
    use superai_config::document::{EditOperation, Selector};

    use crate::adapters::claude_code::ClaudeCodeAdapter;
    use crate::adapters::opencode::OpenCodeAdapter;
    use crate::health::{HealthConfig, execute_probe};
    use crate::ids::{HarnessId, InstanceId, InstanceName};
    use crate::instance::Instance;
    use crate::lifecycle::{ReconfigureAction, ReconfigureRequest, reconfigure_with_home};
    use crate::paths::AbsolutePath;
    use crate::provider::load_user_providers;
    use crate::provider_render::{ProviderRender, RenderOutcome, render_provider_into_adapter};
    use crate::registry::{Registry, now_iso8601};
    use crate::state::{InstanceOrigin, Isolation, Ownership};
    use crate::test_util::temp_dir_unique;

    /// The routes of a model the gateway serves on every protocol.
    const ALL: &[&str] = &["messages", "chat_completions", "responses"];

    /// A gateway standing in on loopback: it records the head of each request,
    /// then answers it until the requests run out or the client hangs up.
    struct MockGateway {
        origin: String,
        heads: Arc<Mutex<Vec<String>>>,
    }

    impl MockGateway {
        /// Answers each of `connections` requests with `response`.
        fn start(response: String, connections: usize) -> Self {
            Self::serving(connections, move |stream| {
                stream.write_all(response.as_bytes())
            })
        }

        /// Answers one request with a 200 that never ends.
        fn endless() -> Self {
            Self::serving(1, endless)
        }

        fn serving(
            connections: usize,
            answer: impl Fn(&mut TcpStream) -> std::io::Result<()> + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let heads = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&heads);
            std::thread::spawn(move || listen(listener, connections, answer, recorded));
            Self { origin, heads }
        }

        /// Answers 401 unless a request head carries `Authorization: Bearer <expected>`.
        fn conditional(expected: &str, ok_response: String, connections: usize) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let heads = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&heads);
            let needle = format!("authorization: bearer {}", expected.to_ascii_lowercase());
            std::thread::spawn(move || {
                listen_conditional(&listener, connections, &needle, &ok_response, &recorded);
            });
            Self { origin, heads }
        }

        fn heads(&self) -> Vec<String> {
            self.heads.lock().unwrap().clone()
        }
    }

    /// Answer `connections` requests with `answer`, recording each head.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the serving thread owns these for as long as it runs"
    )]
    fn listen<A>(
        listener: TcpListener,
        connections: usize,
        answer: A,
        heads: Arc<Mutex<Vec<String>>>,
    ) where
        A: Fn(&mut TcpStream) -> std::io::Result<()>,
    {
        for mut stream in listener.incoming().take(connections).flatten() {
            heads.lock().unwrap().push(read_head(&mut stream));
            // A client that stopped reading at the byte cap hangs up early.
            if let Err(e) = answer(&mut stream) {
                eprintln!("mock gateway: answer cut short: {e}");
                return;
            }
        }
    }

    /// Answer `connections` requests, 200 only where the head carries `needle`.
    fn listen_conditional(
        listener: &TcpListener,
        connections: usize,
        needle: &str,
        ok_response: &str,
        heads: &Mutex<Vec<String>>,
    ) {
        for mut stream in listener.incoming().take(connections).flatten() {
            let head = read_head(&mut stream);
            let accepted = head.to_ascii_lowercase().contains(needle);
            heads.lock().unwrap().push(head);
            let refused = answer("401 Unauthorized", &["Content-Length: 0"], "");
            let response = if accepted { ok_response } else { &refused };
            if let Err(e) = stream.write_all(response.as_bytes()) {
                eprintln!("mock gateway: answer cut short: {e}");
                return;
            }
        }
    }

    /// A 200 with no length header and no end: it goes on until the client
    /// hangs up.
    fn endless(stream: &mut TcpStream) -> std::io::Result<()> {
        stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")?;
        loop {
            stream.write_all(&[b' '; 8192])?;
        }
    }

    fn read_head(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 16_384 {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    fn answer(status: &str, headers: &[&str], body: &str) -> String {
        let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        for header in headers {
            head.push_str(header);
            head.push_str("\r\n");
        }
        format!("{head}\r\n{body}")
    }

    fn ok(body: &str) -> String {
        answer(
            "200 OK",
            &[&format!("Content-Length: {}", body.len())],
            body,
        )
    }

    /// A model list in the shape the gateway serves it.
    fn model_list(cards: &Value) -> String {
        json!({
            "object": "list",
            "data": cards,
            "has_more": false,
            "first_id": null,
            "last_id": null,
        })
        .to_string()
    }

    /// One card as the gateway lists it.
    fn card(id: &str, supports: &[&str], context_length: Option<u32>) -> Value {
        json!({
            "id": id,
            "object": "model",
            "created": 0,
            "owned_by": "alpha",
            "type": "model",
            "created_at": null,
            "supports": supports,
            "context_length": context_length,
        })
    }

    /// The provider `alpha` imported from a gateway that lists two models on
    /// every protocol, with room for `connections` requests in all.
    fn imported(home: &Path, connections: usize) -> (MockGateway, ImportedProvider) {
        let gateway = MockGateway::start(
            ok(&model_list(&json!([
                card("claude-sonnet-4", ALL, Some(200_000)),
                card("gpt-5.1", ALL, None),
            ]))),
            connections,
        );
        let imported =
            import_provider(&gateway.origin, "alpha", "LLMPROXY_ALPHA_KEY", home).unwrap();
        (gateway, imported)
    }

    /// Every file under `<home>/.superai/providers`.
    fn stored(home: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(user_providers_dir(home))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn instance_in(dir: &Path, harness: &str) -> Instance {
        let root = dir.join(harness);
        std::fs::create_dir_all(&root).unwrap();
        Instance {
            id: InstanceId::new(&format!("id-{harness}")).unwrap(),
            name: InstanceName::new(harness).unwrap(),
            harness: HarnessId::new(harness).unwrap(),
            config_root: AbsolutePath::from_path(&root).unwrap(),
            binary: None,
            wrapper: None,
            isolation: Isolation::RelocatedRoot,
            origin: InstanceOrigin::Created,
            ownership: Ownership::SuperaiCreated,
            template: None,
            created_at: "2026-11-29T12:00:00Z".to_owned(),
            adapter_revision: "0.1.0".to_owned(),
        }
    }

    /// The value a render sets at `selector`, when it sets one.
    fn set_value<'a>(render: &'a ProviderRender, selector: &str) -> Option<&'a Value> {
        render
            .operations
            .iter()
            .find_map(|op| match (&op.kind, op.selector()) {
                (EditOperation::Set { value, .. }, Selector::Key(key)) if key == selector => {
                    Some(value)
                }
                _ => None,
            })
    }

    /// The leaves a render merges into the entry at `selector`.
    fn merged<'a>(
        render: &'a ProviderRender,
        selector: &str,
    ) -> Option<&'a serde_json::Map<String, Value>> {
        render
            .operations
            .iter()
            .find_map(|op| match (&op.kind, op.selector()) {
                (EditOperation::Merge { value, .. }, Selector::Key(key)) if key == selector => {
                    value.as_object()
                }
                _ => None,
            })
    }

    /// A gateway listing two sound models and two ids to drop, with the provider `alpha`
    /// imported from it through an origin that carries a trailing slash.
    fn imported_with_drops(home: &Path) -> (MockGateway, ImportedProvider) {
        let gateway = MockGateway::start(
            ok(&model_list(&json!([
                card("claude-sonnet-4", ALL, Some(200_000)),
                { "id": "claude-sonnet-4", "supports": ["messages"], "context_length": 10 },
                { "id": "bad\u{7}id", "supports": ["messages"], "context_length": null },
                card("gpt-5.1", ALL, Some(0)),
            ]))),
            1,
        );
        let imported = import_provider(
            &format!("{}/", gateway.origin),
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            home,
        )
        .unwrap();
        (gateway, imported)
    }

    /// The ids worth dropping are named in the report, and what is left becomes the catalog.
    #[test]
    fn an_import_names_the_ids_it_drops_and_keeps_the_rest() {
        let home = temp_dir_unique("provider-import-drops");
        let (_, imported) = imported_with_drops(&home);
        assert_eq!(
            imported.path,
            home.join(".superai")
                .join("providers")
                .join("llmproxy-alpha.json")
        );
        assert_eq!(
            imported.dropped,
            [
                "model \"claude-sonnet-4\" is listed twice",
                "model \"bad\\u{7}id\" contains a control character",
            ]
        );
        let ids: Vec<&str> = imported
            .provider
            .model_list
            .iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["claude-sonnet-4", "gpt-5.1"]);
        let windows: Vec<Option<u64>> = imported
            .provider
            .model_list
            .iter()
            .map(|model| model.limits.context_tokens)
            .collect();
        assert_eq!(windows, [Some(200_000), None]);
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn the_stored_definition_loads_back_and_serves_all_three_protocols() {
        let home = temp_dir_unique("provider-import-store");
        let (gateway, imported) = imported_with_drops(&home);
        let provider = &imported.provider;
        let base = format!("{}/providers/alpha", gateway.origin);

        assert_eq!(provider.id.as_str(), "llmproxy-alpha");
        assert_eq!(provider.display_name, "alpha");
        assert_eq!(provider.base_url, format!("{base}/v1"));
        assert_eq!(provider.protocol, Protocol::OpenAiChat);
        assert_eq!(provider.auth_style, AuthStyle::Bearer);
        assert_eq!(provider.auth.env_var_names, ["LLMPROXY_ALPHA_KEY"]);
        assert_eq!(provider.verified_at.as_deref(), now_iso8601().get(..10));
        let variants: Vec<(&str, &str)> = provider
            .endpoints
            .iter()
            .map(|variant| (variant.name.as_str(), variant.base_url.as_str()))
            .collect();
        let openai_base = format!("{base}/v1");
        assert_eq!(
            variants,
            [
                ("anthropic", base.as_str()),
                ("responses", openai_base.as_str())
            ]
        );
        assert_eq!(
            provider.endpoint_for_protocol(Protocol::Anthropic),
            Some(base.as_str())
        );
        assert_eq!(
            provider.endpoint_for_protocol(Protocol::OpenAiResponses),
            Some(openai_base.as_str())
        );
        assert!(provider.local_gateway);
        let [probe] = provider.health_probes.as_slice() else {
            panic!("one probe: {:?}", provider.health_probes);
        };
        assert!(!probe.allow_private_network && !probe.uses_auth);
        assert_eq!(probe.path_suffix, "/models");

        let head = &gateway.heads()[0];
        assert!(
            head.starts_with("GET /providers/alpha/v1/models HTTP/1.1"),
            "{head}"
        );
        assert!(
            !head.to_ascii_lowercase().contains("authorization"),
            "{head}"
        );

        let text = std::fs::read_to_string(&imported.path).unwrap();
        assert_eq!(
            serde_json::from_str::<ProviderDefinition>(&text).unwrap(),
            *provider
        );
        assert_eq!(
            load_user_providers(&home).unwrap(),
            std::slice::from_ref(provider)
        );
        assert!(
            load_all_providers(Some(&home))
                .unwrap()
                .iter()
                .any(|known| known == provider)
        );
        drop(std::fs::remove_dir_all(&home));
    }

    /// Claude Code appends `/v1/messages` itself, so it takes the base without `/v1`; `OpenCode`
    /// takes the `/v1` base and the variable's name. Neither gets a default model.
    #[test]
    fn the_stored_definition_renders_for_claude_code_and_opencode() {
        let home = temp_dir_unique("provider-import-render");
        let roots = temp_dir_unique("provider-import-render-roots");
        let (gateway, imported) = imported(&home, 1);
        let provider = &imported.provider;
        let base = format!("{}/providers/alpha", gateway.origin);

        let claude = ClaudeCodeAdapter::new().unwrap();
        let RenderOutcome::Supported(render) = render_provider_into_adapter(
            provider,
            None,
            &claude,
            &instance_in(&roots, "claude-code"),
        ) else {
            panic!("claude-code refused the definition");
        };
        assert_eq!(
            set_value(&render, "env.ANTHROPIC_BASE_URL"),
            Some(&Value::String(base.clone()))
        );
        assert!(
            set_value(&render, "env.ANTHROPIC_AUTH_TOKEN").is_none()
                && set_value(&render, "env.ANTHROPIC_API_KEY").is_none(),
            "a render names a variable; it writes no key"
        );
        assert!(
            set_value(&render, "model").is_none(),
            "the import names no default model"
        );

        let opencode = OpenCodeAdapter::new().unwrap();
        let RenderOutcome::Supported(render) = render_provider_into_adapter(
            provider,
            None,
            &opencode,
            &instance_in(&roots, "opencode"),
        ) else {
            panic!("opencode refused the definition");
        };
        let entry = merged(&render, "provider.llmproxy-alpha").unwrap();
        assert_eq!(entry["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(entry["name"], "alpha");
        let options = merged(&render, "provider.llmproxy-alpha.options").unwrap();
        assert_eq!(options["baseURL"], format!("{base}/v1"));
        assert_eq!(options["apiKey"], "{env:LLMPROXY_ALPHA_KEY}");
        drop(std::fs::remove_dir_all(&home));
        drop(std::fs::remove_dir_all(&roots));
    }

    /// `reconfigure` resolves the id from the home the definition is stored
    /// under, and from no other.
    #[test]
    fn reconfigure_accepts_an_imported_id_under_the_home_it_is_stored_in() {
        let tmp = temp_dir_unique("provider-import-reconfigure");
        let home = tmp.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let (gateway, _) = imported(&home, 1);
        let registry_path = tmp.join("registry.json");
        let mut registry = Registry::load(&registry_path).unwrap();
        registry.insert(instance_in(&tmp, "claude-code")).unwrap();
        registry.store(&registry_path).unwrap();
        let claude = ClaudeCodeAdapter::new().unwrap();
        let apply = ReconfigureRequest::new(vec![ReconfigureAction::ApplyProvider {
            provider: ProviderId::new("llmproxy-alpha").unwrap(),
        }]);

        let elsewhere = tmp.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let err = reconfigure_with_home(
            &registry_path,
            "claude-code",
            &claude,
            &apply,
            Some(&elsewhere),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not in the catalog"), "{err}");
        assert!(
            !tmp.join("claude-code").join("settings.json").exists(),
            "a refused preview writes nothing"
        );

        let result =
            reconfigure_with_home(&registry_path, "claude-code", &claude, &apply, Some(&home))
                .unwrap();
        assert!(result.success, "{:?}", result.diagnostics_redacted);
        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.join("claude-code").join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            settings["env"]["ANTHROPIC_BASE_URL"],
            format!("{}/providers/alpha", gateway.origin)
        );
        assert!(
            result
                .diagnostics_redacted
                .iter()
                .any(|line| line.contains("effective provider llmproxy-alpha, compat Compatible")),
            "{:?}",
            result.diagnostics_redacted
        );
        drop(std::fs::remove_dir_all(&tmp));
    }

    #[test]
    fn the_imported_probe_reaches_the_loopback_gateway() {
        let home = temp_dir_unique("provider-import-probe");
        let (gateway, imported) = imported(&home, 2);
        let [probe] = imported.provider.health_probes.as_slice() else {
            panic!("one probe: {:?}", imported.provider.health_probes);
        };

        let offline = crate::health::health_probe(&imported.provider, &HealthConfig::default());
        assert!(offline.valid, "{}", offline.reason);
        assert!(!offline.allow_private_network);

        let key = RedactedString::new("sentinel-key-9f3a");
        let result = execute_probe(
            &imported.provider,
            probe,
            &HealthConfig::default(),
            Some(&key),
        );
        assert!(result.base.valid, "{}", result.base.reason);
        assert!(!result.base.allow_private_network);
        let heads = gateway.heads();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(
            heads[1].starts_with("GET /providers/alpha/v1/models HTTP/1.1"),
            "{heads:?}"
        );
        assert!(!heads[1].contains("authorization"), "{heads:?}");
        assert!(!heads[1].contains("sentinel-key-9f3a"), "{heads:?}");
        drop(std::fs::remove_dir_all(&home));
    }

    /// Set in the child [`also_with_a_named_proxy`] spawns, so the child runs
    /// the test body instead of spawning again.
    const NAMED_PROXY_CHILD: &str = "SUPERAI_TEST_NAMED_PROXY_CHILD";

    /// Run the test named `test`, this caller by full name, once more in a
    /// child whose environment names `proxy`; the process's own stays as it is.
    fn also_with_a_named_proxy(test: &'static str, proxy: &str) {
        if std::env::var_os(NAMED_PROXY_CHILD).is_some() {
            return;
        }
        let mut command = std::process::Command::new(
            std::env::current_exe().unwrap_or_else(|e| panic!("current exe: {e}")),
        );
        command.arg("--exact").arg(test).env(NAMED_PROXY_CHILD, "1");
        // A NO_PROXY naming loopback would excuse the proxy and hide a regression.
        for name in ["NO_PROXY", "no_proxy"] {
            command.env_remove(name);
        }
        for name in [
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
        ] {
            command.env(name, proxy);
        }
        let child = command
            .output()
            .unwrap_or_else(|e| panic!("spawn the named-proxy child: {e}"));
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("test result: ok. 1 passed"),
            "the named-proxy child failed or ran no test: {}{stdout}",
            String::from_utf8_lossy(&child.stderr)
        );
    }

    /// A proxy named in the environment takes neither the import nor the probe off
    /// the machine: both reach the loopback gateway, and the proxy is never asked.
    #[test]
    fn the_import_and_the_probe_ignore_a_named_proxy() {
        let proxy = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 2);
        also_with_a_named_proxy(
            "provider_import::tests::the_import_and_the_probe_ignore_a_named_proxy",
            &proxy.origin,
        );

        let home = temp_dir_unique("provider-import-named-proxy");
        let (gateway, imported) = imported(&home, 2);
        let probe = &imported.provider.health_probes[0];
        let result = execute_probe(&imported.provider, probe, &HealthConfig::default(), None);
        assert!(result.base.valid, "{}", result.base.reason);
        let heads = gateway.heads();
        assert_eq!(
            heads.len(),
            2,
            "the import or the probe did not reach the gateway: {heads:?}"
        );
        drop(std::fs::remove_dir_all(&home));

        let heads = proxy.heads();
        assert!(
            heads.is_empty(),
            "a loopback request went to the proxy: {heads:?}"
        );
    }

    #[test]
    fn the_local_gateway_probe_refuses_redirects_off_plain_http_loopback() {
        let home = temp_dir_unique("provider-import-probe-redirect-bounds");
        let (_, imported) = imported(&home, 1);
        let probe = &imported.provider.health_probes[0];

        let mut alt_heads = None;
        let hop_127_0_0_2 = if let Ok(listener) = TcpListener::bind(("127.0.0.2", 0)) {
            let addr = listener.local_addr().unwrap();
            let heads = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&heads);
            std::thread::spawn(move || {
                listen(
                    listener,
                    1,
                    |stream| stream.write_all(ok(r#"{"data":[]}"#).as_bytes()),
                    recorded,
                );
            });
            alt_heads = Some(heads);
            format!("http://{addr}/hop")
        } else {
            "http://127.0.0.2:3456/hop".to_owned()
        };

        for target in [
            hop_127_0_0_2,
            "http://10.255.255.1:9/latest/meta-data/".to_owned(),
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/".to_owned(),
            "https://127.0.0.1:3456/hop".to_owned(),
            "http://localhost:3456/hop".to_owned(),
            "https://api.example.com/hop".to_owned(),
        ] {
            let redirector = MockGateway::start(
                answer(
                    "302 Found",
                    &[&format!("Location: {target}"), "Content-Length: 0"],
                    "",
                ),
                1,
            );
            let mut prov = imported.provider.clone();
            prov.base_url = format!("{}/providers/alpha/v1", redirector.origin);
            let res = execute_probe(&prov, probe, &HealthConfig::default(), None);
            assert!(!res.base.valid, "{target} redirect must be refused");
            assert!(!res.base.allow_private_network);
            assert!(
                res.base.reason.contains("127.0.0.1"),
                "{target}: {}",
                res.base.reason
            );
        }

        if let Some(heads) = alt_heads {
            assert!(
                heads.lock().unwrap().is_empty(),
                "127.0.0.2 listener must never be contacted"
            );
        }
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn the_local_gateway_allowance_does_not_open_moved_or_unmarked_definitions() {
        let home = temp_dir_unique("provider-import-probe-moved");
        let (_, imported) = imported(&home, 1);
        let probe = &imported.provider.health_probes[0];

        for moved_base in [
            "http://10.255.255.1:9/latest/meta-data",
            "http://169.254.169.254/latest/meta-data",
            "http://127.0.0.2:3456/providers/alpha/v1",
            "https://127.0.0.1:3456/providers/alpha/v1",
            "http://localhost:3456/providers/alpha/v1",
        ] {
            let mut moved = imported.provider.clone();
            moved.base_url = moved_base.to_owned();
            let err = moved.validate().unwrap_err().to_string();
            assert!(err.contains("local_gateway"), "{moved_base}: {err}");
            assert!(
                !crate::health::health_probe(&moved, &HealthConfig::default()).valid,
                "{moved_base} must fail health_probe"
            );
            let res = execute_probe(&moved, probe, &HealthConfig::default(), None);
            assert!(!res.base.valid, "{moved_base} must fail execute_probe");
        }

        let mut unmarked = imported.provider.clone();
        unmarked.local_gateway = false;
        assert!(!crate::health::health_probe(&unmarked, &HealthConfig::default()).valid);
        assert!(
            !execute_probe(&unmarked, probe, &HealthConfig::default(), None)
                .base
                .valid
        );

        let err = crate::health::validate_base_url_for_probe(
            "http://127.0.0.1:3456/providers/alpha/v1",
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("private host"), "{err}");
        let err = crate::template_fetch::validate_fetch_url(
            "http://127.0.0.1:3456/providers/alpha/v1/models",
            "loopback-check",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("https"), "{err}");
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn the_stored_definition_renders_for_codex_on_the_responses_wire() {
        let home = temp_dir_unique("provider-import-codex");
        let roots = temp_dir_unique("provider-import-codex-roots");
        let (gateway, imported) = imported(&home, 1);
        let provider = &imported.provider;
        let codex = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(provider, None, &codex, &instance_in(&roots, "codex-cli"))
        else {
            panic!("codex-cli refused the definition");
        };
        let entry = merged(&render, "model_providers.llmproxy-alpha").unwrap();
        assert_eq!(entry["wire_api"], "responses");
        assert_eq!(
            entry["base_url"],
            format!("{}/providers/alpha/v1", gateway.origin)
        );
        assert_eq!(entry["env_key"], "LLMPROXY_ALPHA_KEY");
        drop(std::fs::remove_dir_all(&home));
        drop(std::fs::remove_dir_all(&roots));
    }

    fn import_cards(
        cards: &Value,
    ) -> (
        Vec<String>,
        Result<(String, ProviderDefinition), ImportError>,
    ) {
        let home = temp_dir_unique("provider-import-cards");
        let gateway = MockGateway::start(ok(&model_list(cards)), 1);
        let imported = import_provider(&gateway.origin, "alpha", "LLMPROXY_ALPHA_KEY", &home);
        let left = stored(&home);
        drop(std::fs::remove_dir_all(&home));
        (
            left,
            imported.map(|imported| (gateway.origin, imported.provider)),
        )
    }

    #[test]
    fn every_import_exposes_all_three_protocols_regardless_of_card_supports() {
        let shapes = [
            json!([{"id": "static-a"}, {"id": "static-b"}]),
            json!([card("full", ALL, Some(128_000)), {"id": "no-supports"}]),
            json!([
                card("chat-a", ALL, Some(128_000)),
                card("embed-a", &["embeddings"], None),
            ]),
            json!([
                card("discovered-a", &["chat_completions", "messages"], None),
                card("discovered-b", &["chat_completions", "messages"], None),
            ]),
            json!([card("claude-x", &["messages"], Some(1000))]),
        ];

        for cards in &shapes {
            let (left, import) = import_cards(cards);
            let (origin, provider) = import.unwrap();
            let messages_base = format!("{origin}/providers/alpha");
            let openai_base = format!("{messages_base}/v1");

            assert_eq!(left, ["llmproxy-alpha.json"]);
            assert!(provider.local_gateway);
            assert_eq!(provider.protocol, Protocol::OpenAiChat);
            assert_eq!(provider.base_url, openai_base);
            assert_eq!(
                provider.endpoint_for_protocol(Protocol::OpenAiChat),
                Some(openai_base.as_str())
            );
            assert_eq!(
                provider.endpoint_for_protocol(Protocol::Anthropic),
                Some(messages_base.as_str())
            );
            assert_eq!(
                provider.endpoint_for_protocol(Protocol::OpenAiResponses),
                Some(openai_base.as_str())
            );
            assert_eq!(provider.health_probes[0].path_suffix, "/models");
            assert!(!provider.health_probes[0].allow_private_network);
        }

        let roots = temp_dir_unique("provider-import-discovered-render");
        let (_, import) = import_cards(&json!([card(
            "discovered-a",
            &["chat_completions", "messages"],
            None
        )]));
        let (origin, provider) = import.unwrap();
        let claude = ClaudeCodeAdapter::new().unwrap();
        let RenderOutcome::Supported(claude_render) = render_provider_into_adapter(
            &provider,
            None,
            &claude,
            &instance_in(&roots, "claude-code"),
        ) else {
            panic!("claude-code refused discovered provider");
        };
        assert_eq!(
            set_value(&claude_render, "env.ANTHROPIC_BASE_URL"),
            Some(&Value::String(format!("{origin}/providers/alpha")))
        );
        let codex = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let RenderOutcome::Supported(codex_render) = render_provider_into_adapter(
            &provider,
            None,
            &codex,
            &instance_in(&roots, "codex-cli"),
        ) else {
            panic!("codex-cli refused discovered provider");
        };
        assert_eq!(
            merged(&codex_render, "model_providers.llmproxy-alpha").unwrap()["wire_api"],
            "responses"
        );
        drop(std::fs::remove_dir_all(&roots));

        for cards in [json!([]), json!([card(" ", &["messages"], None)])] {
            let (left, import) = import_cards(&cards);
            let err = import.unwrap_err();
            assert!(err.to_string().contains("lists no model"), "{err}");
            assert!(left.is_empty(), "a refused import stored {left:?}");
        }
    }

    /// Only plain http on `127.0.0.1` is read, before any request, and the address as given,
    /// which may carry a password, never reaches the error.
    #[test]
    fn a_gateway_that_is_not_plain_http_on_loopback_is_refused_before_any_request() {
        let home = temp_dir_unique("provider-import-off-loopback");
        let err = import_provider(
            "http://user:sentinel-pass@127.0.0.1:3456",
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            &home,
        )
        .unwrap_err();
        assert!(!err.to_string().contains("sentinel-pass"), "{err}");

        for gateway in [
            "http://192.168.1.5:3456",
            "http://10.0.0.5:3456",
            "http://172.16.0.1:3456",
            "http://127.0.0.1.example.com:3456",
            "http://127.0.0.1@evil.example:3456",
            "https://127.0.0.1:3456",
            "http://localhost:3456",
            "http://127.0.0.2:3456",
            "http://127.1:3456",
            "http://2130706433:3456",
            "http://[::1]:3456",
            "http://[::1]",
            "http://[::ffff:127.0.0.1]:3456",
            "http://[0:0:0:0:0:0:0:1]:3456",
            "http://[::1:3456",
            "http://127.0.0.1:3456/other",
            "http://127.0.0.1:3456/providers",
            "http://127.0.0.1:3456?x=1",
            "http://127.0.0.1:3456#f",
            "http://127.0.0.1:3456\n",
            "http://127.0.0.1:0",
            "http://127.0.0.1:080",
            "http://127.0.0.1:70000",
            "http://127.0.0.1:",
            "HTTP://127.0.0.1:3456",
            "ftp://127.0.0.1:3456",
            "",
        ] {
            match import_provider(gateway, "alpha", "LLMPROXY_ALPHA_KEY", &home) {
                Err(ImportError::Gateway { .. }) => {}
                other => panic!("{gateway:?} was not refused: {other:?}"),
            }
        }
        assert!(stored(&home).is_empty());
        drop(std::fs::remove_dir_all(&home));
    }

    /// A name that cannot be the route, the id and the file name, or a variable
    /// no harness can substitute, stops the import before any request.
    #[test]
    fn a_name_or_variable_name_that_cannot_be_written_safely_is_refused_before_any_request() {
        let home = temp_dir_unique("provider-import-names");
        let gateway = MockGateway::start(ok("{}"), 1);
        for name in [
            "", "Alpha", "a b", "../x", "a/b", "a\u{7}b", "a.b", "a?b", "a#b",
        ] {
            match import_provider(&gateway.origin, name, "A_KEY", &home) {
                Err(ImportError::Name { .. }) => {}
                other => panic!("{name:?} was not refused: {other:?}"),
            }
        }
        let err = import_provider(&gateway.origin, &"a".repeat(65), "A_KEY", &home).unwrap_err();
        assert!(matches!(err, ImportError::Name { .. }), "{err}");

        for env_var in ["", "1KEY", "A-B", "A B", "A.B", "A\nB"] {
            match import_provider(&gateway.origin, "alpha", env_var, &home) {
                Err(ImportError::EnvVar { .. }) => {}
                other => panic!("{env_var:?} was not refused: {other:?}"),
            }
        }
        assert!(gateway.heads().is_empty(), "a refused name made a request");
        assert!(stored(&home).is_empty());
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn a_redirect_is_not_followed() {
        let home = temp_dir_unique("provider-import-redirect");
        let target = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        let gateway = MockGateway::start(
            answer(
                "302 Found",
                &[
                    &format!("Location: {}/providers/alpha/v1/models", target.origin),
                    "Content-Length: 0",
                ],
                "",
            ),
            1,
        );
        let err = import_provider(&gateway.origin, "alpha", "A_KEY", &home).unwrap_err();
        assert!(
            matches!(err, ImportError::Redirect { status: 302 }),
            "{err}"
        );
        assert!(
            target.heads().is_empty(),
            "the import went where the redirect pointed"
        );
        assert!(stored(&home).is_empty());
        drop(std::fs::remove_dir_all(&home));
    }

    /// With no length header and no end in sight, the cap has to stop the
    /// read itself; reading on would only end at the timeout.
    #[test]
    fn an_oversized_list_is_cut_off_at_the_cap() {
        let home = temp_dir_unique("provider-import-oversized");
        let gateway = MockGateway::endless();
        let err = import_provider(&gateway.origin, "alpha", "A_KEY", &home).unwrap_err();
        assert!(matches!(err, ImportError::TooLarge { .. }), "{err}");
        assert!(stored(&home).is_empty());
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn a_body_that_is_not_a_model_list_is_refused_without_quoting_itself() {
        let home = temp_dir_unique("provider-import-not-a-list");
        for body in [
            "not json sentinel-9f3a",
            r#"{"error":"sentinel-9f3a"}"#,
            r#"{"data":{}}"#,
            r#"{"data":[{"id":5}]}"#,
            r#"{"data":[{"id":"a","context_length":-1}]}"#,
        ] {
            let gateway = MockGateway::start(ok(body), 1);
            let err = import_provider(&gateway.origin, "alpha", "A_KEY", &home).unwrap_err();
            assert!(
                matches!(err, ImportError::NotAModelList { .. }),
                "{body}: {err}"
            );
            assert!(!err.to_string().contains("sentinel-9f3a"), "{err}");
        }
        assert!(stored(&home).is_empty());
        drop(std::fs::remove_dir_all(&home));
    }

    /// A 401 names the client key; any other failure names its status.
    #[test]
    fn a_gateway_that_wants_a_client_key_is_named_and_other_failures_carry_their_status() {
        let home = temp_dir_unique("provider-import-status");
        for (status, code) in [
            ("401 Unauthorized", 401),
            ("403 Forbidden", 403),
            ("404 Not Found", 404),
            ("500 Internal Server Error", 500),
        ] {
            let gateway = MockGateway::start(answer(status, &["Content-Length: 0"], ""), 1);
            let err = import_provider(&gateway.origin, "alpha", "A_KEY", &home).unwrap_err();
            let expected = if code == 401 {
                ImportError::ClientKeyRequired
            } else {
                ImportError::Status { status: code }
            };
            assert_eq!(err.to_string(), expected.to_string(), "{status}");
        }
        assert!(stored(&home).is_empty());
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn an_unreachable_gateway_is_refused() {
        let home = temp_dir_unique("provider-import-unreachable");
        let spare = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", spare.local_addr().unwrap());
        drop(spare);
        let err = import_provider(&origin, "alpha", "A_KEY", &home).unwrap_err();
        assert!(matches!(err, ImportError::Unreachable { .. }), "{err}");
        assert!(stored(&home).is_empty());
        drop(std::fs::remove_dir_all(&home));
    }

    /// The file is the user's once it exists: a second import neither writes
    /// it nor takes a backup of it.
    #[test]
    fn an_id_imported_already_is_never_written_over() {
        let home = temp_dir_unique("provider-import-again");
        let (_, first) = imported(&home, 1);
        let theirs = r#"{"id": "llmproxy-alpha", "display_name": "theirs"}"#;
        std::fs::write(&first.path, theirs).unwrap();
        let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);

        let err = import_provider(&gateway.origin, "alpha", "OTHER_KEY", &home).unwrap_err();
        assert!(matches!(err, ImportError::AlreadyImported { .. }), "{err}");
        assert_eq!(std::fs::read_to_string(&first.path).unwrap(), theirs);
        assert_eq!(
            stored(&home),
            ["llmproxy-alpha.json"],
            "a write would have left a backup"
        );
        drop(std::fs::remove_dir_all(&home));
    }

    /// A file that would repeat a stored provider is refused before it is
    /// written, since a catalog holding both refuses to load.
    #[test]
    fn a_definition_that_would_repeat_a_stored_one_is_refused() {
        let home = temp_dir_unique("provider-import-duplicate");
        let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        std::fs::create_dir_all(user_providers_dir(&home)).unwrap();
        std::fs::write(
            user_providers_dir(&home).join("other.json"),
            format!(
                r#"{{"id": "other", "base_url": "{}/providers/alpha/v1", "auth_style": "bearer",
                    "model_list": [{{"id": "m"}}], "defaults": {{"default_model": "m"}}}}"#,
                gateway.origin
            ),
        )
        .unwrap();

        let err = import_provider(&gateway.origin, "alpha", "A_KEY", &home).unwrap_err();
        match err {
            ImportError::Core(CoreError::Validation { field, reason }) => {
                assert_eq!(field, "base_url");
                assert!(reason.contains("duplicate normalized base_url"), "{reason}");
            }
            other => panic!("expected the duplicate refusal, got {other:?}"),
        }
        assert_eq!(stored(&home), ["other.json"]);
        drop(std::fs::remove_dir_all(&home));
    }

    /// A supplied client key goes in the Authorization header of the one
    /// loopback GET and nowhere else: not the stored file, not any Debug.
    #[test]
    fn client_key_is_sent_as_a_bearer_header_and_never_stored() {
        let home = temp_dir_unique("provider-import-key-sent");
        let sentinel = "sentinel-client-key-9f3a";
        let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        let options = ImportOptions {
            client_key: Some(RedactedString::new(sentinel)),
        };
        let options_debug = format!("{options:?}");
        assert!(!options_debug.contains(sentinel), "{options_debug}");
        assert!(options_debug.contains("[REDACTED]"), "{options_debug}");

        let imported = import_provider_with_options(
            &gateway.origin,
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            &home,
            options,
        )
        .unwrap();
        assert_eq!(imported.provider.auth.env_var_names, ["LLMPROXY_ALPHA_KEY"]);
        let imported_debug = format!("{imported:?}");
        assert!(!imported_debug.contains(sentinel), "{imported_debug}");

        let heads = gateway.heads();
        assert_eq!(heads.len(), 1, "{heads:?}");
        assert!(
            heads[0]
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {sentinel}")),
            "{}",
            heads[0]
        );
        let text = std::fs::read_to_string(&imported.path).unwrap();
        assert!(!text.contains(sentinel), "{text}");
        assert!(text.contains("LLMPROXY_ALPHA_KEY"), "{text}");
        drop(std::fs::remove_dir_all(&home));
    }

    /// Against a gateway that wants a client key, no key and a wrong key are
    /// refused and the right key imports.
    #[test]
    fn conditional_gateway_accepts_only_the_matching_bearer() {
        let home = temp_dir_unique("provider-import-key-conditional");
        let sentinel = "right-sentinel-key-41c2";
        let gateway =
            MockGateway::conditional(sentinel, ok(&model_list(&json!([card("m", ALL, None)]))), 3);

        let err =
            import_provider(&gateway.origin, "alpha", "LLMPROXY_ALPHA_KEY", &home).unwrap_err();
        assert!(matches!(err, ImportError::ClientKeyRequired), "{err}");

        let wrong = "wrong-sentinel-key-77d0";
        let err = import_provider_with_options(
            &gateway.origin,
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            &home,
            ImportOptions {
                client_key: Some(RedactedString::new(wrong)),
            },
        )
        .unwrap_err();
        assert!(matches!(err, ImportError::ClientKeyRejected), "{err}");
        assert!(!format!("{err:?}").contains(wrong), "{err:?}");
        assert!(!err.to_string().contains(wrong), "{err}");
        assert!(stored(&home).is_empty());

        let imported = import_provider_with_options(
            &gateway.origin,
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            &home,
            ImportOptions {
                client_key: Some(RedactedString::new(sentinel)),
            },
        )
        .unwrap();
        assert_eq!(imported.provider.auth.env_var_names, ["LLMPROXY_ALPHA_KEY"]);
        let text = std::fs::read_to_string(&imported.path).unwrap();
        assert!(!text.contains(sentinel), "{text}");
        assert!(!text.contains(wrong), "{text}");
        assert_eq!(gateway.heads().len(), 3);
        drop(std::fs::remove_dir_all(&home));
    }

    /// A 401 to a supplied key is a rejection, and neither its Display nor
    /// its Debug carries any part of the key.
    #[test]
    fn a_wrong_client_key_is_rejected_without_leaking_it() {
        let home = temp_dir_unique("provider-import-key-wrong");
        let sentinel = "wrong-sentinel-key-5e19";
        let gateway = MockGateway::start(answer("401 Unauthorized", &["Content-Length: 0"], ""), 1);
        let err = import_provider_with_options(
            &gateway.origin,
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            &home,
            ImportOptions {
                client_key: Some(RedactedString::new(sentinel)),
            },
        )
        .unwrap_err();
        assert!(matches!(err, ImportError::ClientKeyRejected), "{err}");
        assert!(!err.to_string().contains(sentinel), "{err}");
        assert!(!format!("{err:?}").contains(sentinel), "{err:?}");
        assert!(stored(&home).is_empty());
        let heads = gateway.heads();
        assert!(
            heads[0]
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {sentinel}")),
            "{}",
            heads[0]
        );
        drop(std::fs::remove_dir_all(&home));
    }

    /// Keys that cannot go in a header are refused before any request, and
    /// the refusal echoes no part of the key.
    #[test]
    fn invalid_client_keys_are_refused_before_any_request() {
        let long = format!("sentinel-long-{}", "x".repeat(4100));
        let cases: Vec<(String, &str)> = vec![
            (String::new(), ""),
            ("   ".to_owned(), ""),
            ("a b".to_owned(), ""),
            ("sentinel-key\nBearer x".to_owned(), "sentinel-key"),
            ("sentinel-key\rx".to_owned(), "sentinel-key"),
            ("sentinel-key\0x".to_owned(), "sentinel-key"),
            ("sentinel-key\tx".to_owned(), "sentinel-key"),
            (" sentinel-key".to_owned(), "sentinel-key"),
            ("sentinel-key ".to_owned(), "sentinel-key"),
            ("séntinel-key".to_owned(), "séntinel-key"),
            (long, "sentinel-long"),
        ];
        for (key, forbidden) in cases {
            let home = temp_dir_unique("provider-import-key-invalid");
            let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
            let err = import_provider_with_options(
                &gateway.origin,
                "alpha",
                "LLMPROXY_ALPHA_KEY",
                &home,
                ImportOptions {
                    client_key: Some(RedactedString::new(&key)),
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, ImportError::ClientKey { .. }),
                "key {:?}: {err}",
                key.len()
            );
            if !forbidden.is_empty() {
                assert!(!err.to_string().contains(forbidden), "{err}");
                assert!(!format!("{err:?}").contains(forbidden), "{err:?}");
            }
            assert!(
                gateway.heads().is_empty(),
                "a request was made for an invalid key"
            );
            assert!(stored(&home).is_empty());
            drop(std::fs::remove_dir_all(&home));
        }
    }

    /// The cap is inclusive: a 4096-byte key is sent.
    #[test]
    fn a_client_key_at_the_length_cap_is_sent() {
        let home = temp_dir_unique("provider-import-key-max");
        let key = "a".repeat(4096);
        let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        let imported = import_provider_with_options(
            &gateway.origin,
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            &home,
            ImportOptions {
                client_key: Some(RedactedString::new(&key)),
            },
        )
        .unwrap();
        let heads = gateway.heads();
        assert!(
            heads[0].to_ascii_lowercase().contains(&key),
            "the capped key was not sent"
        );
        assert!(!format!("{imported:?}").contains(&key));
        let text = std::fs::read_to_string(&imported.path).unwrap();
        assert!(!text.contains(&key));
        drop(std::fs::remove_dir_all(&home));
    }

    /// With a proxy named in the environment, a keyed import still reaches
    /// only the loopback gateway, bearer header and all.
    #[test]
    fn the_import_with_a_client_key_ignores_a_named_proxy() {
        let proxy = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        also_with_a_named_proxy(
            "provider_import::tests::the_import_with_a_client_key_ignores_a_named_proxy",
            &proxy.origin,
        );

        let home = temp_dir_unique("provider-import-key-proxy");
        let sentinel = "proxy-sentinel-key-8a04";
        let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        let imported = import_provider_with_options(
            &gateway.origin,
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            &home,
            ImportOptions {
                client_key: Some(RedactedString::new(sentinel)),
            },
        )
        .unwrap();
        let heads = gateway.heads();
        assert_eq!(
            heads.len(),
            1,
            "the keyed import did not reach the gateway: {heads:?}"
        );
        assert!(
            heads[0]
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {sentinel}")),
            "{}",
            heads[0]
        );
        let text = std::fs::read_to_string(&imported.path).unwrap();
        assert!(!text.contains(sentinel), "{text}");
        drop(std::fs::remove_dir_all(&home));

        let heads = proxy.heads();
        assert!(
            heads.is_empty(),
            "a loopback request went to the proxy: {heads:?}"
        );
    }

    #[test]
    fn client_key_import_marks_probe_uses_auth() {
        let home = temp_dir_unique("provider-import-keyed-probe");
        let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        let imported = import_provider_with_options(
            &gateway.origin,
            "alpha",
            "LLMPROXY_ALPHA_KEY",
            &home,
            ImportOptions {
                client_key: Some(RedactedString::new("sentinel-client-key-9f3a")),
            },
        )
        .unwrap();
        assert!(
            imported
                .provider
                .health_probes
                .first()
                .is_some_and(|probe| probe.uses_auth),
            "keyed import probe must send auth"
        );
        drop(std::fs::remove_dir_all(&home));

        let home = temp_dir_unique("provider-import-keyless-probe");
        let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        let imported =
            import_provider(&gateway.origin, "beta", "LLMPROXY_BETA_KEY", &home).unwrap();
        assert!(
            imported
                .provider
                .health_probes
                .first()
                .is_some_and(|probe| !probe.uses_auth),
            "keyless import probe must not send auth"
        );
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn invalid_provider_name_fails_before_any_request() {
        let home = temp_dir_unique("provider-import-bad-name");
        let gateway = MockGateway::start(ok(&model_list(&json!([card("m", ALL, None)]))), 1);
        let sentinel = "sentinel-client-key-9f3a";
        let err = import_provider_with_options(
            &gateway.origin,
            "Bad/Name",
            "LLMPROXY_ALPHA_KEY",
            &home,
            ImportOptions {
                client_key: Some(RedactedString::new(sentinel)),
            },
        )
        .unwrap_err();
        assert!(matches!(err, ImportError::Name { .. }), "{err}");
        assert!(!err.to_string().contains(sentinel), "{err}");
        assert!(
            gateway.heads().is_empty(),
            "an invalid name must not reach the gateway"
        );
        drop(std::fs::remove_dir_all(&home));
    }
}
