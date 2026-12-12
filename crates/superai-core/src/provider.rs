//! Provider definitions: data-driven, no hardcoded provider list. Read
//! fresh from disk every load; probing stays offline and redacts secrets.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::{Adapter, ConfigSurface, DocumentKind, SurfaceOwnership};
use crate::capability::{Capability, Support};
use crate::error::{CoreError, RedactedString, Result};
use crate::ids::ProviderId;
use crate::instance::Instance;

/// How the harness authenticates to the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthStyle {
    /// Bearer token `Authorization: Bearer <key>`.
    #[default]
    Bearer,
    /// `x-api-key` or provider-specific header.
    ApiKeyHeader,
    /// Anthropic-style `x-api-key` header.
    XApiKey,
    /// API key in query parameter.
    QueryParam,
    /// No authentication (local provider).
    None,
    /// Unrecognised style preserved as string (round-trips verbatim).
    #[serde(other)]
    Unknown,
}

/// Wire protocol / API variant the provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    /// `OpenAI` chat/completions.
    #[default]
    #[serde(alias = "openai_chat", alias = "openai-compat")]
    OpenAiChat,
    /// `OpenAI` responses.
    #[serde(alias = "openai_responses")]
    OpenAiResponses,
    /// Anthropic messages.
    Anthropic,
    /// Gemini.
    Gemini,
    /// Vendor-specific identifier preserved via `Other` (serde other).
    #[serde(other)]
    Other,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::OpenAiChat => "openai_chat",
            Self::OpenAiResponses => "openai_responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Other => "other",
        };
        f.write_str(s)
    }
}

/// Lifecycle status of a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelStatus {
    /// Generally available.
    #[default]
    Active,
    /// Preview / beta.
    Preview,
    /// Deprecated but still available.
    Deprecated,
    /// Retired; must not be used as default.
    Retired,
}

impl std::fmt::Display for ModelStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Active => "active",
            Self::Preview => "preview",
            Self::Deprecated => "deprecated",
            Self::Retired => "retired",
        };
        f.write_str(s)
    }
}

/// Lifecycle status of a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStatus {
    /// Active and recommended.
    #[default]
    Active,
    /// Preview / beta.
    Preview,
    /// Deprecated with replacement.
    Deprecated,
    /// Retired / archived.
    Retired,
}

/// Input/output modality of a model (PRV-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    /// Plain text in/out.
    Text,
    /// Images in/out.
    Image,
    /// Audio in/out.
    Audio,
    /// Video in/out.
    Video,
    /// PDF documents in/out.
    Pdf,
}

impl std::fmt::Display for Modality {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Pdf => "pdf",
        };
        f.write_str(s)
    }
}

/// Token limits of a model (PRV-02). All fields optional; every present
/// limit must be positive and mutually consistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ModelLimits {
    /// Total context window in tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Maximum input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Maximum output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
}

/// One model entry in the provider catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Stable provider-local model identifier, e.g. `glm-4.5`.
    pub id: String,
    /// Human display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Lifecycle status.
    #[serde(default)]
    pub status: ModelStatus,
    /// Optional harness alias (e.g. Codex alias for the same model).
    #[serde(default)]
    pub alias: Option<String>,
    /// Whether this model may be used for health probing.
    #[serde(default = "default_true")]
    pub health_eligible: bool,
    /// Context/input/output token limits (PRV-02).
    #[serde(default)]
    pub limits: ModelLimits,
    /// Input modalities (empty = unspecified).
    #[serde(default)]
    pub input_modalities: Vec<Modality>,
    /// Output modalities (empty = unspecified).
    #[serde(default)]
    pub output_modalities: Vec<Modality>,
    /// Whether the model accepts tool/function calls.
    #[serde(default)]
    pub supports_tools: bool,
    /// Whether the model exposes a reasoning mode.
    #[serde(default)]
    pub supports_reasoning: bool,
}

fn default_true() -> bool {
    true
}

/// Defaults for a provider: which model to use when the harness needs one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProviderDefaults {
    /// Default model identifier.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Model for each role a harness may pin, e.g. a `haiku`-class model; only
    /// the roles a harness declares are written, by an env-key render.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_roles: Vec<ModelRoleAssign>,
}

/// One role pinned to a model of the provider's catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoleAssign {
    /// Role name a harness declares, e.g. `haiku`.
    pub role: String,
    /// Model id or alias, as `default_model` takes one.
    pub model: String,
}

/// Base-endpoint variant keyed by region or plan (PRV-01); a requested
/// but absent variant falls back to the provider's default `base_url`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointVariant {
    /// Variant key, e.g. `us`, `eu`, `free-tier`, `anthropic-compat`.
    pub name: String,
    /// Base URL for this variant.
    pub base_url: String,
    /// Protocols this variant serves; empty means the provider default
    /// protocol applies.
    #[serde(default)]
    pub protocols: Vec<Protocol>,
}

/// Auth input declarations (PRV-01: env variable names + placeholder policy).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AuthInputs {
    /// Environment variable names the harness may read the key from, in
    /// preference order (names only, never values).
    #[serde(default)]
    pub env_var_names: Vec<String>,
    /// Config field name the harness uses for the key, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_field_name: Option<String>,
    /// Documented placeholder shown in previews, e.g. `sk-...`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_placeholder: Option<String>,
    /// Documented key prefix policy (PRV-04): when present, a provided key
    /// must start with this prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
}

/// Health probe definition carried in provider data (PRV-06): pure data,
/// placeholders only and never secrets; execution lives in [`crate::health`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeDefinition {
    /// Stable probe identifier, unique within the provider.
    pub id: String,
    /// Which endpoint the probe hits.
    pub kind: crate::health::HealthProbeKind,
    /// Path appended to the (possibly variant) base URL, e.g. `/v1/models`.
    /// Must start with `/`; required for HTTP-ish kinds.
    #[serde(default)]
    pub path_suffix: String,
    /// HTTP method; `None` means `GET`. Only `GET`/`HEAD`/`POST` allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Header templates. Values may reference `${ENV:VAR}` placeholders;
    /// never literal secrets.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Optional body template (same placeholder rule).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_template: Option<String>,
    /// Whether the probe must carry provider auth (references the provider's
    /// auth style; the secret itself is supplied per operation, never stored).
    #[serde(default)]
    pub uses_auth: bool,
    /// Timeout in milliseconds; `None` uses the executor default. Bounded
    /// 1000..=30000 by validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Response size cap; `None` uses the executor default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
    /// Accepted HTTP status codes (the "accepted status predicate").
    pub accepted_status: Vec<u16>,
    /// Optional accepted-body predicate: a substring that must appear in a
    /// successful response body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_contains: Option<String>,
    /// Whether this probe is allowed against private/loopback endpoints
    /// (local provider intent).
    #[serde(default)]
    pub allow_private_network: bool,
    /// Rate/cost warning shown before the probe runs (e.g. minimal
    /// authenticated requests may bill).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_cost_warning: Option<String>,
}

/// Server-side capability contribution (plan 09 CAP-03 source 2); the
/// harness transport constraint still gates the final resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilityDecl {
    /// Capability this declaration concerns.
    pub capability: Capability,
    /// Support the provider can provide for it.
    pub support: Support,
    /// Concise explanation (evidence).
    pub explanation: String,
    /// Known limitations, when relevant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limitations: Option<String>,
}

/// Current provider definition schema version (PRV-01: versioned data).
pub const PROVIDER_SCHEMA_VERSION: u32 = 1;

fn default_provider_schema_version() -> u32 {
    PROVIDER_SCHEMA_VERSION
}

/// Provider definition as stored in a JSON/YAML data file. No secret
/// values live here; adding a provider is adding a file, not editing Rust.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderDefinition {
    /// Stable provider identifier.
    pub id: ProviderId,
    /// Human display name.
    #[serde(default)]
    pub display_name: String,
    /// Base URL for the provider API, e.g. `https://api.anthropic.com`.
    pub base_url: String,
    /// Authentication style.
    #[serde(default)]
    pub auth_style: AuthStyle,
    /// Protocol spoken by the provider.
    #[serde(default)]
    pub protocol: Protocol,
    /// Model catalog.
    #[serde(default, alias = "model_list", alias = "models")]
    pub model_list: Vec<ModelInfo>,
    /// Defaults (default model etc.).
    #[serde(default)]
    pub defaults: ProviderDefaults,
    /// Lifecycle status.
    #[serde(default)]
    pub status: ProviderStatus,
    /// Optional documentation URL.
    #[serde(default)]
    pub documentation_url: Option<String>,
    /// Schema version of this definition (PRV-01).
    #[serde(default = "default_provider_schema_version")]
    pub schema_version: u32,
    /// Base-endpoint variants by region/plan (PRV-01).
    #[serde(default)]
    pub endpoints: Vec<EndpointVariant>,
    /// Required request headers (name -> literal value; never a credential).
    #[serde(default)]
    pub required_headers: BTreeMap<String, String>,
    /// Optional request headers (name -> literal value; never a credential).
    #[serde(default)]
    pub optional_headers: BTreeMap<String, String>,
    /// Request parameters applied to every request (never secrets).
    #[serde(default)]
    pub request_params: BTreeMap<String, Value>,
    /// Auth inputs: env var names + placeholder/prefix policy (PRV-01/04).
    #[serde(default)]
    pub auth: AuthInputs,
    /// References to capability contributions documented elsewhere
    /// (e.g. `docs/capabilities.md#glm-web-search`).
    #[serde(default)]
    pub capability_refs: Vec<String>,
    /// Structured capability contributions (plan 09 source 2).
    #[serde(default)]
    pub capabilities: Vec<ProviderCapabilityDecl>,
    /// Health probe definitions (PRV-06).
    #[serde(default)]
    pub health_probes: Vec<ProbeDefinition>,
    /// Marks a loopback-only local gateway; probes allow plain http on `127.0.0.1` only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_gateway: bool,
    /// Date the definition was last verified against vendor docs,
    /// `YYYY-MM-DD` (PRV-01).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
}

impl ProviderDefinition {
    /// Construct a minimal valid definition (optional fields defaulted);
    /// `model_list`/`defaults` still need populating to be meaningful.
    pub fn new(id: ProviderId, base_url: impl Into<String>) -> Self {
        Self {
            id,
            display_name: String::new(),
            base_url: base_url.into(),
            auth_style: AuthStyle::default(),
            protocol: Protocol::default(),
            model_list: Vec::new(),
            defaults: ProviderDefaults::default(),
            status: ProviderStatus::default(),
            documentation_url: None,
            schema_version: PROVIDER_SCHEMA_VERSION,
            endpoints: Vec::new(),
            required_headers: BTreeMap::new(),
            optional_headers: BTreeMap::new(),
            request_params: BTreeMap::new(),
            auth: AuthInputs::default(),
            capability_refs: Vec::new(),
            capabilities: Vec::new(),
            health_probes: Vec::new(),
            local_gateway: false,
            verified_at: None,
        }
    }

    #[expect(clippy::excessive_nesting, reason = "field-set validation branches")]
    /// Validate the definition before use (PRV-01/02): URLs, ids/aliases,
    /// defaults, limits, headers/params, auth inputs, probes. No network.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != PROVIDER_SCHEMA_VERSION {
            return Err(CoreError::Validation {
                field: "schema_version".to_owned(),
                reason: format!(
                    "provider `{}` schema_version must be {}, got {}",
                    self.id, PROVIDER_SCHEMA_VERSION, self.schema_version
                ),
            });
        }
        self.validate_base_url()?;
        if let Some(verified) = self.verified_at.as_deref()
            && !is_iso_date(verified)
        {
            return Err(CoreError::Validation {
                field: "verified_at".to_owned(),
                reason: format!(
                    "provider `{}` verified_at must be YYYY-MM-DD, got `{verified}`",
                    self.id
                ),
            });
        }
        self.validate_endpoints()?;
        self.validate_headers_and_params()?;
        self.validate_auth_inputs()?;
        self.validate_capabilities()?;
        self.validate_probes()?;
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut seen_aliases: HashSet<String> = HashSet::new();
        for model in &self.model_list {
            if model.id.trim().is_empty() {
                return Err(CoreError::Validation {
                    field: "model_list.id".to_owned(),
                    reason: format!("provider `{}` has empty model id", self.id),
                });
            }
            if model.id.chars().any(char::is_control) {
                return Err(CoreError::Validation {
                    field: "model_list.id".to_owned(),
                    reason: format!(
                        "provider `{}` model id contains control characters",
                        self.id
                    ),
                });
            }
            self.validate_model_limits(model)?;
            self.validate_model_modalities(model)?;
            let normalized = model.id.to_lowercase();
            if seen_ids.contains(&normalized) {
                return Err(CoreError::Validation {
                    field: "model_list.id".to_owned(),
                    reason: format!("provider `{}` duplicate model id `{}`", self.id, model.id),
                });
            }
            seen_ids.insert(normalized);
            if let Some(alias) = model.alias.as_deref() {
                if alias.trim().is_empty() {
                    // Empty alias is treated as absent; skip uniqueness check.
                    continue;
                }
                let alias_norm = alias.to_lowercase();
                if seen_aliases.contains(&alias_norm) || seen_ids.contains(&alias_norm) {
                    return Err(CoreError::Validation {
                        field: "model_list.alias".to_owned(),
                        reason: format!("provider `{}` duplicate model alias `{alias}`", self.id),
                    });
                }
                seen_aliases.insert(alias_norm);
            }
        }
        // Default model must exist and be active unless explicitly legacy/retired provider.
        if let Some(default) = self.defaults.default_model.as_deref()
            && let Some(refusal) = self.default_model_refusal(default)
        {
            return Err(CoreError::Validation {
                field: "defaults.default_model".to_owned(),
                reason: format!("provider `{}` default_model {refusal}", self.id),
            });
        }
        self.validate_model_roles()?;
        Ok(())
    }

    fn validate_base_url(&self) -> Result<()> {
        if self.base_url.trim().is_empty() {
            return Err(CoreError::Validation {
                field: "base_url".to_owned(),
                reason: format!("provider `{}` base_url must not be empty", self.id),
            });
        }
        let (valid, reason) = is_valid_base_url(&self.base_url);
        if !valid {
            return Err(CoreError::Validation {
                field: "base_url".to_owned(),
                reason: format!("provider `{}` base_url invalid: {reason}", self.id),
            });
        }
        if self.base_url.chars().any(char::is_control) {
            return Err(CoreError::Validation {
                field: "base_url".to_owned(),
                reason: format!(
                    "provider `{}` base_url must not contain control characters",
                    self.id
                ),
            });
        }
        if self.local_gateway && !crate::health::is_plain_http_loopback(&self.base_url) {
            return Err(CoreError::Validation {
                field: "base_url".to_owned(),
                reason: format!(
                    "provider `{}` is marked local_gateway so base_url must be plain http on 127.0.0.1",
                    self.id
                ),
            });
        }
        Ok(())
    }

    /// Why `model` cannot be a default of this provider: blank, missing from
    /// `model_list`, or retired, deprecated or preview unless it is legacy.
    fn default_model_refusal(&self, model: &str) -> Option<String> {
        if model.trim().is_empty() {
            return Some("must not be empty".to_owned());
        }
        let Some(entry) = self
            .model_list
            .iter()
            .find(|entry| entry.id == model || entry.alias.as_deref() == Some(model))
        else {
            return Some(format!("`{model}` not found in model_list"));
        };
        let is_legacy = matches!(
            self.status,
            ProviderStatus::Deprecated | ProviderStatus::Retired
        );
        (!is_legacy
            && matches!(
                entry.status,
                ModelStatus::Retired | ModelStatus::Deprecated | ModelStatus::Preview
            ))
        .then(|| {
            format!(
                "`{model}` is {} but provider is not legacy (deprecated/retired)",
                entry.status
            )
        })
    }

    fn validate_model_roles(&self) -> Result<()> {
        let mut seen: HashSet<String> = HashSet::new();
        for assign in &self.defaults.model_roles {
            let role = assign.role.to_lowercase();
            if role.trim().is_empty() {
                return Err(CoreError::Validation {
                    field: "defaults.model_roles".to_owned(),
                    reason: format!("provider `{}` model role must not be empty", self.id),
                });
            }
            if assign.role.chars().any(char::is_control) {
                return Err(CoreError::Validation {
                    field: "defaults.model_roles".to_owned(),
                    reason: format!(
                        "provider `{}` model role contains control characters",
                        self.id
                    ),
                });
            }
            if assign.role.trim() != assign.role {
                return Err(CoreError::Validation {
                    field: "defaults.model_roles".to_owned(),
                    reason: format!(
                        "provider `{}` model role {:?} has surrounding whitespace",
                        self.id, assign.role
                    ),
                });
            }
            if !seen.insert(role) {
                return Err(CoreError::Validation {
                    field: "defaults.model_roles".to_owned(),
                    reason: format!(
                        "provider `{}` duplicate model role `{}`",
                        self.id, assign.role
                    ),
                });
            }
            if let Some(refusal) = self.default_model_refusal(&assign.model) {
                return Err(CoreError::Validation {
                    field: "defaults.model_roles".to_owned(),
                    reason: format!(
                        "provider `{}` role `{}` model {refusal}",
                        self.id, assign.role
                    ),
                });
            }
        }
        Ok(())
    }

    fn validate_endpoints(&self) -> Result<()> {
        let mut seen_names: HashSet<String> = HashSet::new();
        // One URL may serve several protocols: a gateway serves two from one base.
        let mut seen_urls: HashSet<(String, Protocol)> = HashSet::new();
        seen_urls.insert((self.normalized_base_url(), self.protocol));
        for variant in &self.endpoints {
            if variant.name.trim().is_empty() {
                return Err(CoreError::Validation {
                    field: "endpoints.name".to_owned(),
                    reason: format!("provider `{}` endpoint variant has empty name", self.id),
                });
            }
            let name_norm = variant.name.to_lowercase();
            if !seen_names.insert(name_norm) {
                return Err(CoreError::Validation {
                    field: "endpoints.name".to_owned(),
                    reason: format!(
                        "provider `{}` duplicate endpoint variant `{}`",
                        self.id, variant.name
                    ),
                });
            }
            let (valid, reason) = is_valid_base_url(&variant.base_url);
            if !valid || variant.base_url.chars().any(char::is_control) {
                return Err(CoreError::Validation {
                    field: "endpoints.base_url".to_owned(),
                    reason: format!(
                        "provider `{}` endpoint `{}` base_url invalid: {reason}",
                        self.id, variant.name
                    ),
                });
            }
            if self.local_gateway && !crate::health::is_plain_http_loopback(&variant.base_url) {
                return Err(CoreError::Validation {
                    field: "endpoints.base_url".to_owned(),
                    reason: format!(
                        "provider `{}` is marked local_gateway so endpoint `{}` base_url must be plain http on 127.0.0.1",
                        self.id, variant.name
                    ),
                });
            }
            let normalized = normalize_endpoint(&variant.base_url);
            // No protocols means the provider's own, so a bare repeat of the base URL still clashes.
            let own_protocol = variant.protocols.is_empty();
            let repeated = variant
                .protocols
                .iter()
                .copied()
                .chain(own_protocol.then_some(self.protocol))
                .find(|protocol| !seen_urls.insert((normalized.clone(), *protocol)));
            if let Some(protocol) = repeated {
                return Err(CoreError::Validation {
                    field: "endpoints.base_url".to_owned(),
                    reason: format!(
                        "provider `{}` duplicate normalized endpoint for variant `{}` under protocol `{protocol}`",
                        self.id, variant.name
                    ),
                });
            }
        }
        Ok(())
    }

    fn validate_headers_and_params(&self) -> Result<()> {
        let mut optional = HashSet::new();
        for (name, value) in &self.optional_headers {
            optional.insert(name.to_ascii_lowercase());
            validate_static_header(&self.id, "optional_headers", name, value)?;
        }
        for (name, value) in &self.required_headers {
            validate_static_header(&self.id, "required_headers", name, value)?;
            if optional.contains(&name.to_ascii_lowercase()) {
                return Err(CoreError::Validation {
                    field: "required_headers".to_owned(),
                    reason: format!(
                        "provider `{}` header `{name}` declared both required and optional",
                        self.id
                    ),
                });
            }
        }
        for (name, value) in &self.request_params {
            if name.trim().is_empty() || name.chars().any(char::is_control) {
                return Err(CoreError::Validation {
                    field: "request_params".to_owned(),
                    reason: format!("provider `{}` request param name `{name}` invalid", self.id),
                });
            }
            let lower = name.to_ascii_lowercase();
            let secret_word = lower.split(['_', '-', '.']).any(|word| {
                matches!(
                    word,
                    "key" | "secret" | "token" | "password" | "auth" | "apikey"
                )
            });
            if secret_word {
                return Err(CoreError::Validation {
                    field: "request_params".to_owned(),
                    reason: format!(
                        "provider `{}` request param `{name}` looks secret-shaped; provider data must not carry secrets",
                        self.id
                    ),
                });
            }
            let value_text = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if value_text.chars().any(char::is_control) {
                return Err(CoreError::Validation {
                    field: "request_params".to_owned(),
                    reason: format!(
                        "provider `{}` request param `{name}` value contains control characters",
                        self.id
                    ),
                });
            }
        }
        Ok(())
    }

    fn validate_auth_inputs(&self) -> Result<()> {
        for name in &self.auth.env_var_names {
            if !is_env_var_identifier(name) {
                return Err(CoreError::Validation {
                    field: "auth.env_var_names".to_owned(),
                    reason: format!(
                        "provider `{}` auth env var name `{name}` must be a valid identifier",
                        self.id
                    ),
                });
            }
        }
        if let Some(placeholder) = self.auth.key_placeholder.as_deref()
            && (placeholder.chars().any(char::is_control) || placeholder.is_empty())
        {
            return Err(CoreError::Validation {
                field: "auth.key_placeholder".to_owned(),
                reason: format!(
                    "provider `{}` key_placeholder must be non-empty without control characters",
                    self.id
                ),
            });
        }
        if let Some(prefix) = self.auth.key_prefix.as_deref()
            && (prefix.is_empty() || prefix.chars().any(char::is_control) || prefix.contains(' '))
        {
            return Err(CoreError::Validation {
                field: "auth.key_prefix".to_owned(),
                reason: format!(
                    "provider `{}` key_prefix must be a non-empty token without spaces",
                    self.id
                ),
            });
        }
        Ok(())
    }

    fn validate_capabilities(&self) -> Result<()> {
        let mut seen: HashSet<Capability> = HashSet::new();
        for decl in &self.capabilities {
            if !seen.insert(decl.capability) {
                return Err(CoreError::Validation {
                    field: "capabilities".to_owned(),
                    reason: format!(
                        "provider `{}` duplicate capability declaration {:?}",
                        self.id, decl.capability
                    ),
                });
            }
            if decl.explanation.trim().is_empty() {
                return Err(CoreError::Validation {
                    field: "capabilities".to_owned(),
                    reason: format!(
                        "provider `{}` capability {:?} has empty explanation",
                        self.id, decl.capability
                    ),
                });
            }
        }
        Ok(())
    }

    #[expect(clippy::too_many_lines, reason = "full PRV-06 probe field set")]
    #[expect(clippy::excessive_nesting, reason = "probe validation branches")]
    fn validate_probes(&self) -> Result<()> {
        let mut seen_ids: HashSet<String> = HashSet::new();
        for probe in &self.health_probes {
            if probe.id.trim().is_empty() || probe.id.chars().any(char::is_control) {
                return Err(CoreError::Validation {
                    field: "health_probes.id".to_owned(),
                    reason: format!("provider `{}` probe id `{}` invalid", self.id, probe.id),
                });
            }
            if !seen_ids.insert(probe.id.to_lowercase()) {
                return Err(CoreError::Validation {
                    field: "health_probes.id".to_owned(),
                    reason: format!("provider `{}` duplicate probe id `{}`", self.id, probe.id),
                });
            }
            let http_kind = matches!(
                probe.kind,
                crate::health::HealthProbeKind::HttpStatus
                    | crate::health::HealthProbeKind::ModelList
                    | crate::health::HealthProbeKind::MinimalAuth
            );
            if http_kind {
                if !probe.path_suffix.starts_with('/') {
                    return Err(CoreError::Validation {
                        field: "health_probes.path_suffix".to_owned(),
                        reason: format!(
                            "provider `{}` probe `{}` path_suffix must start with '/'",
                            self.id, probe.id
                        ),
                    });
                }
                if probe.path_suffix.chars().any(char::is_control)
                    || probe.path_suffix.contains(' ')
                    || probe.path_suffix.contains('?')
                {
                    return Err(CoreError::Validation {
                        field: "health_probes.path_suffix".to_owned(),
                        reason: format!(
                            "provider `{}` probe `{}` path_suffix must not contain spaces, '?' or control characters",
                            self.id, probe.id
                        ),
                    });
                }
            }
            if let Some(method) = probe.method.as_deref() {
                let upper = method.to_ascii_uppercase();
                if !matches!(upper.as_str(), "GET" | "HEAD" | "POST") {
                    return Err(CoreError::Validation {
                        field: "health_probes.method".to_owned(),
                        reason: format!(
                            "provider `{}` probe `{}` method must be GET/HEAD/POST, got `{method}`",
                            self.id, probe.id
                        ),
                    });
                }
            }
            if probe.uses_auth && matches!(self.auth_style, AuthStyle::None) {
                return Err(CoreError::Validation {
                    field: "health_probes.uses_auth".to_owned(),
                    reason: format!(
                        "provider `{}` probe `{}` references auth but provider auth_style is none",
                        self.id, probe.id
                    ),
                });
            }
            if self.local_gateway && probe.allow_private_network {
                return Err(CoreError::Validation {
                    field: "health_probes.allow_private_network".to_owned(),
                    reason: format!(
                        "provider `{}` is marked local_gateway and must not enable allow_private_network on probe `{}`",
                        self.id, probe.id
                    ),
                });
            }
            if let Some(timeout_ms) = probe.timeout_ms
                && let Err(e) =
                    crate::health::validate_timeout(std::time::Duration::from_millis(timeout_ms))
            {
                return Err(CoreError::Validation {
                    field: "health_probes.timeout_ms".to_owned(),
                    reason: format!("provider `{}` probe `{}`: {e}", self.id, probe.id),
                });
            }
            if let Some(max_bytes) = probe.max_response_bytes
                && (max_bytes == 0 || max_bytes > 10 * crate::health::MAX_RESPONSE_BYTES)
            {
                return Err(CoreError::Validation {
                    field: "health_probes.max_response_bytes".to_owned(),
                    reason: format!(
                        "provider `{}` probe `{}` max_response_bytes must be 1..={} bytes",
                        self.id,
                        probe.id,
                        10 * crate::health::MAX_RESPONSE_BYTES
                    ),
                });
            }
            if probe.accepted_status.is_empty()
                || probe
                    .accepted_status
                    .iter()
                    .any(|code| !(200..=599).contains(code))
            {
                return Err(CoreError::Validation {
                    field: "health_probes.accepted_status".to_owned(),
                    reason: format!(
                        "provider `{}` probe `{}` accepted_status must list codes in 200..=599",
                        self.id, probe.id
                    ),
                });
            }
            for (name, value) in &probe.headers {
                validate_header_entry(&self.id, name, value)?;
            }
            if let Some(body) = probe.body_template.as_deref()
                && (body.chars().any(char::is_control) || body.contains('\0'))
            {
                return Err(CoreError::Validation {
                    field: "health_probes.body_template".to_owned(),
                    reason: format!(
                        "provider `{}` probe `{}` body_template contains control characters",
                        self.id, probe.id
                    ),
                });
            }
            if let Some(needle) = probe.body_contains.as_deref()
                && (needle.is_empty() || needle.chars().any(char::is_control))
            {
                return Err(CoreError::Validation {
                    field: "health_probes.body_contains".to_owned(),
                    reason: format!(
                        "provider `{}` probe `{}` body_contains must be non-empty without control characters",
                        self.id, probe.id
                    ),
                });
            }
        }
        Ok(())
    }

    fn validate_model_limits(&self, model: &ModelInfo) -> Result<()> {
        let limits = &model.limits;
        for (name, value) in [
            ("context_tokens", limits.context_tokens),
            ("input_tokens", limits.input_tokens),
            ("output_tokens", limits.output_tokens),
        ] {
            if let Some(v) = value
                && v == 0
            {
                return Err(CoreError::Validation {
                    field: "model_list.limits".to_owned(),
                    reason: format!(
                        "provider `{}` model `{}` limit {name} must be positive",
                        self.id, model.id
                    ),
                });
            }
        }
        if let (Some(context), Some(input), Some(output)) = (
            limits.context_tokens,
            limits.input_tokens,
            limits.output_tokens,
        ) && input.saturating_add(output) > context
        {
            return Err(CoreError::Validation {
                field: "model_list.limits".to_owned(),
                reason: format!(
                    "provider `{}` model `{}` input+output tokens exceed the context window",
                    self.id, model.id
                ),
            });
        }
        Ok(())
    }

    fn validate_model_modalities(&self, model: &ModelInfo) -> Result<()> {
        if model.supports_tools && !model.input_modalities.is_empty() {
            let has_text = model
                .input_modalities
                .iter()
                .any(|m| matches!(m, Modality::Text));
            if !has_text {
                return Err(CoreError::Validation {
                    field: "model_list.input_modalities".to_owned(),
                    reason: format!(
                        "provider `{}` model `{}` declares tool support but no text input modality; tools ride on text turns",
                        self.id, model.id
                    ),
                });
            }
        }
        if model.supports_reasoning && model.limits.output_tokens == Some(0) {
            return Err(CoreError::Validation {
                field: "model_list.limits".to_owned(),
                reason: format!(
                    "provider `{}` model `{}` declares reasoning with zero output budget",
                    self.id, model.id
                ),
            });
        }
        Ok(())
    }

    /// Resolve the base URL (PRV-01): a named variant matches
    /// case-insensitively; absent or `None` falls back to `base_url`.
    pub fn endpoint_for(&self, variant: Option<&str>) -> &str {
        let Some(wanted) = variant else {
            return &self.base_url;
        };
        for candidate in &self.endpoints {
            if candidate.name.eq_ignore_ascii_case(wanted) {
                return &candidate.base_url;
            }
        }
        &self.base_url
    }

    /// Resolve an endpoint serving `protocol` (PRV-03): a variant
    /// advertising it wins; else the default when the provider matches.
    pub fn endpoint_for_protocol(&self, protocol: Protocol) -> Option<&str> {
        for candidate in &self.endpoints {
            if candidate
                .protocols
                .iter()
                .any(|p| *p == protocol && *p != Protocol::Other)
            {
                return Some(&candidate.base_url);
            }
        }
        if self.protocol == protocol {
            Some(&self.base_url)
        } else {
            None
        }
    }

    /// Capability declaration for `capability`, if the provider makes one.
    pub fn capability_decl(&self, capability: Capability) -> Option<&ProviderCapabilityDecl> {
        self.capabilities
            .iter()
            .find(|d| d.capability == capability)
    }

    /// Normalized base URL for duplicate detection: lowercase scheme/host,
    /// trailing slashes trimmed.
    pub fn normalized_base_url(&self) -> String {
        normalize_endpoint(&self.base_url)
    }
}

fn normalize_endpoint(url: &str) -> String {
    let mut url = url.trim().to_lowercase();
    while url.ends_with('/') && url.len() > 1 {
        // Safe: `ends_with('/')` guarantees last char is one byte '/'.
        url.pop();
    }
    url
}

fn is_iso_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 {
        return false;
    }
    let dash_at = |i: usize| bytes.get(i).is_some_and(|b| *b == b'-');
    let digits_at = |(from, to): (usize, usize)| {
        bytes
            .get(from..to)
            .is_some_and(|slice| slice.iter().all(u8::is_ascii_digit))
    };
    dash_at(4) && dash_at(7) && digits_at((0, 4)) && digits_at((5, 7)) && digits_at((8, 10))
}

/// Which half of a header cannot be sent as written.
enum HeaderFlaw {
    /// Blank, or holding a space or a control character.
    Name,
    /// Holding a control character.
    Value,
}

fn header_flaw(name: &str, value: &str) -> Option<HeaderFlaw> {
    if name.trim().is_empty() || name.chars().any(char::is_control) || name.contains(' ') {
        Some(HeaderFlaw::Name)
    } else if value.chars().any(char::is_control) || value.contains('\0') {
        Some(HeaderFlaw::Value)
    } else {
        None
    }
}

/// Refuse a probe header that cannot be sent as written.
fn validate_header_entry(provider: &ProviderId, name: &str, value: &str) -> Result<()> {
    match header_flaw(name, value) {
        Some(HeaderFlaw::Name) => Err(CoreError::Validation {
            field: "headers".to_owned(),
            reason: format!("provider `{provider}` header name `{name}` invalid"),
        }),
        Some(HeaderFlaw::Value) => Err(CoreError::Validation {
            field: "headers".to_owned(),
            reason: format!(
                "provider `{provider}` header `{name}` value contains control characters"
            ),
        }),
        None => Ok(()),
    }
}

/// Words that make a static header's name or value read as a credential.
const CREDENTIAL_WORDS: [&str; 11] = [
    "authorization",
    "auth",
    "bearer",
    "token",
    "apikey",
    "key",
    "secret",
    "cookie",
    "password",
    "passwd",
    "credential",
];

/// Whether a static header's name or value reads as a credential: one of
/// [`CREDENTIAL_WORDS`] as a word, or a secret-shaped value.
fn reads_as_credential(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            CREDENTIAL_WORDS
                .iter()
                .any(|w| w.eq_ignore_ascii_case(word))
        })
        || contains_secret_shaped_value(text)
}

/// Why a static header on `field` cannot go into a harness config as a
/// literal. The loader and the render both ask; the reason never has the value.
pub(crate) fn static_header_refusal(field: &str, name: &str, value: &str) -> Option<String> {
    if reads_as_credential(name) {
        return Some(format!(
            "has a credential-bearing header name in `{field}`; provider data must not carry secrets"
        ));
    }
    // Before the checks that name the header: a malformed one may be a header
    // line pasted whole into the name, whatever shape its secret has.
    if let Some(flaw) = header_flaw(name, value) {
        let what = match flaw {
            HeaderFlaw::Name => "its name is blank or holds a space or a control character",
            HeaderFlaw::Value => "its value holds a control character",
        };
        return Some(format!("has a malformed header in `{field}`: {what}"));
    }
    if name.contains('.') {
        return Some(format!(
            "header {name:?} in `{field}` cannot be one config key: a header name must not contain `.`"
        ));
    }
    if value.contains("${ENV:") {
        return Some(format!(
            "header {name:?} in `{field}` is an env placeholder; a static header carries a literal"
        ));
    }
    reads_as_credential(value).then(|| {
        format!(
            "header {name:?} in `{field}` has a secret-bearing value; provider data must not carry secrets"
        )
    })
}

/// Refuse a static header that cannot go into a harness config as a literal.
fn validate_static_header(
    provider: &ProviderId,
    field: &str,
    name: &str,
    value: &str,
) -> Result<()> {
    static_header_refusal(field, name, value).map_or(Ok(()), |reason| {
        Err(CoreError::Validation {
            field: field.to_owned(),
            reason: format!("provider `{provider}` {reason}"),
        })
    })
}

/// Whether `text` contains `sk-` (or `sk-live-`) followed by a run of 16+
/// token characters; documentation placeholders like `sk-...` do not match.
pub(crate) fn contains_secret_shaped_value(text: &str) -> bool {
    fn is_token_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
    }
    for marker in ["sk-", "sk-live-"] {
        let mut search_from = 0;
        while let Some(found) = text.get(search_from..).and_then(|rest| rest.find(marker)) {
            let after_start = search_from + found + marker.len();
            let run = text.get(after_start..).map_or(0, |rest| {
                rest.chars().take_while(|c| is_token_char(*c)).count()
            });
            if run >= 16 {
                return true;
            }
            search_from = after_start;
        }
    }
    false
}

/// Whether `name` is a plain identifier, so it cannot break out of a
/// reference a harness substitutes, such as `{env:NAME}`.
pub(crate) fn is_env_var_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_valid_base_url(url: &str) -> (bool, String) {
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
    let host_end = scheme_rest
        .find(['/', '?', '#'])
        .unwrap_or(scheme_rest.len());
    let host_with_port = scheme_rest.get(0..host_end).unwrap_or_default();
    if host_with_port.contains('@') {
        return (false, "must not contain userinfo".to_owned());
    }
    let host = host_with_port.split(':').next().unwrap_or_default();
    if host.is_empty() {
        return (false, "missing host".to_owned());
    }
    // Allow localhost and loopback, otherwise require dot.
    let is_local = host == "localhost" || host == "127.0.0.1" || host == "::1";
    if !is_local && !host.contains('.') {
        return (false, "host must contain '.' or be localhost".to_owned());
    }
    (true, "ok".to_owned())
}

/// Raw JSON for bundled providers, checked in at
/// `crates/superai-core/assets/providers.json` and embedded via `include_str!`.
pub const BUNDLED_PROVIDERS_JSON: &str = include_str!("../assets/providers.json");

/// Load providers from the bundled `assets/providers.json`, validating
/// each definition and rejecting duplicates. The asset is a compile-time
/// constant, so the validated list is cached after the first call.
pub fn load_bundled_providers() -> Result<Vec<ProviderDefinition>> {
    Ok(bundled_providers()?.to_vec())
}

/// The validated bundled providers as a static slice: same validation and
/// caching as [`load_bundled_providers`] without the per-call copy.
pub(crate) fn bundled_providers() -> Result<&'static [ProviderDefinition]> {
    static CACHED: OnceLock<Vec<ProviderDefinition>> = OnceLock::new();
    if let Some(providers) = CACHED.get() {
        return Ok(providers);
    }
    let providers: Vec<ProviderDefinition> =
        serde_json::from_str(BUNDLED_PROVIDERS_JSON).map_err(|source| CoreError::Parse {
            path: PathBuf::from("assets/providers.json"),
            kind: "json".to_owned(),
            message: source.to_string(),
        })?;
    for p in &providers {
        p.validate()?;
    }
    validate_no_duplicates(&providers)?;
    Ok(CACHED.get_or_init(|| providers))
}

/// Result of a health probe; `base_url` and `reason` are redacted and
/// never carry raw secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthProbeResult {
    /// Provider id as string.
    pub provider: String,
    /// Base URL probed (redacted).
    pub base_url: String,
    /// Whether the URL is syntactically valid and healthy.
    pub valid: bool,
    /// Reason for validity or failure (redacted).
    pub reason: String,
}

/// Health probe validating URL format, timeout bounds, and private policy;
/// no network in the default path (mocks via `crate::health`).
pub fn health_probe(provider: &ProviderDefinition) -> HealthProbeResult {
    let cfg = crate::health::HealthConfig::default();
    let res = crate::health::health_probe(provider, &cfg);
    HealthProbeResult {
        provider: res.provider,
        base_url: res.base_url_redacted,
        valid: res.valid,
        reason: res.reason,
    }
}

/// Validate a raw URL string without a provider; same bounded, redacted
/// validation as the provider probe.
pub fn health_probe_url(url: &str) -> HealthProbeResult {
    let cfg = crate::health::HealthConfig::default();
    let res = crate::health::health_probe_url(url, &cfg);
    HealthProbeResult {
        provider: res.provider,
        base_url: res.base_url_redacted,
        valid: res.valid,
        reason: res.reason,
    }
}

/// Kind of sink where an ephemeral API key may be written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiKeySinkKind {
    /// Harness config field (JSON/TOML/YAML) under the instance isolated root.
    ConfigField,
    /// Harness-supported env file under the isolated root (e.g. `.env`).
    EnvFile,
    /// Wrapper reference to an externally set env var (no secret in wrapper).
    WrapperEnvRef,
    /// Harness-supported helper/command reference.
    Helper,
}

impl std::fmt::Display for ApiKeySinkKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::ConfigField => "config_field",
            Self::EnvFile => "env_file",
            Self::WrapperEnvRef => "wrapper_env_ref",
            Self::Helper => "helper",
        };
        f.write_str(s)
    }
}

/// Resolved sink for an API key write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeySink {
    /// Kind of sink.
    pub kind: ApiKeySinkKind,
    /// Config surface id (e.g. `settings.json` or `.env`).
    pub surface_id: String,
    /// Selector inside the surface (e.g. `env.ANTHROPIC_API_KEY`).
    pub selector: String,
    /// Human description of the destination.
    pub description: String,
}

/// Preview of where an ephemeral API key would be written: destination and
/// auth style only, with a `[REDACTED]` placeholder, never the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyPreview {
    /// Sink that would receive the key.
    pub sink: ApiKeySink,
    /// Auth style used for the provider.
    pub auth_style: AuthStyle,
    /// Destination path (absolute) where the secret would be written.
    pub destination: String,
    /// Redacted placeholder (never the raw key).
    pub redacted: String,
    /// Non-fatal warnings reported by the commit boundary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Validate a raw API key (PRV-04): non-empty, no controls/NUL, 4 KiB cap;
/// prefix checked only when documented; the value never echoes.
pub fn validate_api_key_value(provider: &ProviderDefinition, key: &str) -> Result<()> {
    if key.trim().is_empty() {
        return Err(CoreError::Validation {
            field: "api_key".to_owned(),
            reason: format!("api key for provider `{}` must not be empty", provider.id),
        });
    }
    if key.chars().any(char::is_control) {
        return Err(CoreError::Validation {
            field: "api_key".to_owned(),
            reason: "api key must not contain control characters".to_owned(),
        });
    }
    if key.contains('\0') {
        return Err(CoreError::Validation {
            field: "api_key".to_owned(),
            reason: "api key must not contain NUL".to_owned(),
        });
    }
    if key.len() > 4096 {
        return Err(CoreError::Validation {
            field: "api_key".to_owned(),
            reason: "api key exceeds 4 KiB limit".to_owned(),
        });
    }
    if let Some(prefix) = provider.auth.key_prefix.as_deref()
        && !key.starts_with(prefix)
    {
        return Err(CoreError::SecretValidation {
            field: "api_key".to_owned(),
            reason: format!(
                "key for provider `{}` does not match the documented prefix `{prefix}`",
                provider.id
            ),
            redacted: RedactedString::new(key),
        });
    }
    // Allow ${ENV_VAR} references only for WrapperEnvRef sink path, not for literal writes.
    // We don't reject here; sink selection will enforce the right handling.
    Ok(())
}

/// Resolve the harness-supported api-key sink: a writable surface with an
/// api-key-shaped selector, else an env file; never registry/logs/keychain.
pub fn resolve_api_key_sink(adapter: &dyn Adapter) -> Result<ApiKeySink> {
    resolve_api_key_sink_in(&adapter.config_surfaces(), &adapter.id())
}

/// [`resolve_api_key_sink`] over a surface list the caller already built,
/// so one flow does not rebuild the adapter's surfaces per step.
pub(crate) fn resolve_api_key_sink_in(
    surfaces: &[ConfigSurface],
    harness: &str,
) -> Result<ApiKeySink> {
    // Prefer a writable document surface with an api-key-shaped owned selector.
    for surface in surfaces {
        if surface.ownership == SurfaceOwnership::ExternalSecretStore {
            continue;
        }
        if matches!(
            surface.kind,
            DocumentKind::Sqlite
                | DocumentKind::Keychain
                | DocumentKind::Opaque
                | DocumentKind::Executable
        ) {
            continue;
        }
        let is_writable = matches!(
            surface.ownership,
            SurfaceOwnership::UserEditable | SurfaceOwnership::SuperaiCreated
        );
        if !is_writable {
            continue;
        }
        for sel in &surface.owned_selectors {
            let lower = sel.to_ascii_lowercase();
            if lower.contains("api_key")
                || lower.contains("apikey")
                || lower.contains("api-key")
                || lower.contains("auth_token")
            {
                return Ok(ApiKeySink {
                    kind: ApiKeySinkKind::ConfigField,
                    surface_id: surface.id.clone(),
                    selector: sel.clone(),
                    description: format!(
                        "harness config field `{}` in surface `{}` (instance root)",
                        sel, surface.id
                    ),
                });
            }
        }
    }
    // Second, an env file under the isolated root.
    for surface in surfaces {
        if surface.kind == DocumentKind::Env
            && matches!(
                surface.ownership,
                SurfaceOwnership::UserEditable | SurfaceOwnership::SuperaiCreated
            )
            && matches!(
                surface.scope,
                crate::adapter::ConfigScope::Instance | crate::adapter::ConfigScope::User
            )
        {
            let selector = surface
                .owned_selectors
                .first()
                .cloned()
                .unwrap_or_else(|| "ANTHROPIC_API_KEY".to_owned());
            return Ok(ApiKeySink {
                kind: ApiKeySinkKind::EnvFile,
                surface_id: surface.id.clone(),
                selector,
                description: format!("env file `{}` under isolated root", surface.id),
            });
        }
    }
    // No generic wrapper literal sink is invented: without a declared
    // config/env sink the placement is Unsupported.
    Err(CoreError::UnsupportedOperation {
        harness: harness.to_owned(),
        operation: "place_api_key".to_owned(),
        reason: "harness declares no writable config or env sink for api key".to_owned(),
    })
}

/// Preview where an ephemeral key would be written (redacted); the raw
/// key never appears in the returned value or in logs.
pub fn preview_api_key_placement(
    key: &RedactedString,
    provider: &ProviderDefinition,
    adapter: &dyn Adapter,
    instance: &Instance,
) -> Result<ApiKeyPreview> {
    let raw = key.expose_secret();
    validate_api_key_value(provider, raw)?;
    let sink = resolve_api_key_sink(adapter)?;
    // Destination: instance isolated root + surface id (best-effort)
    let dest = crate::paths::join_surface_path(instance.config_root.as_path(), &sink.surface_id)
        .display()
        .to_string();
    Ok(ApiKeyPreview {
        sink,
        auth_style: provider.auth_style.clone(),
        destination: dest,
        redacted: RedactedString::placeholder().to_owned(),
        warnings: Vec::new(),
    })
}

/// Write an ephemeral key only to the harness-declared sink: backup when
/// present, atomic write with 0o600 set on the staged fd; never registry/logs.
pub fn commit_api_key(
    key: &RedactedString,
    provider: &ProviderDefinition,
    adapter: &dyn Adapter,
    instance: &Instance,
) -> Result<ApiKeyPreview> {
    let raw = key.expose_secret();
    validate_api_key_value(provider, raw)?;
    let sink = resolve_api_key_sink(adapter)?;
    let dest_path =
        crate::paths::join_surface_path(instance.config_root.as_path(), &sink.surface_id);
    std::fs::create_dir_all(instance.config_root.as_path()).map_err(|e| {
        CoreError::InvalidPath {
            kind: "config_root".to_owned(),
            value: instance.config_root.to_string(),
            reason: format!("cannot create config root: {e}"),
        }
    })?;
    let warnings = match sink.kind {
        ApiKeySinkKind::ConfigField => {
            write_config_field(&dest_path, &sink.selector, raw, adapter)?
        }
        ApiKeySinkKind::EnvFile => write_env_file(&dest_path, &sink.selector, raw)?,
        ApiKeySinkKind::WrapperEnvRef | ApiKeySinkKind::Helper => {
            return Err(CoreError::UnsupportedOperation {
                harness: adapter.id().to_string(),
                operation: "place_api_key".to_owned(),
                reason:
                    "wrapper/helper sink requires caller to set external env var, not literal write"
                        .to_owned(),
            });
        }
    };
    // The preview carries the redacted placeholder only; `raw` never leaves
    // this function except into the sink write.
    Ok(ApiKeyPreview {
        sink,
        auth_style: provider.auth_style.clone(),
        destination: dest_path.display().to_string(),
        redacted: RedactedString::placeholder().to_owned(),
        warnings,
    })
}

fn write_config_field(
    dest: &Path,
    selector: &str,
    secret: &str,
    adapter: &dyn Adapter,
) -> Result<Vec<String>> {
    // Read the existing document if present, else start an empty object;
    // unmodelled keys ride through untouched.
    let existing: Option<Value> = if dest.exists() {
        let bytes = std::fs::read(dest).map_err(|e| CoreError::InvalidPath {
            kind: "read".to_owned(),
            value: dest.display().to_string(),
            reason: format!("cannot read destination: {e}"),
        })?;
        if bytes.is_empty() {
            None
        } else {
            let v: Value = serde_json::from_slice(&bytes).map_err(|e| CoreError::Parse {
                path: dest.to_path_buf(),
                kind: "json".to_owned(),
                message: e.to_string(),
            })?;
            Some(v)
        }
    } else {
        None
    };
    let mut root = existing.unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    let not_an_object = || CoreError::Validation {
        field: "selector".to_owned(),
        reason: format!("selector `{selector}` does not address an object"),
    };
    let after_key = selector.strip_prefix("key:").unwrap_or(selector);
    let sel = after_key.strip_prefix("env.").unwrap_or(after_key);
    let (target_obj, leaf_key) = if selector.contains("env.") {
        if !root.is_object() {
            root = Value::Object(serde_json::Map::new());
        }
        let Some(map) = root.as_object_mut() else {
            return Err(not_an_object());
        };
        let env_entry = map
            .entry("env".to_owned())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !env_entry.is_object() {
            *env_entry = Value::Object(serde_json::Map::new());
        }
        (
            env_entry,
            sel.split('.').next_back().unwrap_or(sel).to_owned(),
        )
    } else if sel.contains('.') {
        let parts: Vec<&str> = sel.split('.').collect();
        let leaf = parts.last().copied().unwrap_or(sel).to_owned();
        let mut cur = &mut root;
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if !cur.is_object() {
                *cur = Value::Object(serde_json::Map::new());
            }
            let Some(map) = cur.as_object_mut() else {
                return Err(not_an_object());
            };
            cur = map
                .entry((*part).to_owned())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
        }
        (cur, leaf)
    } else {
        (&mut root, sel.to_owned())
    };
    if let Some(obj) = target_obj.as_object_mut() {
        obj.insert(leaf_key, Value::String(secret.to_owned()));
    } else {
        return Err(not_an_object());
    }
    let new_bytes = serde_json::to_vec_pretty(&root).map_err(|e| CoreError::InvalidPath {
        kind: "serialize".to_owned(),
        value: dest.display().to_string(),
        reason: format!("cannot serialize json: {e}"),
    })?;
    let report =
        crate::raw_editor::commit_for_adapter_with_mode(dest, &new_bytes, None, adapter, 0o600)?;
    Ok(report.warnings)
}

fn write_env_file(dest: &Path, var: &str, secret: &str) -> Result<Vec<String>> {
    if var.trim().is_empty() || var.chars().any(char::is_control) || var.contains('=') {
        return Err(CoreError::Validation {
            field: "env_var".to_owned(),
            reason: format!("invalid env var name `{var}`"),
        });
    }
    let content = if dest.exists() {
        std::fs::read_to_string(dest).map_err(|e| CoreError::InvalidPath {
            kind: "read".to_owned(),
            value: dest.display().to_string(),
            reason: format!("cannot read env file: {e}"),
        })?
    } else {
        String::new()
    };
    // Preserve other lines, replace or append var.
    let mut lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
    let mut found = false;
    for line in &mut lines {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if let Some(eq) = trimmed.find('=') {
            let key = trimmed.get(0..eq).map_or("", |s| s.trim());
            if key == var {
                *line = format!("{var}={secret}");
                found = true;
                break;
            }
        }
    }
    if !found {
        lines.push(format!("{var}={secret}"));
    }
    let new_content = lines.join("\n") + "\n";
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| CoreError::InvalidPath {
            kind: "env_parent".to_owned(),
            value: parent.display().to_string(),
            reason: format!("cannot create parent: {e}"),
        })?;
    }
    // Stage with 0o600 on the open fd before bytes land or rename runs.
    let report = superai_config::transaction::commit_file_with_mode(
        "provider-env",
        dest,
        new_content.as_bytes(),
        superai_config::document::DocumentKind::Env,
        0o600,
    )
    .map_err(CoreError::Config)?;
    Ok(report.warnings)
}

/// Load definitions from a file (JSON/YAML) or a directory (every
/// `*.json`/`*.yaml`/`*.yml` inside, non-recursive); all are validated.
pub fn load_provider_defs(path: &Path) -> Result<Vec<ProviderDefinition>> {
    if !path.exists() {
        return Err(CoreError::InvalidPath {
            kind: "provider_defs".to_owned(),
            value: path.display().to_string(),
            reason: "path does not exist".to_owned(),
        });
    }
    if path.is_dir() {
        load_from_dir(path)
    } else {
        load_from_file(path)
    }
}

fn load_from_dir(dir: &Path) -> Result<Vec<ProviderDefinition>> {
    let entries = std::fs::read_dir(dir).map_err(|source| CoreError::InvalidPath {
        kind: "provider_defs".to_owned(),
        value: dir.display().to_string(),
        reason: format!("cannot read directory: {source}"),
    })?;
    let mut all: Vec<ProviderDefinition> = Vec::new();
    for entry_res in entries {
        let entry = entry_res.map_err(|source| CoreError::InvalidPath {
            kind: "provider_defs".to_owned(),
            value: dir.display().to_string(),
            reason: format!("cannot read dir entry: {source}"),
        })?;
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase();
        let is_provider_file = ext == "json" || ext == "yaml" || ext == "yml";
        if !is_provider_file {
            continue;
        }
        let mut providers = load_from_file(&p)?;
        all.append(&mut providers);
    }
    validate_no_duplicates(&all)?;
    Ok(all)
}

fn load_from_file(path: &Path) -> Result<Vec<ProviderDefinition>> {
    let text = std::fs::read_to_string(path).map_err(|source| CoreError::InvalidPath {
        kind: "provider_defs".to_owned(),
        value: path.display().to_string(),
        reason: format!("cannot read file: {source}"),
    })?;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_lowercase();
    let providers = if ext == "json" {
        parse_json_providers(&text, path)?
    } else if ext == "yaml" || ext == "yml" {
        parse_yaml_providers(&text, path)?
    } else {
        // Fallback: try JSON then YAML.
        parse_json_providers(&text, path).or_else(|_| parse_yaml_providers(&text, path))?
    };
    for p in &providers {
        p.validate()?;
    }
    validate_no_duplicates(&providers)?;
    Ok(providers)
}

fn parse_json_providers(text: &str, path: &Path) -> Result<Vec<ProviderDefinition>> {
    if let Ok(vec) = serde_json::from_str::<Vec<ProviderDefinition>>(text) {
        return Ok(vec);
    }
    match serde_json::from_str::<ProviderDefinition>(text) {
        Ok(single) => Ok(vec![single]),
        Err(source) => Err(CoreError::Parse {
            path: path.to_path_buf(),
            kind: "json".to_owned(),
            message: source.to_string(),
        }),
    }
}

fn parse_yaml_providers(text: &str, path: &Path) -> Result<Vec<ProviderDefinition>> {
    if let Ok(vec) = yaml_serde::from_str::<Vec<ProviderDefinition>>(text) {
        return Ok(vec);
    }
    match yaml_serde::from_str::<ProviderDefinition>(text) {
        Ok(single) => Ok(vec![single]),
        Err(source) => Err(CoreError::Parse {
            path: PathBuf::from(path),
            kind: "yaml".to_owned(),
            message: source.to_string(),
        }),
    }
}

/// Refuse two definitions that share an id or a normalized base URL.
pub(crate) fn validate_no_duplicates(providers: &[ProviderDefinition]) -> Result<()> {
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_urls: HashMap<String, String> = HashMap::new();
    for p in providers {
        let id_norm = p.id.normalized();
        if seen_ids.contains(&id_norm) {
            return Err(CoreError::Validation {
                field: "id".to_owned(),
                reason: format!("duplicate provider id `{}`", p.id),
            });
        }
        seen_ids.insert(id_norm);
        let norm_url = p.normalized_base_url();
        if let Some(existing) = seen_urls.get(&norm_url) {
            return Err(CoreError::Validation {
                field: "base_url".to_owned(),
                reason: format!(
                    "duplicate normalized base_url `{}` for providers `{existing}` and `{}`",
                    p.base_url, p.id
                ),
            });
        }
        seen_urls.insert(norm_url, p.id.to_string());
    }
    Ok(())
}

/// Where definitions superai stores itself live, under the user's home.
pub(crate) fn user_providers_dir(home: &Path) -> PathBuf {
    home.join(".superai").join("providers")
}

/// The definitions stored under `<home>/.superai/providers`, read fresh on
/// every call; none stored yet reads as empty.
pub fn load_user_providers(home: &Path) -> Result<Vec<ProviderDefinition>> {
    let dir = user_providers_dir(home);
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        // Any other state goes through the loader, which names what it cannot read.
        _ => load_provider_defs(&dir),
    }
}

/// Every definition an id can name: the bundled ones and those under
/// `<home>/.superai/providers`, with a duplicate across the two refused.
pub(crate) fn load_all_providers(home: Option<&Path>) -> Result<Vec<ProviderDefinition>> {
    let mut all = bundled_providers()?.to_vec();
    if let Some(home) = home {
        all.extend(load_user_providers(home)?);
    }
    validate_no_duplicates(&all)?;
    Ok(all)
}

#[cfg(test)]
mod tests {
    #![expect(clippy::assertions_on_result_states, reason = "explicit Ok/Err checks")]
    use super::*;
    use crate::ids::{HarnessId, InstanceId, InstanceName};
    use crate::instance::TemplateRef;
    use crate::paths::AbsolutePath;
    use crate::state::{InstanceOrigin, Isolation, Ownership};
    use std::time::Duration;

    #[test]
    fn base_url_refuses_userinfo() {
        assert!(!is_valid_base_url("https://user.name:hunter2@api.example.com").0);
        assert!(!is_valid_base_url("https://token@api.example.com/v1").0);
        assert!(is_valid_base_url("https://api.example.com/v1").0);
        assert!(is_valid_base_url("https://api.example.com/v1?next=a@b").0);
    }

    fn def(id: &str, base_url: &str) -> ProviderDefinition {
        ProviderDefinition::new(ProviderId::new(id).unwrap(), base_url)
    }

    fn tmp_dir(name: &str) -> PathBuf {
        crate::test_util::temp_dir_unique(&format!("provider-{name}"))
    }

    /// Write a fake `claude` binary answering `--version` parseably, so
    /// the version gate never probes a real host install.
    fn write_fake_claude(dir: &Path) -> PathBuf {
        #[cfg(unix)]
        {
            let path = dir.join("claude");
            std::fs::write(
                &path,
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"1.2.3 (Claude Code)\"; exit 0; fi\necho \"Usage: claude\"\n",
            )
            .unwrap();
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mut perms = std::fs::metadata(&path).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&path, perms).unwrap();
            }
            path
        }
        #[cfg(not(unix))]
        {
            // Windows cannot exec a `#!/bin/sh` script; a batch stub answers
            // the same probe through cmd.exe.
            let path = dir.join("claude.bat");
            std::fs::write(
                &path,
                "@echo off\r\nif \"%1\"==\"--version\" (echo 1.2.3) else (echo Usage: claude)\r\n",
            )
            .unwrap();
            path
        }
    }

    fn single_provider_json(id: &str, base_url: &str) -> String {
        format!(
            r#"{{
  "id": "{id}",
  "display_name": "{id} display",
  "base_url": "{base_url}",
  "auth_style": "bearer",
  "protocol": "openai_chat",
  "model_list": [
    {{"id": "model-a", "status": "active"}},
    {{"id": "model-b", "status": "active"}}
  ],
  "defaults": {{"default_model": "model-a"}},
  "status": "active"
}}"#
        )
    }

    fn sample_instance(dir: &Path, name: &str) -> Instance {
        let config_root = dir.join(name);
        std::fs::create_dir_all(&config_root).unwrap();
        Instance {
            id: InstanceId::new(&format!("id-{name}-{}", std::process::id())).unwrap(),
            name: InstanceName::new(name).unwrap(),
            harness: HarnessId::new("claude-code").unwrap(),
            config_root: AbsolutePath::from_path(&config_root).unwrap(),
            binary: None,
            wrapper: None,
            isolation: Isolation::RelocatedRoot,
            origin: InstanceOrigin::Created,
            ownership: Ownership::SuperaiCreated,
            template: Some(TemplateRef {
                name: crate::ids::TemplateId::new("claude-glm").unwrap(),
                version: crate::ids::TemplateVersion::new("1.2.0").unwrap(),
            }),
            created_at: "2026-08-26T12:00:00Z".to_owned(),
            adapter_revision: "0.1.0".to_owned(),
        }
    }

    #[test]
    fn load_single_json_file() {
        let dir = tmp_dir("single");
        let path = dir.join("provider.json");
        let json = single_provider_json("synthetic-provider-xyz", "https://api.example.com");
        std::fs::write(&path, json).unwrap();
        let out = load_provider_defs(&path).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id.as_str(), "synthetic-provider-xyz");
        assert_eq!(out[0].base_url, "https://api.example.com");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn data_only_adding_provider_requires_no_code_change() {
        let dir = tmp_dir("data-only");
        for (id, url) in [
            ("prov-a", "https://a.example.com"),
            ("prov-b", "https://b.example.com"),
        ] {
            let path = dir.join(format!("{id}.json"));
            std::fs::write(&path, single_provider_json(id, url)).unwrap();
        }
        let first = load_provider_defs(&dir).unwrap();
        assert_eq!(first.len(), 2);

        let new_json = single_provider_json("synthetic-new-99", "https://new.example.com");
        std::fs::write(dir.join("synthetic-new-99.json"), new_json).unwrap();
        let second = load_provider_defs(&dir).unwrap();
        assert_eq!(second.len(), 3);
        assert!(second.iter().any(|p| p.id.as_str() == "synthetic-new-99"));
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn load_yaml_file() {
        let dir = tmp_dir("yaml");
        let path = dir.join("provider.yaml");
        let yaml = r"
id: yaml-provider
display_name: YAML Provider
base_url: https://yaml.example.com
auth_style: bearer
protocol: anthropic
model_list:
  - id: model-x
    status: active
defaults:
  default_model: model-x
status: active
";
        std::fs::write(&path, yaml).unwrap();
        let out = load_provider_defs(&path).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id.as_str(), "yaml-provider");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn load_array_json() {
        let dir = tmp_dir("array");
        let path = dir.join("providers.json");
        let json = format!(
            "[{}, {}]",
            single_provider_json("arr-a", "https://arr-a.example.com"),
            single_provider_json("arr-b", "https://arr-b.example.com")
        );
        std::fs::write(&path, json).unwrap();
        let out = load_provider_defs(&path).unwrap();
        assert_eq!(out.len(), 2);
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn validation_rejects_duplicate_model_ids() {
        let json = r#"{
  "id": "dup-model-prov",
  "base_url": "https://dup.example.com",
  "auth_style": "bearer",
  "model_list": [
    {"id": "dup", "status": "active"},
    {"id": "dup", "status": "active"}
  ],
  "defaults": {"default_model": "dup"}
}"#;
        let def: ProviderDefinition = serde_json::from_str(json).unwrap();
        def.validate().unwrap_err();
    }

    #[test]
    fn validation_rejects_missing_default() {
        let json = r#"{
  "id": "missing-default",
  "base_url": "https://missing.example.com",
  "auth_style": "bearer",
  "model_list": [
    {"id": "a", "status": "active"}
  ],
  "defaults": {"default_model": "not-there"}
}"#;
        let def: ProviderDefinition = serde_json::from_str(json).unwrap();
        def.validate().unwrap_err();
    }

    #[test]
    fn validation_rejects_retired_default_for_active_provider() {
        let json = r#"{
  "id": "retired-default",
  "base_url": "https://retired.example.com",
  "auth_style": "bearer",
  "status": "active",
  "model_list": [
    {"id": "old", "status": "retired"}
  ],
  "defaults": {"default_model": "old"}
}"#;
        let def: ProviderDefinition = serde_json::from_str(json).unwrap();
        def.validate().unwrap_err();
    }

    #[test]
    fn duplicate_normalized_url_rejected() {
        let dir = tmp_dir("dup-url");
        std::fs::write(
            dir.join("a.json"),
            single_provider_json("dup-url-a", "https://dup.example.com/"),
        )
        .unwrap();
        std::fs::write(
            dir.join("b.json"),
            single_provider_json("dup-url-b", "https://dup.example.com"),
        )
        .unwrap();
        load_provider_defs(&dir).unwrap_err();
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn duplicate_id_case_fold_rejected() {
        let dir = tmp_dir("dup-id");
        std::fs::write(
            dir.join("a.json"),
            single_provider_json("DupID", "https://a.example.com"),
        )
        .unwrap();
        std::fs::write(
            dir.join("b.json"),
            single_provider_json("dupid", "https://b.example.com"),
        )
        .unwrap();
        load_provider_defs(&dir).unwrap_err();
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn stored_definitions_load_beside_the_bundled_ones() {
        let home = tmp_dir("user-home");
        assert!(load_user_providers(&home).unwrap().is_empty());
        let bundled = load_bundled_providers().unwrap().len();

        std::fs::create_dir_all(user_providers_dir(&home)).unwrap();
        std::fs::write(
            user_providers_dir(&home).join("stored.json"),
            single_provider_json("stored-prov", "http://127.0.0.1:9000/providers/x/v1"),
        )
        .unwrap();
        let stored = load_user_providers(&home).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(load_all_providers(Some(&home)).unwrap().len(), bundled + 1);
        assert_eq!(load_all_providers(None).unwrap().len(), bundled);

        // A second read sees the disk, not the last one: a removed file is gone.
        std::fs::remove_file(user_providers_dir(&home).join("stored.json")).unwrap();
        assert_eq!(load_all_providers(Some(&home)).unwrap().len(), bundled);
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn a_stored_file_that_repeats_a_bundled_provider_or_will_not_parse_refuses_the_catalog() {
        let home = tmp_dir("user-dup");
        std::fs::create_dir_all(user_providers_dir(&home)).unwrap();
        let file = user_providers_dir(&home).join("again.json");
        std::fs::write(
            &file,
            single_provider_json("anthropic", "https://else.example.com"),
        )
        .unwrap();
        let err = load_all_providers(Some(&home)).unwrap_err();
        assert!(err.to_string().contains("duplicate provider id"), "{err}");

        std::fs::write(
            &file,
            single_provider_json("same-url", "https://api.anthropic.com/"),
        )
        .unwrap();
        let err = load_all_providers(Some(&home)).unwrap_err();
        assert!(
            err.to_string().contains("duplicate normalized base_url"),
            "{err}"
        );

        std::fs::write(&file, "not a definition").unwrap();
        assert!(matches!(
            load_user_providers(&home),
            Err(CoreError::Parse { .. })
        ));
        drop(std::fs::remove_dir_all(&home));
    }

    #[test]
    fn health_probe_valid_and_invalid() {
        let valid = def("test-valid", "https://api.example.com");
        let ok = health_probe(&valid);
        assert!(ok.valid, "expected valid for https url: {}", ok.reason);

        let invalid = def("test-invalid", "file:///etc/passwd");
        let bad = health_probe(&invalid);
        assert!(!bad.valid);
        assert!(!bad.reason.is_empty());

        let url_only = health_probe_url("https://api.example.com/v1");
        assert!(url_only.valid);
        let url_bad = health_probe_url("ftp://example.com");
        assert!(!url_bad.valid);
    }

    #[test]
    fn health_probe_allows_localhost() {
        let local = ProviderDefinition {
            auth_style: AuthStyle::None,
            protocol: Protocol::Other,
            ..def("local-prov", "http://localhost:8080")
        };
        let r = health_probe(&local);
        assert!(r.valid, "localhost should be valid: {}", r.reason);
    }

    #[test]
    fn health_probe_rejects_spaces_and_controls() {
        assert!(!health_probe_url("https://api.example .com").valid);
        assert!(!health_probe_url("https://api.example.com\n").valid);
        assert!(!health_probe_url("not-a-url").valid);
        assert!(!health_probe_url("").valid);
    }

    #[test]
    fn parse_preserves_no_secret() {
        // Ensure secret never appears in debug/serialize of provider (no secret field exists).
        let json = single_provider_json("no-secret", "https://api.example.com");
        let def: ProviderDefinition = serde_json::from_str(&json).unwrap();
        let debug = format!("{def:?}");
        assert!(!debug.contains("sk-"));
        let ser = serde_json::to_string(&def).unwrap();
        assert!(!ser.contains("sk-"));
    }

    #[test]
    fn load_nonexistent_path_errors() {
        let p = crate::test_util::tmp_abs("superai-nonexistent-xyz-9999").join("nope.json");
        load_provider_defs(&p).unwrap_err();
    }

    #[test]
    fn no_hardcoded_provider_list() {
        let dir = tmp_dir("empty");
        let out = load_provider_defs(&dir).unwrap();
        assert!(
            out.is_empty(),
            "empty dir must yield empty, not hardcoded list"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn round_trip_serialization() {
        let json = single_provider_json("round-trip", "https://rt.example.com");
        let def: ProviderDefinition = serde_json::from_str(&json).unwrap();
        let back_json = serde_json::to_string(&def).unwrap();
        let back: ProviderDefinition = serde_json::from_str(&back_json).unwrap();
        assert_eq!(def, back);
        let yaml = yaml_serde::to_string(&def).unwrap();
        let from_yaml: ProviderDefinition = yaml_serde::from_str(&yaml).unwrap();
        assert_eq!(def.id, from_yaml.id);
        assert_eq!(def.base_url, from_yaml.base_url);
    }

    #[test]
    fn dir_ignores_non_provider_files() {
        let dir = tmp_dir("ignore-non");
        std::fs::write(dir.join("readme.md"), "# hello").unwrap();
        std::fs::write(
            dir.join("good.json"),
            single_provider_json("good-one", "https://good.example.com"),
        )
        .unwrap();
        let out = load_provider_defs(&dir).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id.as_str(), "good-one");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn missing_file_has_valid_error() {
        let dir = tmp_dir("bad-json");
        let path = dir.join("bad.json");
        std::fs::write(&path, "{ not valid json").unwrap();
        load_provider_defs(&path).unwrap_err();
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn bundled_providers_load_examples() {
        let bundled = load_bundled_providers().unwrap();
        assert!(
            bundled.len() >= 3,
            "expected at least 3 bundled providers, got {}",
            bundled.len()
        );
        let ids: Vec<String> = bundled.iter().map(|p| p.id.as_str().to_owned()).collect();
        for expected in ["anthropic", "glm", "minimax"] {
            assert!(
                ids.iter().any(|id| id == expected),
                "bundled missing {expected}: {ids:?}"
            );
        }
        for p in &bundled {
            assert!(
                p.validate().is_ok(),
                "bundled provider {} failed validation",
                p.id
            );
        }
        // Policy strings legitimately contain `sk-...` placeholders; a
        // secret VALUE is `sk-` plus a long token run.
        let secret_value = |text: &str| contains_secret_shaped_value(text);
        let raw = BUNDLED_PROVIDERS_JSON;
        assert!(
            !secret_value(raw),
            "bundled json must not contain secret values"
        );
        let debug = format!("{bundled:?}");
        assert!(!secret_value(&debug), "bundled debug must not leak secrets");
        let ser = serde_json::to_string(&bundled).unwrap();
        assert!(
            !secret_value(&ser),
            "bundled serialized must not contain secret values"
        );
        // Placeholder policy survives the round trip (it is data, not a secret).
        let anthropic = bundled
            .iter()
            .find(|p| p.id.as_str() == "anthropic")
            .expect("anthropic bundled");
        assert_eq!(anthropic.auth.key_prefix.as_deref(), Some("sk-ant-"));
    }

    #[test]
    fn health_bounded_timeout_and_private_policy() {
        let prov = def("test-health-bounded", "https://api.example.com");
        let good = crate::health::HealthConfig::default();
        let res = crate::health::health_probe(&prov, &good);
        assert!(res.valid);
        assert_eq!(res.status, crate::failure::HealthStatus::Healthy);
        let local = ProviderDefinition {
            protocol: Protocol::Other,
            ..def("local-bearer", "http://localhost:8080")
        };
        let deny = crate::health::HealthConfig {
            allow_private_network: false,
            ..crate::health::HealthConfig::default()
        };
        let allow = crate::health::HealthConfig {
            allow_private_network: true,
            ..crate::health::HealthConfig::default()
        };
        let r_deny = crate::health::health_probe(&local, &deny);
        assert!(
            !r_deny.valid,
            "private should be rejected: {}",
            r_deny.reason
        );
        let r_allow = crate::health::health_probe(&local, &allow);
        assert!(
            r_allow.valid,
            "private allowed should be valid: {}",
            r_allow.reason
        );
        assert!(crate::health::validate_timeout(Duration::from_millis(500)).is_err());
        assert!(crate::health::validate_timeout(Duration::from_secs(5)).is_ok());
        assert!(crate::health::validate_timeout(Duration::from_secs(31)).is_err());
    }

    #[test]
    fn health_redacts_secrets_and_classifies() {
        let prov = ProviderDefinition {
            base_url: "https://api.example.com?api_key=sk-superai-test-sentinel-12345-fake&foo=bar"
                .to_owned(),
            ..def("test-redact", "https://api.example.com")
        };
        let cfg = crate::health::HealthConfig::default();
        let res = crate::health::health_probe(&prov, &cfg);
        assert!(
            !res.base_url_redacted
                .contains("sk-superai-test-sentinel-12345-fake")
        );
        assert!(res.base_url_redacted.contains("[REDACTED]"));
        assert!(!res.reason.contains("sk-superai-test-sentinel-12345-fake"));

        let sentinel = "sk-superai-test-sentinel-12345-fake";
        let body_with_sentinel = format!("rate limit {sentinel}");
        let mock_res =
            crate::health::health_probe_with_mock(&prov, &cfg, 429, &body_with_sentinel, None);
        assert_eq!(mock_res.status, crate::failure::HealthStatus::RateLimited);
        assert!(
            !mock_res.reason.contains(sentinel),
            "mock reason leaked: {}",
            mock_res.reason
        );

        let tls =
            crate::health::health_probe_with_mock(&prov, &cfg, 200, "tls certificate error", None);
        assert_eq!(tls.status, crate::failure::HealthStatus::TlsError);
        let auth = crate::health::health_probe_with_mock(&prov, &cfg, 401, "unauthorized", None);
        assert_eq!(auth.status, crate::failure::HealthStatus::AuthError);
        let big = "x".repeat(cfg.max_bytes + 1);
        let over = crate::health::health_probe_with_mock(&prov, &cfg, 200, &big, None);
        assert_eq!(over.status, crate::failure::HealthStatus::Oversized);
    }

    #[test]
    fn health_redirect_strips_auth_cross_host() {
        let prov = def("test-redirect", "https://api.example.com");
        let cfg = crate::health::HealthConfig::default();
        let cross = crate::health::health_probe_with_mock(
            &prov,
            &cfg,
            302,
            "redirect",
            Some("https://evil.example.com/other"),
        );
        assert!(cross.stripped_auth_on_redirect);
        let same = crate::health::health_probe_with_mock(
            &prov,
            &cfg,
            302,
            "redirect",
            Some("https://api.example.com/other"),
        );
        assert!(!same.stripped_auth_on_redirect);
        assert!(crate::failure::should_strip_auth_for_redirect(
            "https://a.com/x",
            "https://b.com/y"
        ));
        assert!(!crate::failure::should_strip_auth_for_redirect(
            "https://a.com/x",
            "https://a.com/y"
        ));
    }

    #[test]
    fn api_key_placement_only_to_declared_sink_and_redacted() {
        let dir = tmp_dir("api-key-sink");
        let inst = sample_instance(&dir, "work-sink");
        // Hermetic version gate: without a pinned fake `claude`, the gate
        // probes whatever happens to be on PATH (nothing on CI).
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = write_fake_claude(&bin_dir);
        let adapter =
            crate::adapters::claude_code::ClaudeCodeAdapter::with_configured_binary(fake_claude)
                .unwrap();
        let provider = def("test-prov-key", "https://api.example.com");
        let sentinel = crate::abuse::SENTINEL;
        let key = RedactedString::new(sentinel);

        let sink = resolve_api_key_sink(&adapter).unwrap();
        assert_eq!(sink.kind, ApiKeySinkKind::ConfigField);
        assert!(
            sink.surface_id.contains("settings.json"),
            "expected settings.json sink, got {}",
            sink.surface_id
        );
        assert!(!sink.selector.is_empty());

        let preview = preview_api_key_placement(&key, &provider, &adapter, &inst).unwrap();
        let preview_json = serde_json::to_string(&preview).unwrap();
        let preview_dbg = format!("{preview:?}");
        for out in [&preview_json, &preview_dbg] {
            assert!(!out.contains(sentinel), "preview leaked sentinel: {out}");
            assert!(
                out.contains("[REDACTED]")
                    || out.contains("config_field")
                    || out.contains("settings.json"),
                "preview should contain redacted placeholder"
            );
        }
        assert_eq!(preview.redacted, "[REDACTED]");
        assert!(!preview.destination.contains(sentinel));

        let commit_preview = commit_api_key(&key, &provider, &adapter, &inst).unwrap();
        let commit_json = serde_json::to_string(&commit_preview).unwrap();
        assert!(!commit_json.contains(sentinel));
        assert!(!format!("{commit_preview:?}").contains(sentinel));

        let dest_path = inst.config_root.as_path().join(&sink.surface_id);
        assert!(
            dest_path.exists(),
            "sink file should exist at {}",
            dest_path.display()
        );
        let dest_bytes = std::fs::read(&dest_path).unwrap();
        assert!(
            String::from_utf8_lossy(&dest_bytes).contains(sentinel),
            "dest should contain sentinel (allowed sink)"
        );

        let reg_path = dir.join("registry.json");
        let mut reg = crate::registry::Registry::default();
        reg.insert(inst).unwrap();
        reg.store(&reg_path).unwrap();
        let reg_bytes = std::fs::read(&reg_path).unwrap();
        assert!(
            !String::from_utf8_lossy(&reg_bytes).contains(sentinel),
            "registry leaked sentinel"
        );
        assert!(!format!("{reg:?}").contains(sentinel));

        let backups = superai_config::backup::list_backups(&dest_path).unwrap();
        assert!(!format!("{backups:?}").contains(sentinel));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let perm = std::fs::metadata(&dest_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(perm, 0o600, "dest permissions should be 600, got {perm:o}");
        }

        assert!(!format!("{key:?}").contains(sentinel));
        assert_eq!(format!("{key}"), "[REDACTED]");

        drop(std::fs::remove_dir_all(&dir));
    }

    /// An overwritten sink keeps exactly one backup per commit; duplicates
    /// would multiply secret-bearing files on disk.
    #[test]
    fn key_commit_takes_exactly_one_backup_per_overwrite() {
        let dir = tmp_dir("api-key-one-backup");
        let inst = sample_instance(&dir, "one-backup");
        // Hermetic version gate (see the test above for the rationale).
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = write_fake_claude(&bin_dir);
        let adapter =
            crate::adapters::claude_code::ClaudeCodeAdapter::with_configured_binary(fake_claude)
                .unwrap();
        let provider = def("one-backup-prov", "https://api.example.com");

        commit_api_key(
            &RedactedString::new("first-fake-key-0123456789abcdef"),
            &provider,
            &adapter,
            &inst,
        )
        .unwrap();
        let dest = inst.config_root.as_path().join("settings.json");
        assert!(
            superai_config::backup::list_backups(&dest).is_ok_and(|backups| backups.is_empty()),
            "creating the sink takes no backup"
        );

        commit_api_key(
            &RedactedString::new("second-fake-key-0123456789abcdef"),
            &provider,
            &adapter,
            &inst,
        )
        .unwrap();
        let backups = superai_config::backup::list_backups(&dest).unwrap();
        assert_eq!(backups.len(), 1, "one backup per overwrite: {backups:?}");
        let backed_up = std::fs::read(&backups[0].backup_path).unwrap();
        assert!(
            String::from_utf8_lossy(&backed_up).contains("first-fake-key-0123456789abcdef"),
            "backup holds the prior key value"
        );

        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn api_key_never_to_registry_or_logs_via_template_validation() {
        let patch = crate::template::OwnedPatch {
            selector: "key:api_key".to_owned(),
            value: serde_json::json!(crate::abuse::SENTINEL),
        };
        let err = patch.validate().unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            !msg.contains(crate::abuse::SENTINEL),
            "template error leaked sentinel"
        );
    }

    #[test]
    fn api_key_validation_rejects_empty_and_controls() {
        let prov = def("test-key-val", "https://api.example.com");
        assert!(validate_api_key_value(&prov, "").is_err());
        assert!(validate_api_key_value(&prov, "   ").is_err());
        assert!(validate_api_key_value(&prov, "valid-key-123").is_ok());
        assert!(validate_api_key_value(&prov, "key\nwith\nnewline").is_err());
    }

    #[test]
    fn health_probe_redacted_url_preserves_non_secret() {
        let url = "https://api.example.com/v1/models?api_key=sk-superai-test-sentinel-12345-fake&model=foo";
        let redacted = crate::health::redact_url(url);
        assert!(!redacted.contains("sk-superai-test-sentinel-12345-fake"));
        assert!(redacted.contains("[REDACTED]"));
        assert!(redacted.contains("model=foo"));
        let headers = {
            let mut m = BTreeMap::new();
            m.insert(
                "Authorization".to_owned(),
                "Bearer sk-superai-test-sentinel-12345-fake".to_owned(),
            );
            m.insert("Content-Type".to_owned(), "application/json".to_owned());
            m
        };
        let redacted_h = crate::health::redact_headers(&headers);
        assert_eq!(
            redacted_h.get("Authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            redacted_h.get("Content-Type").map(String::as_str),
            Some("application/json")
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "health polish covers data-driven, bounded, redacted, classify, redirect in one test"
    )]
    fn health_polish_covers_data_driven_bounded_redacted_classified_and_redirect_stripping() {
        let dir = tmp_dir("health-polish");
        let json = single_provider_json("synthetic-health-polish", "https://api.example.com");
        let path = dir.join("synthetic-health-polish.json");
        std::fs::write(&path, &json).unwrap();
        let loaded = load_provider_defs(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        let prov = &loaded[0];
        assert_eq!(prov.id.as_str(), "synthetic-health-polish");

        assert!(
            crate::health::HealthConfig::new(
                crate::health::HealthProbeKind::HttpStatus,
                Duration::from_secs(5),
                1024,
                false
            )
            .is_ok()
        );
        assert!(
            crate::health::HealthConfig::new(
                crate::health::HealthProbeKind::HttpStatus,
                Duration::from_millis(500),
                1024,
                false
            )
            .is_err()
        );
        assert!(
            crate::health::HealthConfig::new(
                crate::health::HealthProbeKind::HttpStatus,
                Duration::from_secs(31),
                1024,
                false
            )
            .is_err()
        );
        let cfg = crate::health::HealthConfig::default();
        let res = crate::health::health_probe(prov, &cfg);
        assert!(
            res.valid,
            "synthetic provider should be valid: {}",
            res.reason
        );
        assert_eq!(res.timeout_ms, 5000);

        let secret_url =
            "https://api.example.com?api_key=sk-superai-test-sentinel-12345-fake&model=foo";
        let secret_prov = ProviderDefinition {
            base_url: secret_url.to_owned(),
            ..def("synthetic-redacted", "https://api.example.com")
        };
        let redacted_res = crate::health::health_probe(&secret_prov, &cfg);
        assert!(
            !redacted_res
                .base_url_redacted
                .contains("sk-superai-test-sentinel-12345-fake")
        );
        assert!(redacted_res.base_url_redacted.contains("[REDACTED]"));
        assert!(redacted_res.base_url_redacted.contains("model=foo"));

        let ok = crate::health::health_probe_with_mock(prov, &cfg, 200, "all good", None);
        assert_eq!(ok.status, crate::failure::HealthStatus::Healthy);
        assert!(ok.valid);
        let rate =
            crate::health::health_probe_with_mock(prov, &cfg, 429, "rate limit exceeded", None);
        assert_eq!(rate.status, crate::failure::HealthStatus::RateLimited);
        assert!(!rate.valid);
        let auth = crate::health::health_probe_with_mock(prov, &cfg, 401, "unauthorized", None);
        assert_eq!(auth.status, crate::failure::HealthStatus::AuthError);
        assert!(!auth.valid);
        let tls = crate::health::health_probe_with_mock(
            prov,
            &cfg,
            200,
            "tls certificate verify failed",
            None,
        );
        assert_eq!(tls.status, crate::failure::HealthStatus::TlsError);
        assert!(!tls.valid);

        let cross = crate::health::health_probe_with_mock(
            prov,
            &cfg,
            302,
            "redirect",
            Some("https://evil.example.com/other"),
        );
        assert!(cross.stripped_auth_on_redirect);
        let same = crate::health::health_probe_with_mock(
            prov,
            &cfg,
            302,
            "redirect",
            Some("https://api.example.com/other"),
        );
        assert!(!same.stripped_auth_on_redirect);
        assert!(crate::failure::should_strip_auth_for_redirect(
            "https://a.example.com/x",
            "https://b.example.com/y"
        ));
        assert!(!crate::failure::should_strip_auth_for_redirect(
            "https://a.example.com/x",
            "https://a.example.com/y"
        ));

        let sentinel = crate::abuse::SENTINEL;
        let body_with_sentinel = format!("rate limit {sentinel}");
        let leaked =
            crate::health::health_probe_with_mock(prov, &cfg, 429, &body_with_sentinel, None);
        assert!(!leaked.reason.contains(sentinel));

        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn schema_version_mismatch_rejected() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("schema-mismatch").unwrap(),
            "https://api.example.com",
        );
        def.schema_version = 2;
        let err = def.validate().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("schema_version"), "got: {msg}");
    }

    #[test]
    fn endpoint_variants_validate_and_fall_back() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("endpoint-prov").unwrap(),
            "https://api.example.com/v1",
        );
        def.endpoints = vec![EndpointVariant {
            name: "eu".to_owned(),
            base_url: "https://eu.api.example.com/v1".to_owned(),
            protocols: vec![Protocol::OpenAiChat],
        }];
        def.validate().unwrap();
        assert_eq!(
            def.endpoint_for(Some("EU")),
            "https://eu.api.example.com/v1"
        );
        assert_eq!(
            def.endpoint_for(Some("missing")),
            "https://api.example.com/v1"
        );
        assert_eq!(def.endpoint_for(None), "https://api.example.com/v1");
        assert_eq!(
            def.endpoint_for_protocol(Protocol::OpenAiChat),
            Some("https://eu.api.example.com/v1")
        );
        assert_eq!(def.endpoint_for_protocol(Protocol::Anthropic), None);
        def.protocol = Protocol::Anthropic;
        assert_eq!(
            def.endpoint_for_protocol(Protocol::Anthropic),
            Some("https://api.example.com/v1")
        );

        def.endpoints.push(EndpointVariant {
            name: "EU".to_owned(),
            base_url: "https://eu2.api.example.com".to_owned(),
            protocols: vec![],
        });
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("duplicate endpoint")
        );

        def.endpoints = vec![EndpointVariant {
            name: "same".to_owned(),
            base_url: "https://api.example.com/v1/".to_owned(),
            protocols: vec![],
        }];
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("duplicate normalized")
        );

        def.endpoints = vec![EndpointVariant {
            name: "bad".to_owned(),
            base_url: "ftp://nope".to_owned(),
            protocols: vec![],
        }];
        assert!(def.validate().is_err());
    }

    /// A gateway serves two protocols from one base: the URL may repeat under
    /// another protocol, and never under one already served there.
    #[test]
    fn one_url_serves_each_protocol_once() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("gateway").unwrap(),
            "http://127.0.0.1:3456/providers/x/v1",
        );
        let at_base = |name: &str, protocols: Vec<Protocol>| EndpointVariant {
            name: name.to_owned(),
            base_url: "http://127.0.0.1:3456/providers/x/v1/".to_owned(),
            protocols,
        };
        def.endpoints = vec![
            at_base("responses", vec![Protocol::OpenAiResponses]),
            at_base("gemini", vec![Protocol::Gemini]),
        ];
        def.validate().unwrap();
        assert_eq!(
            def.endpoint_for_protocol(Protocol::OpenAiChat),
            Some("http://127.0.0.1:3456/providers/x/v1")
        );
        assert_eq!(
            def.endpoint_for_protocol(Protocol::OpenAiResponses),
            Some("http://127.0.0.1:3456/providers/x/v1/")
        );

        // The primary protocol is on the base URL already, bare or spelled out.
        for repeat in [vec![], vec![Protocol::OpenAiChat]] {
            def.endpoints.push(at_base("again", repeat));
            let err = def.validate().unwrap_err().to_string();
            assert!(
                err.contains("duplicate normalized endpoint for variant `again`"),
                "{err}"
            );
            def.endpoints.pop();
        }
        // A second variant under a protocol another one took there clashes too.
        def.endpoints
            .push(at_base("responses-too", vec![Protocol::OpenAiResponses]));
        assert!(def.validate().is_err());
    }

    #[test]
    fn header_and_param_validation() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("headers-prov").unwrap(),
            "https://api.example.com",
        );
        def.required_headers
            .insert("x-version".to_owned(), "1".to_owned());
        def.optional_headers
            .insert("X-Version".to_owned(), "2".to_owned());
        let err = def.validate().unwrap_err().to_string();
        assert!(err.contains("both required and optional"), "got: {err}");

        def.optional_headers.clear();
        def.optional_headers
            .insert("bad name".to_owned(), "v".to_owned());
        assert!(def.validate().is_err());

        def.optional_headers.clear();
        def.request_params
            .insert("api_key".to_owned(), Value::String("x".to_owned()));
        let err = def.validate().unwrap_err().to_string();
        assert!(err.contains("secret-shaped"), "got: {err}");

        def.request_params.clear();
        def.request_params
            .insert("max_tokens".to_owned(), Value::from(1024u32));
        def.validate().unwrap();
    }

    /// A static header reaches a harness config as a literal, so each of
    /// these is refused on both header maps without repeating the value.
    #[test]
    fn static_headers_are_literals_that_carry_no_credential() {
        const VALUE: &str = "sentinel-9f3a";
        let refusal = |field: &str, name: &str, value: &str| {
            let mut def = def("static-prov", "https://api.example.com");
            let headers = if field == "required_headers" {
                &mut def.required_headers
            } else {
                &mut def.optional_headers
            };
            headers.insert(name.to_owned(), value.to_owned());
            let err = def.validate().unwrap_err();
            let shown = format!("{err} {err:?}");
            assert!(
                matches!(err, CoreError::Validation { field: at, .. } if at == field),
                "{name:?}: {shown}"
            );
            assert!(
                shown.contains("static-prov") && shown.contains(field),
                "{name:?}: {shown}"
            );
            assert!(
                !shown.contains(value),
                "refusal of {name:?} leaked the value {value:?}: {shown}"
            );
            shown
        };
        // A credential-bearing name is refused without repeating the name.
        for name in [
            "Authorization",
            "X-Api-Key",
            "api_key",
            "x-auth",
            "Ocp-Apim-Subscription-Key",
            "Set-Cookie",
            "X-Password",
            "X-Passwd",
            "X-Credential",
            "sk-secretname-abcdefghijklmnopqrst",
        ] {
            for field in ["required_headers", "optional_headers"] {
                let shown = refusal(field, name, VALUE);
                assert!(!shown.contains(name), "{shown}");
            }
        }
        // A header line typed where the name goes, malformed or not, is
        // refused the same way.
        for name in [
            "Authorization: Bearer sk-live-abcdefghijklmnopqrst",
            "X-Api-Key\tsk-live-abcdefghijklmnopqrst",
        ] {
            for field in ["required_headers", "optional_headers"] {
                let shown = refusal(field, name, VALUE);
                assert!(
                    !shown.contains(name)
                        && !shown.contains("Bearer")
                        && !shown.contains("sk-live-"),
                    "{shown}"
                );
            }
        }
        // Neither is a header that is not shaped like one, whatever it holds.
        for (name, value) in [
            ("malformed name-7c1d", VALUE),
            ("malformed\tname-7c1d", VALUE),
            ("", VALUE),
            ("X-Title", "malformed\u{1f}value-7c1d"),
        ] {
            for field in ["required_headers", "optional_headers"] {
                let shown = refusal(field, name, value);
                assert!(!shown.contains("7c1d"), "{shown}");
            }
        }
        for (name, value) in [
            ("X-Title", "sk-abcdefghijklmnopqrstuvwx"),
            ("X-Title", "Bearer abc"),
            ("X-Title", "token=abc"),
            ("X-Title", "password=hunter2"),
            ("X-Title", "${ENV:SITE_TOKEN}"),
            ("X-Title", "${ENV:SITE_ID}"),
            ("X.Title", VALUE),
        ] {
            for field in ["required_headers", "optional_headers"] {
                refusal(field, name, value);
            }
        }

        // The static headers the Codex docs show are literals and load.
        let mut def = def("static-prov", "https://api.example.com");
        def.required_headers.insert(
            "HTTP-Referer".to_owned(),
            "https://yourapp.example".to_owned(),
        );
        def.optional_headers
            .insert("X-Title".to_owned(), "Codex".to_owned());
        def.validate().unwrap();

        // A probe header is a template and may name the credential header.
        let mut probed = bundled_providers()
            .unwrap()
            .iter()
            .find(|p| p.id.as_str() == "anthropic")
            .cloned()
            .expect("anthropic is bundled");
        probed.health_probes[0]
            .headers
            .insert("Authorization".to_owned(), "${AUTH}".to_owned());
        probed.validate().unwrap();
    }

    #[test]
    fn auth_inputs_validation_and_prefix_policy() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("auth-prov").unwrap(),
            "https://api.example.com",
        );
        def.auth.env_var_names = vec!["9BAD".to_owned()];
        assert!(def.validate().unwrap_err().to_string().contains("env var"));

        def.auth.env_var_names = vec!["GOOD_NAME_1".to_owned()];
        def.auth.key_prefix = Some("pk-".to_owned());
        def.validate().unwrap();
        assert!(validate_api_key_value(&def, "sk-wrongprefix").is_err());
        let err = validate_api_key_value(&def, "sk-wrongprefix-long-value").unwrap_err();
        let msg = format!("{err} {err:?}");
        assert!(!msg.contains("sk-wrongprefix"), "error leaked key: {msg}");
        assert!(validate_api_key_value(&def, "pk-correct").is_ok());
        def.auth.key_prefix = None;
        assert!(validate_api_key_value(&def, "anything-goes").is_ok());
    }

    #[test]
    fn probe_definitions_validate() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("probe-prov").unwrap(),
            "https://api.example.com",
        );
        def.auth_style = AuthStyle::Bearer;
        def.health_probes = vec![ProbeDefinition {
            id: "models".to_owned(),
            kind: crate::health::HealthProbeKind::ModelList,
            path_suffix: "/v1/models".to_owned(),
            method: Some("GET".to_owned()),
            headers: BTreeMap::new(),
            body_template: None,
            uses_auth: true,
            timeout_ms: Some(5000),
            max_response_bytes: Some(2048),
            accepted_status: vec![200],
            body_contains: Some("data".to_owned()),
            allow_private_network: false,
            rate_cost_warning: Some("counted against limits".to_owned()),
        }];
        def.validate().unwrap();

        def.health_probes.push(def.health_probes[0].clone());
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("duplicate probe")
        );
        def.health_probes.pop();

        def.health_probes[0].method = Some("DELETE".to_owned());
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("GET/HEAD/POST")
        );
        def.health_probes[0].method = None;

        def.health_probes[0].path_suffix = "v1/models".to_owned();
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("path_suffix")
        );
        def.health_probes[0].path_suffix = "/v1/models?x=1".to_owned();
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("path_suffix")
        );
        def.health_probes[0].path_suffix = "/v1/models".to_owned();

        def.health_probes[0].timeout_ms = Some(500);
        assert!(def.validate().unwrap_err().to_string().contains("timeout"));
        def.health_probes[0].timeout_ms = Some(30_001);
        assert!(def.validate().unwrap_err().to_string().contains("timeout"));
        def.health_probes[0].timeout_ms = Some(5000);

        def.health_probes[0].accepted_status = vec![];
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("accepted_status")
        );
        def.health_probes[0].accepted_status = vec![200, 777];
        assert!(def.validate().is_err());
        def.health_probes[0].accepted_status = vec![200];

        def.auth_style = AuthStyle::None;
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("references auth")
        );
    }

    #[test]
    fn model_limits_and_modalities_validate() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("limits-prov").unwrap(),
            "https://api.example.com",
        );
        def.model_list = vec![ModelInfo {
            id: "m".to_owned(),
            display_name: None,
            status: ModelStatus::Active,
            alias: None,
            health_eligible: true,
            limits: ModelLimits {
                context_tokens: Some(1000),
                input_tokens: Some(600),
                output_tokens: Some(600),
            },
            input_modalities: vec![],
            output_modalities: vec![],
            supports_tools: false,
            supports_reasoning: false,
        }];
        let err = def.validate().unwrap_err().to_string();
        assert!(err.contains("input+output"), "got: {err}");

        def.model_list[0].limits.output_tokens = Some(400);
        def.model_list[0].limits.context_tokens = Some(0);
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("must be positive")
        );

        def.model_list[0].limits.context_tokens = Some(1000);
        def.model_list[0].supports_tools = true;
        def.model_list[0].input_modalities = vec![Modality::Image];
        let err = def.validate().unwrap_err().to_string();
        assert!(err.contains("no text input modality"), "got: {err}");

        def.model_list[0].input_modalities = vec![Modality::Text, Modality::Image];
        def.validate().unwrap();
    }

    #[test]
    fn pdf_modality_round_trips() {
        assert_eq!(Modality::Pdf.to_string(), "pdf");
        assert_eq!(serde_json::to_string(&Modality::Pdf).unwrap(), "\"pdf\"");
        let decoded: Modality = serde_json::from_str("\"pdf\"").unwrap();
        assert_eq!(decoded, Modality::Pdf);
        let info: ModelInfo =
            serde_json::from_str("{\"id\": \"m\", \"input_modalities\": [\"text\", \"pdf\"]}")
                .unwrap();
        assert_eq!(info.input_modalities, vec![Modality::Text, Modality::Pdf]);
    }

    #[test]
    fn default_model_must_be_active_for_active_provider() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("default-status").unwrap(),
            "https://api.example.com",
        );
        def.model_list = vec![ModelInfo {
            id: "preview-m".to_owned(),
            display_name: None,
            status: ModelStatus::Preview,
            alias: None,
            health_eligible: false,
            limits: ModelLimits::default(),
            input_modalities: vec![],
            output_modalities: vec![],
            supports_tools: false,
            supports_reasoning: false,
        }];
        def.defaults.default_model = Some("preview-m".to_owned());
        for status in [ModelStatus::Preview, ModelStatus::Deprecated] {
            def.model_list[0].status = status;
            let err = def.validate().unwrap_err().to_string();
            assert!(err.contains("but provider is not legacy"), "got: {err}");
        }
        // A legacy (deprecated) provider may keep a legacy default.
        def.status = ProviderStatus::Deprecated;
        def.model_list[0].status = ModelStatus::Deprecated;
        def.validate().unwrap();
    }

    /// A definition with the caller's `defaults` over a catalog of an active
    /// model, an alias `small`, and retired, deprecated and preview models.
    fn definition_with_defaults(defaults: &str) -> ProviderDefinition {
        let json = format!(
            r#"{{
  "id": "role-prov",
  "base_url": "https://roles.example.com",
  "model_list": [
    {{"id": "big", "status": "active"}},
    {{"id": "light", "status": "active", "alias": "small"}},
    {{"id": "old", "status": "retired"}},
    {{"id": "gone", "status": "deprecated"}},
    {{"id": "soon", "status": "preview"}}
  ],
  "defaults": {defaults}
}}"#
        );
        serde_json::from_str(&json).unwrap()
    }

    /// A role's model is held to the rule for `default_model`, both when
    /// the definition is validated and when a file carrying the role is loaded.
    #[test]
    fn a_role_naming_a_model_the_default_may_not_name_is_refused() {
        for (model, refusal) in [
            ("not-there", "`not-there` not found in model_list"),
            (
                "old",
                "`old` is retired but provider is not legacy (deprecated/retired)",
            ),
            (
                "gone",
                "`gone` is deprecated but provider is not legacy (deprecated/retired)",
            ),
            (
                "soon",
                "`soon` is preview but provider is not legacy (deprecated/retired)",
            ),
            ("   ", "must not be empty"),
        ] {
            let roles = format!(r#"{{"model_roles": [{{"role": "haiku", "model": "{model}"}}]}}"#);
            let err = definition_with_defaults(&roles).validate().unwrap_err();
            match err {
                CoreError::Validation { field, reason } => {
                    assert_eq!(field, "defaults.model_roles");
                    assert!(
                        reason.contains("role `haiku`") && reason.contains(refusal),
                        "got: {reason}"
                    );
                }
                other => panic!("expected a Validation error for `{model}`, got {other:?}"),
            }

            let defaults = format!(r#"{{"default_model": "{model}"}}"#);
            let err = definition_with_defaults(&defaults).validate().unwrap_err();
            match err {
                CoreError::Validation { field, reason } => {
                    assert_eq!(field, "defaults.default_model");
                    assert!(reason.contains(refusal), "got: {reason}");
                }
                other => panic!("expected a Validation error for `{model}`, got {other:?}"),
            }
        }

        let dir = tmp_dir("role-outside-list");
        let path = dir.join("bad.json");
        let outside = definition_with_defaults(
            r#"{"model_roles": [{"role": "haiku", "model": "not-there"}]}"#,
        );
        std::fs::write(&path, serde_json::to_string(&outside).unwrap()).unwrap();
        let err = load_provider_defs(&path).unwrap_err().to_string();
        assert!(
            err.contains("`not-there` not found in model_list"),
            "got: {err}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn a_role_takes_an_alias_or_a_legacy_model_and_need_not_suit_every_harness() {
        let roles = r#"{"model_roles": [
            {"role": "haiku", "model": "small"},
            {"role": "reviewer", "model": "big"}
        ]}"#;
        definition_with_defaults(roles).validate().unwrap();

        let mut legacy =
            definition_with_defaults(r#"{"model_roles": [{"role": "opus", "model": "old"}]}"#);
        assert!(legacy.validate().is_err());
        legacy.status = ProviderStatus::Deprecated;
        legacy.validate().unwrap();
    }

    #[test]
    fn a_role_is_named_once_and_not_blank() {
        let twice = r#"{"model_roles": [
            {"role": "haiku", "model": "big"},
            {"role": "Haiku", "model": "light"}
        ]}"#;
        let err = definition_with_defaults(twice)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("duplicate model role `Haiku`"), "got: {err}");

        let blank = r#"{"model_roles": [{"role": " ", "model": "big"}]}"#;
        let err = definition_with_defaults(blank)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("model role must not be empty"), "got: {err}");
    }

    /// A role the render could never match to a harness's declaration is
    /// refused at validation, not left for the render to skip.
    #[test]
    fn a_role_with_a_control_character_or_surrounding_whitespace_is_refused() {
        for (role, refusal) in [
            ("haiku\\n", "contains control characters"),
            ("h\\taiku", "contains control characters"),
            (" haiku", "has surrounding whitespace"),
            ("haiku ", "has surrounding whitespace"),
        ] {
            let roles = format!(r#"{{"model_roles": [{{"role": "{role}", "model": "big"}}]}}"#);
            match definition_with_defaults(&roles).validate().unwrap_err() {
                CoreError::Validation { field, reason } => {
                    assert_eq!(field, "defaults.model_roles");
                    assert!(reason.contains(refusal), "got: {reason}");
                }
                other => panic!("expected a Validation error for `{role}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn model_roles_round_trip_and_a_definition_without_them_still_loads() {
        let with_roles = r#"{
  "id": "roles-rt",
  "base_url": "https://roles-rt.example.com",
  "model_list": [{"id": "big", "status": "active"}, {"id": "light", "status": "active"}],
  "defaults": {
    "default_model": "big",
    "model_roles": [{"role": "opus", "model": "big"}, {"role": "haiku", "model": "light"}]
  }
}"#;
        let def: ProviderDefinition = serde_json::from_str(with_roles).unwrap();
        let json = serde_json::to_string(&def).unwrap();
        let back: ProviderDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, def);
        let yaml = yaml_serde::to_string(&def).unwrap();
        let from_yaml: ProviderDefinition = yaml_serde::from_str(&yaml).unwrap();
        assert_eq!(from_yaml.defaults, def.defaults);

        let dir = tmp_dir("roles-load");
        std::fs::write(dir.join("roles.json"), with_roles).unwrap();
        std::fs::write(
            dir.join("plain.json"),
            single_provider_json("plain-prov", "https://plain.example.com"),
        )
        .unwrap();
        let loaded = load_provider_defs(&dir).unwrap();
        let from_file = loaded
            .iter()
            .find(|p| p.id.as_str() == "roles-rt")
            .expect("the definition with roles loads");
        assert_eq!(from_file.defaults, def.defaults);
        let plain = loaded
            .iter()
            .find(|p| p.id.as_str() == "plain-prov")
            .expect("the definition without roles loads");
        assert!(plain.defaults.model_roles.is_empty());
        let text = serde_json::to_string(plain).unwrap();
        assert!(
            !text.contains("model_roles"),
            "an unset list adds no key: {text}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn verified_at_format_enforced() {
        let mut def = ProviderDefinition::new(
            ProviderId::new("verified-prov").unwrap(),
            "https://api.example.com",
        );
        def.verified_at = Some("2026/08/31".to_owned());
        assert!(
            def.validate()
                .unwrap_err()
                .to_string()
                .contains("YYYY-MM-DD")
        );
        def.verified_at = Some("2026-08-31".to_owned());
        def.validate().unwrap();
    }

    #[test]
    fn local_gateway_requires_plain_http_loopback_and_forbids_private_probe_flag() {
        let mut gw = ProviderDefinition::new(
            ProviderId::new("local-gw").unwrap(),
            "http://127.0.0.1:3456/providers/alpha/v1",
        );
        gw.local_gateway = true;
        gw.endpoints.push(EndpointVariant {
            name: "anthropic".to_owned(),
            base_url: "http://127.0.0.1:3456/providers/alpha".to_owned(),
            protocols: vec![Protocol::Anthropic],
        });
        gw.health_probes.push(ProbeDefinition {
            id: "models".to_owned(),
            kind: crate::health::HealthProbeKind::ModelList,
            path_suffix: "/models".to_owned(),
            method: Some("GET".to_owned()),
            headers: BTreeMap::new(),
            body_template: None,
            uses_auth: false,
            timeout_ms: None,
            max_response_bytes: None,
            accepted_status: vec![200],
            body_contains: Some("data".to_owned()),
            allow_private_network: false,
            rate_cost_warning: None,
        });
        gw.validate().unwrap();

        let serialized = serde_json::to_string(&gw).unwrap();
        assert!(
            serialized.contains("\"local_gateway\":true"),
            "{serialized}"
        );
        let round_trip: ProviderDefinition = serde_json::from_str(&serialized).unwrap();
        assert!(round_trip.local_gateway);

        let remote = ProviderDefinition::new(
            ProviderId::new("remote-prov").unwrap(),
            "https://api.example.com",
        );
        assert!(
            !serde_json::to_string(&remote)
                .unwrap()
                .contains("local_gateway")
        );

        for bad_base in [
            "https://127.0.0.1:3456/v1",
            "http://127.0.0.2:3456/v1",
            "http://10.0.0.1:3456/v1",
            "http://169.254.169.254/latest",
            "http://localhost:3456/v1",
            "https://api.example.com/v1",
        ] {
            let mut bad = gw.clone();
            bad.base_url = bad_base.to_owned();
            let err = bad.validate().unwrap_err().to_string();
            assert!(err.contains("local_gateway"), "{bad_base}: {err}");
        }

        let mut bad_variant = gw.clone();
        bad_variant.endpoints[0].base_url = "http://10.0.0.2:3456/providers/alpha".to_owned();
        let err = bad_variant.validate().unwrap_err().to_string();
        assert!(err.contains("local_gateway"), "{err}");

        let mut bad_probe = gw;
        bad_probe.health_probes[0].allow_private_network = true;
        let err = bad_probe.validate().unwrap_err().to_string();
        assert!(err.contains("allow_private_network"), "{err}");
    }

    #[test]
    fn bundled_providers_carry_complete_operational_data() {
        let bundled = load_bundled_providers().unwrap();
        for p in &bundled {
            assert_eq!(p.schema_version, PROVIDER_SCHEMA_VERSION);
            assert!(
                p.verified_at.is_some(),
                "provider {} must record a verification date",
                p.id
            );
            assert!(
                !p.auth.env_var_names.is_empty(),
                "provider {} must declare auth env var names",
                p.id
            );
        }
        let glm = bundled
            .iter()
            .find(|p| p.id.as_str() == "glm")
            .expect("glm bundled");
        assert!(
            glm.endpoint_for_protocol(Protocol::Anthropic).is_some(),
            "glm must expose an anthropic-compatible endpoint variant"
        );
        assert!(
            !glm.health_probes.is_empty(),
            "glm must carry at least one probe definition"
        );
        let anthropic = bundled
            .iter()
            .find(|p| p.id.as_str() == "anthropic")
            .expect("anthropic bundled");
        let sonnet = anthropic
            .model_list
            .iter()
            .find(|m| m.id == "claude-sonnet-4-20250514")
            .expect("sonnet 4 in catalog");
        assert!(sonnet.limits.context_tokens.is_some_and(|v| v > 0));
        assert!(sonnet.supports_tools);
        assert!(sonnet.input_modalities.contains(&Modality::Image));
        assert!(!anthropic.capabilities.is_empty());
    }
    #[test]
    fn write_config_field_splits_typed_dotted_selector_after_prefix() {
        let dir = tmp_dir("typed-selector");
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = write_fake_claude(&bin_dir);
        let adapter =
            crate::adapters::claude_code::ClaudeCodeAdapter::with_configured_binary(fake_claude)
                .unwrap();
        let dest = dir.join("settings.json");
        write_config_field(
            &dest,
            "key:providers.glm.apiKey",
            "sk-typed-0123456789abcdef",
            &adapter,
        )
        .unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&dest).unwrap()).unwrap();
        assert_eq!(
            value["providers"]["glm"]["apiKey"].as_str(),
            Some("sk-typed-0123456789abcdef"),
            "got: {value}"
        );
        assert!(
            value.get("key:providers").is_none(),
            "raw prefix must not become an object: {value}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn api_key_writes_land_0600_atomically_and_surface_boundary_warnings() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tmp_dir("api-key-fd-mode-and-warnings");
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = write_fake_claude(&bin_dir);
        let adapter =
            crate::adapters::claude_code::ClaudeCodeAdapter::with_configured_binary(fake_claude)
                .unwrap();

        // Pre-existing 0o644 JSON sink with identical content still tightens to 0o600
        // via staged fd rename without post-rename chmod.
        let json_dest = dir.join("settings.json");
        let initial =
            serde_json::json!({"providers": {"glm": {"apiKey": "sk-same-0123456789abcdef"}}});
        std::fs::write(&json_dest, serde_json::to_vec_pretty(&initial).unwrap()).unwrap();
        std::fs::set_permissions(&json_dest, std::fs::Permissions::from_mode(0o644)).unwrap();

        let json_warnings = write_config_field(
            &json_dest,
            "key:providers.glm.apiKey",
            "sk-same-0123456789abcdef",
            &adapter,
        )
        .unwrap();
        assert!(json_warnings.is_empty(), "{json_warnings:?}");
        let json_mode = std::fs::metadata(&json_dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(json_mode, 0o600, "json sink must land at 0o600");

        // Pre-existing 0o644 hard-linked .env lands at 0o600 AND surfaces its boundary warning.
        let env_dest = dir.join(".env");
        let env_link = dir.join(".env.hardlink");
        std::fs::write(&env_dest, "OTHER=1\n").unwrap();
        std::fs::set_permissions(&env_dest, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::hard_link(&env_dest, &env_link).unwrap();

        let env_warnings =
            write_env_file(&env_dest, "OPENAI_API_KEY", "sk-env-0123456789abcdef").unwrap();
        let env_mode = std::fs::metadata(&env_dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(env_mode, 0o600, "env sink must land at 0o600");
        assert!(
            env_warnings.iter().any(|w| w.contains("hard link")),
            "write_env_file must forward boundary warnings: {env_warnings:?}"
        );
        assert!(
            !env_warnings
                .iter()
                .any(|w| w.contains("sk-env-0123456789abcdef")),
            "warnings must never leak the key: {env_warnings:?}"
        );

        drop(std::fs::remove_dir_all(&dir));
    }
}
