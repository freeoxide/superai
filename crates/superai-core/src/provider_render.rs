//! Provider → harness rendering, effective-provider inspection, and the
//! provider lifecycle (PRV-03/05/08): config writes only, auth as names.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Serialize;
use serde_json::Value;

use superai_config::ConfigError;
use superai_config::backup::BackupEntry;
use superai_config::document::{
    DocumentKind as EngineKind, DuplicateHandling, EditOperation, Operation as EngineOperation,
    RedactionPolicy, Selector,
};
use superai_config::transaction::{FileAction, Transaction};

use crate::adapter::{Adapter, ConfigSurface, DocumentKind, ProviderShape};
use crate::error::{CoreError, Result};
use crate::ids::ProviderId;
use crate::instance::Instance;
use crate::provider::{ApiKeySink, ApiKeySinkKind, Modality, Protocol, ProviderDefinition};
use crate::provider_writes::{ProviderWrite, ProviderWriteBackup, WrittenFile};
use crate::template::Template;

/// A successful render: typed engine operations against one surface, plus
/// the auth reference the harness expects (name only, never a secret).
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRender {
    /// Surface the operations target (e.g. `settings.json`, `config.toml`).
    pub surface_id: String,
    /// Document kind of that surface.
    pub kind: DocumentKind,
    /// Typed document-engine operations; each carries the surface's owned
    /// keys so the executor rejects anything outside adapter ownership.
    pub operations: Vec<EngineOperation>,
    /// Where the harness reads the key (resolved sink), when it renders one.
    pub auth_sink: Option<ApiKeySink>,
    /// Environment variable name the harness reads for auth (reference).
    pub auth_env_var: Option<String>,
    /// Non-blocking notes surfaced to the caller.
    pub warnings: Vec<String>,
    /// Whole files beside the surface that belong to the same change.
    /// Callers applying `operations` by hand do not write these; the
    /// commit path does, in the same transaction as the surface.
    pub extra_files: Vec<RenderedExtraFile>,
}

/// A whole file written beside a surface in the same change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedExtraFile {
    /// Path relative to the instance root (slash separated).
    pub relative_path: String,
    /// File bytes.
    pub content: Vec<u8>,
    /// Document kind of the file.
    pub kind: DocumentKind,
}

/// Why a harness refuses a provider: it cannot express the provider, or its
/// declared support permits no write (typed, no mutation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenderUnsupported {
    /// Harness identifier.
    pub harness: String,
    /// Protocol of the provider the harness refused.
    pub protocol: Protocol,
    /// Why the harness refuses it.
    pub reason: String,
}

/// Result of [`render_provider_into_adapter`].
#[derive(Debug, Clone, PartialEq)]
pub enum RenderOutcome {
    /// The harness can express the provider; apply `operations`.
    Supported(ProviderRender),
    /// The harness refuses the provider; nothing is mutated.
    Unsupported(RenderUnsupported),
}

/// The rendering strategy a surface takes: what its owned selectors
/// express, plus the provider shape its adapter declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderStrategy {
    /// `env.*` keys in a JSON/JSONC settings object (claude-code).
    EnvKeys,
    /// A `model_providers` TOML table + `model_provider`/`model` (codex-cli).
    ModelProvidersTable,
    /// A `providers` table + `default_model` (kimi).
    ProvidersTable,
    /// `provider` + `options` + `models` keys (zcode).
    ProviderOptions,
    /// A declared `provider.<id>` map of `npm`/`name`/`options` entries
    /// ([`ProviderShape::OpenCodeProviderMap`]).
    ProviderMap,
    /// A `language_models.openai_compatible.<id>` object of `api_url` and
    /// `available_models`, plus `agent.default_model` ([`ProviderShape::ZedOpenAiCompatible`]).
    ZedOpenAiCompatible,
    /// The flat `apiProvider`, `openAiBaseUrl` and `openAiModelId` keys of
    /// Cline's `providers.json` ([`ProviderShape::ClineOpenAiCompatible`]).
    ClineOpenAiCompatible,
}

fn writable_surface_kinds(kind: DocumentKind) -> bool {
    matches!(
        kind,
        DocumentKind::Json | DocumentKind::Jsonc | DocumentKind::Toml | DocumentKind::Yaml
    )
}

fn is_writable(surface: &ConfigSurface) -> bool {
    writable_surface_kinds(surface.kind)
        && !matches!(
            surface.ownership,
            crate::adapter::SurfaceOwnership::ExternalSecretStore
                | crate::adapter::SurfaceOwnership::HarnessManaged
        )
}

/// The Cline surface that carries the provider, under the `settings/` of the
/// data directory the wrapper's `CLINE_DATA_DIR` names; `global-settings.json`
/// owns the same selectors and is not one.
const CLINE_PROVIDERS: &str = "settings/providers.json";

/// What `apiProvider` holds for the one Cline provider superai renders.
const CLINE_OPENAI_COMPATIBLE: &str = "openai-compatible";

/// Pick the rendering strategy for a surface: a declared shape decides the
/// table it names, else the owned selectors; a `provider` map needs its shape.
fn strategy_for(surface: &ConfigSurface, shape: Option<ProviderShape>) -> Option<RenderStrategy> {
    if !is_writable(surface) || surface.owned_selectors.is_empty() {
        return None;
    }
    let owned = |needle: &str| {
        surface
            .owned_selectors
            .iter()
            .any(|s| s.eq_ignore_ascii_case(needle))
    };
    let contains = |needle: &str| {
        surface
            .owned_selectors
            .iter()
            .any(|s| s.to_ascii_lowercase().contains(needle))
    };
    let codex = shape == Some(ProviderShape::CodexModelProviders);
    if (codex && owned("model_providers")) || (!codex && contains("model_providers")) {
        return Some(RenderStrategy::ModelProvidersTable);
    }
    if shape == Some(ProviderShape::ZedOpenAiCompatible) && owned("language_models") {
        return Some(RenderStrategy::ZedOpenAiCompatible);
    }
    if shape == Some(ProviderShape::ClineOpenAiCompatible)
        && surface.id == CLINE_PROVIDERS
        && owned("apiProvider")
        && owned("openAiBaseUrl")
        && owned("openAiModelId")
    {
        return Some(RenderStrategy::ClineOpenAiCompatible);
    }
    if owned("providers") {
        return Some(RenderStrategy::ProvidersTable);
    }
    if owned("options") && owned("models") && owned("provider") {
        return Some(RenderStrategy::ProviderOptions);
    }
    if shape == Some(ProviderShape::OpenCodeProviderMap) && owned("provider") && owned("model") {
        return Some(RenderStrategy::ProviderMap);
    }
    if contains("base_url")
        && surface
            .owned_selectors
            .iter()
            .any(|s| s.starts_with("env."))
    {
        return Some(RenderStrategy::EnvKeys);
    }
    None
}

fn set_op(selector: &str, value: Value, owned_keys: Vec<String>) -> EngineOperation {
    EngineOperation::new(EditOperation::Set {
        selector: Selector::Key(selector.to_owned()),
        value,
    })
    .with_owned_keys(owned_keys)
    .with_create_parent(true)
}

/// Merge scalar leaves into the entry at `selector`; a merge never removes,
/// so a key an earlier render wrote and this one does not stays in place.
/// A nested value is replaced whole: nest through a second merge.
fn merge_op(selector: &str, value: Value, owned_keys: Vec<String>) -> EngineOperation {
    EngineOperation::new(EditOperation::Merge {
        selector: Selector::Key(selector.to_owned()),
        value,
    })
    .with_owned_keys(owned_keys)
    .with_create_parent(true)
}

fn remove_op(selector: &str, owned_keys: Vec<String>) -> EngineOperation {
    EngineOperation::new(EditOperation::Remove {
        selector: Selector::Key(selector.to_owned()),
    })
    .with_owned_keys(owned_keys)
    .with_create_parent(false)
}

/// Upsert `item` in the array at `selector`, matched on `identity_key`; the
/// item replaces the one it matches whole, so a merge is built beforehand.
fn item_op(
    selector: &str,
    item: Value,
    identity_key: &str,
    owned_keys: &[String],
) -> EngineOperation {
    EngineOperation::new(EditOperation::AppendIdentityItem {
        selector: Selector::Key(selector.to_owned()),
        value: item,
        identity_key: identity_key.to_owned(),
    })
    .with_owned_keys(owned_keys.to_vec())
    .with_create_parent(true)
    .with_duplicate_handling(DuplicateHandling::Overwrite)
}

/// Resolve the default model to write: the harness-provider template's
/// `key:model` patch wins, otherwise the provider default.
fn effective_default_model(
    provider: &ProviderDefinition,
    template: Option<&Template>,
) -> Option<String> {
    if let Some(tmpl) = template
        && let Some(patch) = tmpl
            .patches
            .iter()
            .find(|p| p.selector.trim_start_matches("key:") == "model")
        && let Value::String(model) = &patch.value
    {
        return Some(model.clone());
    }
    provider.defaults.default_model.clone()
}

/// Derive the env var name a table-based harness should read the key from.
fn auth_env_var(provider: &ProviderDefinition, warnings: &mut Vec<String>) -> String {
    if let Some(first) = provider.auth.env_var_names.first() {
        return first.clone();
    }
    let derived = format!("{}_API_KEY", provider.id.as_str().to_uppercase());
    warnings.push(format!(
        "provider `{}` declares no auth env var; derived `{derived}` for the harness table entry",
        provider.id
    ));
    derived
}

/// Name a harness entry shows: the display name, else the id.
fn name_or_id(display_name: &str, id: &str) -> String {
    if display_name.is_empty() {
        id.to_owned()
    } else {
        display_name.to_owned()
    }
}

/// The root Claude Code appends `/v1/messages` to, carrying that `/v1` for
/// `@ai-sdk/anthropic`; `None` when a query or a fragment ends the path first.
fn anthropic_sdk_base(root: &str) -> Option<String> {
    if root.contains(['?', '#']) {
        return None;
    }
    let trimmed = root.trim_end_matches('/');
    Some(if trimmed.ends_with("/v1") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1")
    })
}

/// The `npm` package an `OpenCode`-style entry loads for the provider's
/// protocol and the base it sends requests from; `Err` names why none can.
fn opencode_package(
    provider: &ProviderDefinition,
) -> std::result::Result<(&'static str, String), String> {
    let unmapped = || {
        format!(
            "provider map covers the openai-compatible, openai responses and anthropic packages; provider `{}` protocol or endpoints have no mapping",
            provider.id
        )
    };
    match provider.protocol {
        Protocol::OpenAiChat => Ok(("@ai-sdk/openai-compatible", provider.base_url.clone())),
        Protocol::OpenAiResponses => Ok(("@ai-sdk/openai", provider.base_url.clone())),
        Protocol::Anthropic => {
            let Some(root) = provider.endpoint_for_protocol(Protocol::Anthropic) else {
                return Err(unmapped());
            };
            anthropic_sdk_base(root)
                .map(|base| ("@ai-sdk/anthropic", base))
                .ok_or_else(|| {
                    format!(
                        "provider `{}` serves the anthropic protocol from an endpoint holding a query or a fragment, so `@ai-sdk/anthropic` has no base to send from",
                        provider.id
                    )
                })
        }
        Protocol::Gemini | Protocol::Other => Err(unmapped()),
    }
}

/// Why an id cannot name a provider entry: the engine splits a selector on
/// dots and trims each part, so the id has to come back as one part, unchanged.
fn entry_id_flaw(id: &str) -> Option<String> {
    let mut parts = superai_config::executor::key_parts(id);
    let verbatim = parts.next() == Some(id) && parts.next().is_none();
    (!verbatim).then(|| {
        format!(
            "provider id {id:?} cannot be an entry name: the engine splits a selector on dots and trims each part, so the id would address another provider's entry or a key inside it"
        )
    })
}

/// A provider's static headers, the required ones first, then the optional
/// ones. `Err` names the first that cannot go in as a literal.
fn static_headers(
    provider: &ProviderDefinition,
) -> std::result::Result<serde_json::Map<String, Value>, String> {
    let mut headers = serde_json::Map::new();
    for (field, source) in [
        ("required_headers", &provider.required_headers),
        ("optional_headers", &provider.optional_headers),
    ] {
        for (name, value) in source {
            if let Some(reason) = crate::provider::static_header_refusal(field, name, value) {
                return Err(format!("provider `{}` {reason}", provider.id));
            }
            headers.insert(name.clone(), Value::String(value.clone()));
        }
    }
    Ok(headers)
}

/// The Codex catalog file superai writes beside `config.toml`.
pub(crate) const CODEX_MODEL_CATALOG_FILE: &str = "superai-models.json";

// Verbatim upstream `codex-rs/models-manager/prompt.md` (Apache-2.0).
const CODEX_BASE_INSTRUCTIONS: &str = include_str!("../assets/codex_base_instructions.md");

/// The Codex model catalog for `provider`: pretty JSON, models in declared
/// order with retired ones out. `None` when nothing is includable. `Err`
/// names a blank, control-bearing or duplicate model id.
fn codex_model_catalog(
    provider: &ProviderDefinition,
    warnings: &mut Vec<String>,
) -> std::result::Result<Option<Vec<u8>>, String> {
    let included: Vec<&crate::provider::ModelInfo> = provider
        .model_list
        .iter()
        .filter(|model| model.status != crate::provider::ModelStatus::Retired)
        .collect();
    if included.is_empty() {
        return Ok(None);
    }
    let mut seen: Vec<String> = Vec::new();
    for model in &included {
        if model.id.trim().is_empty() || model.id.chars().any(char::is_control) {
            return Err(format!(
                "provider `{}` has a model id that is blank or holds a control character",
                provider.id
            ));
        }
        let lower = model.id.to_lowercase();
        if seen.contains(&lower) {
            return Err(format!(
                "provider `{}` lists model id `{}` more than once, case aside",
                provider.id, model.id
            ));
        }
        seen.push(lower);
    }
    let mut dropped_modality = false;
    let mut models: Vec<Value> = Vec::new();
    for (index, model) in included.iter().enumerate() {
        models.push(codex_catalog_entry(
            model,
            (index + 1) as u64,
            &mut dropped_modality,
        ));
    }
    if dropped_modality {
        warnings.push(format!(
            "provider `{}` models declare video or pdf input; codex catalogs carry text, image and audio only",
            provider.id
        ));
    }
    let root = serde_json::json!({"models": models});
    let mut text = serde_json::to_string_pretty(&root).map_err(|error| {
        format!(
            "provider `{}` codex catalog cannot be serialized: {error}",
            provider.id
        )
    })?;
    text.push('\n');
    Ok(Some(text.into_bytes()))
}

/// One catalog entry for `model` at `priority`; `dropped` records a
/// modality Codex has no word for.
fn codex_catalog_entry(
    model: &crate::provider::ModelInfo,
    priority: u64,
    dropped: &mut bool,
) -> Value {
    let mut modalities: Vec<Value> = Vec::new();
    for modality in &model.input_modalities {
        let word = match modality {
            Modality::Text => Some("text"),
            Modality::Image => Some("image"),
            Modality::Audio => Some("audio"),
            Modality::Video | Modality::Pdf => {
                *dropped = true;
                None
            }
        };
        if let Some(word) = word
            && !modalities.iter().any(|seen| seen.as_str() == Some(word))
        {
            modalities.push(Value::String(word.to_owned()));
        }
    }
    if modalities.is_empty() {
        modalities.push(Value::String("text".to_owned()));
    }
    let mut entry = serde_json::Map::new();
    entry.insert("slug".to_owned(), Value::String(model.id.clone()));
    entry.insert(
        "display_name".to_owned(),
        Value::String(name_or_id(
            model.display_name.as_deref().unwrap_or_default(),
            &model.id,
        )),
    );
    entry.insert(
        "description".to_owned(),
        match &model.display_name {
            Some(name) => Value::String(name.clone()),
            None => Value::Null,
        },
    );
    entry.insert(
        "base_instructions".to_owned(),
        Value::String(CODEX_BASE_INSTRUCTIONS.to_owned()),
    );
    entry.insert(
        "supported_reasoning_levels".to_owned(),
        Value::Array(Vec::new()),
    );
    entry.insert(
        "shell_type".to_owned(),
        Value::String("unified_exec".to_owned()),
    );
    entry.insert("visibility".to_owned(), Value::String("list".to_owned()));
    entry.insert("supported_in_api".to_owned(), Value::Bool(true));
    entry.insert("priority".to_owned(), Value::from(priority));
    entry.insert("support_verbosity".to_owned(), Value::Bool(false));
    entry.insert("default_verbosity".to_owned(), Value::Null);
    entry.insert(
        "apply_patch_tool_type".to_owned(),
        Value::String("freeform".to_owned()),
    );
    entry.insert(
        "truncation_policy".to_owned(),
        serde_json::json!({"mode": "tokens", "limit": 10000}),
    );
    entry.insert(
        "experimental_supported_tools".to_owned(),
        Value::Array(Vec::new()),
    );
    entry.insert("input_modalities".to_owned(), Value::Array(modalities));
    if let Some(window) = model.limits.context_tokens.filter(|window| *window > 0)
        && let Ok(window) = i64::try_from(window)
    {
        entry.insert("context_window".to_owned(), Value::from(window));
    }
    entry.insert(
        "effective_context_window_percent".to_owned(),
        Value::from(95),
    );
    entry.insert(
        "supports_parallel_tool_calls".to_owned(),
        Value::Bool(model.supports_tools),
    );
    entry.insert(
        "supports_reasoning_summaries".to_owned(),
        Value::Bool(false),
    );
    Value::Object(entry)
}
/// How many models a catalog for `provider` holds.
fn codex_catalog_model_count(provider: &ProviderDefinition) -> usize {
    provider
        .model_list
        .iter()
        .filter(|model| model.status != crate::provider::ModelStatus::Retired)
        .count()
}

/// The count-only line a preview shows for a written catalog.
fn catalog_written_line(file: &str, provider_id: &str, count: usize) -> String {
    if count == 1 {
        format!("{file}: (written) 1 model from provider `{provider_id}`")
    } else {
        format!("{file}: (written) {count} models from provider `{provider_id}`")
    }
}

/// Whether a `model_catalog_json` value names superai's catalog file.
fn pointer_names_catalog(value: Option<&Value>, config_root: &std::path::Path) -> bool {
    let Some(pointer) = value.and_then(Value::as_str) else {
        return false;
    };
    if pointer == CODEX_MODEL_CATALOG_FILE {
        return true;
    }
    std::path::Path::new(pointer) == config_root.join(CODEX_MODEL_CATALOG_FILE)
}

/// The digest of the catalog file on disk, when it can be read.
fn catalog_file_digest(config_root: &std::path::Path) -> Option<String> {
    let path = config_root.join(CODEX_MODEL_CATALOG_FILE);
    let bytes = std::fs::read(&path).ok()?;
    superai_config::snapshot::snapshot_with_bytes(&path, &bytes).digest
}
/// Absolute paths of a plan's extra writes and removes, writes first.
fn joined_extra_paths(
    config_root: &std::path::Path,
    writes: &[ExtraWrite],
    removes: &[String],
) -> Vec<PathBuf> {
    writes
        .iter()
        .map(|write| crate::paths::join_surface_path(config_root, &write.relative_path))
        .chain(
            removes
                .iter()
                .map(|remove| crate::paths::join_surface_path(config_root, remove)),
        )
        .collect()
}

/// `{env:NAME}` or `{file:path}` in `text`: the harness replaces both in any
/// config value (opencode.md §1). Case is ignored; the forks are not read here.
fn harness_substitution(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("{env:") || lower.contains("{file:")
}

/// Why a provider-map entry cannot carry `part` of `provider` as it is
/// written; the part is named, never the text.
fn substituted_part_reason(provider: &ProviderDefinition, part: &str) -> String {
    format!(
        "provider `{}` has a {part} holding `{{env:...}}` or `{{file:...}}`, which the harness replaces with an environment variable or a local file's contents; nothing is written",
        provider.id
    )
}

/// The `model` a provider map selects, `<provider id>/<model>`, or why the
/// model cannot go in as it is written.
fn map_model(
    provider: &ProviderDefinition,
    part: &str,
    model: &str,
) -> std::result::Result<String, String> {
    if harness_substitution(model) {
        return Err(substituted_part_reason(provider, part));
    }
    Ok(format!("{}/{}", provider.id, model))
}

/// The refusal a planned change reports under the provider-map shape.
fn map_refused(adapter: &dyn Adapter, operation: &str, reason: String) -> CoreError {
    CoreError::UnsupportedOperation {
        harness: adapter.id().to_string(),
        operation: operation.to_owned(),
        reason,
    }
}

/// What a provider-map entry takes from its provider, besides the model.
struct ProviderMapEntry {
    npm: &'static str,
    name: String,
    options: serde_json::Map<String, Value>,
    headers: serde_json::Map<String, Value>,
}

/// The entry for `provider` under the provider-map shape, or why none can be
/// written for it.
fn provider_map_entry(
    provider: &ProviderDefinition,
    warnings: &mut Vec<String>,
) -> std::result::Result<ProviderMapEntry, String> {
    let (npm, base_url) = opencode_package(provider)?;
    let headers = static_headers(provider)?;
    let substituted = |part: &str| substituted_part_reason(provider, part);
    if harness_substitution(&base_url) {
        return Err(substituted("base URL"));
    }
    if harness_substitution(&provider.display_name) {
        return Err(substituted("display name"));
    }
    for (name, value) in &headers {
        if harness_substitution(name) {
            return Err(substituted("header name"));
        }
        if value.as_str().is_some_and(harness_substitution) {
            return Err(substituted(&format!("value of header `{name}`")));
        }
    }
    let mut options = serde_json::Map::new();
    options.insert("baseURL".to_owned(), Value::String(base_url));
    // The harness substitutes `{env:NAME}`, so only a plain identifier
    // may sit inside the braces.
    match provider.auth.env_var_names.first() {
        Some(name) if crate::provider::is_env_var_identifier(name) => {
            options.insert(
                "apiKey".to_owned(),
                Value::String(format!("{{env:{name}}}")),
            );
        }
        _ => warnings.push(format!(
            "provider `{}` declares no usable auth env var name; this render writes no `options.apiKey`, so the harness must already hold the key",
            provider.id
        )),
    }
    let name = name_or_id(&provider.display_name, provider.id.as_str());
    Ok(ProviderMapEntry {
        npm,
        name,
        options,
        headers,
    })
}

/// The variable Zed reads the key from: `<id>_API_KEY` in upper snake case, where a digit
/// beside a letter starts a word. `None` for an id beyond lowercase letters, digits, `-` and `_`.
fn zed_api_key_var(id: &str) -> Option<String> {
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if !id.chars().all(|c| alnum(c) || c == '-' || c == '_') {
        return None;
    }
    let mut name = String::with_capacity(id.len() + 8);
    let mut previous: Option<char> = None;
    for c in id.chars() {
        let meets = |p: char| alnum(p) && alnum(c) && p.is_ascii_digit() != c.is_ascii_digit();
        if previous.is_some_and(meets) {
            name.push('_');
        }
        name.push(if c == '-' || c == '_' {
            '_'
        } else {
            c.to_ascii_uppercase()
        });
        previous = Some(c);
    }
    Some(format!("{name}_API_KEY"))
}

/// The `max_tokens` window for one model, with the warning owed when it
/// is left out: the declared context, or input plus output without one.
fn zed_max_tokens(
    model: &crate::provider::ModelInfo,
    provider_id: &str,
    warnings: &mut Vec<String>,
) -> Option<u64> {
    let positive = |tokens: Option<u64>| tokens.filter(|tokens| *tokens > 0);
    if let Some(context) = positive(model.limits.context_tokens) {
        return Some(context);
    }
    let Some(input) = positive(model.limits.input_tokens) else {
        warnings.push(format!(
            "model `{}` of provider `{}` declares no context window; zed requires one, so it is left out of `available_models`",
            model.id, provider_id
        ));
        return None;
    };
    let window =
        positive(model.limits.output_tokens).map_or(Some(input), |out| input.checked_add(out));
    if window.is_none() {
        warnings.push(format!(
            "model `{}` of provider `{}` prompt plus output window overflows; zed requires one, so it is left out of `available_models`",
            model.id, provider_id
        ));
    }
    window
}

/// Why no surface takes the provider: the harness owns no writable
/// selectors, or none that a declared shape renders.
fn no_strategy_reason(surfaces: &[ConfigSurface]) -> String {
    if surfaces
        .iter()
        .any(|s| is_writable(s) && !s.owned_selectors.is_empty())
    {
        "harness owns writable selectors but declares no provider shape that renders them"
            .to_owned()
    } else {
        "harness declares no writable provider-owned selectors (managed backend)".to_owned()
    }
}

/// The first surface in declaration order that takes a provider, with its
/// strategy.
fn first_renderable_surface<'a>(
    surfaces: &'a [ConfigSurface],
    adapter: &dyn Adapter,
) -> Option<(&'a ConfigSurface, RenderStrategy)> {
    let shape = adapter.provider_shape();
    surfaces
        .iter()
        .find_map(|surface| strategy_for(surface, shape).map(|strategy| (surface, strategy)))
}

/// The `supported_operations` row a provider change needs.
const CONFIGURE_PROVIDER: &str = "configure_provider";

/// Why the adapter's declared support refuses a provider change: the
/// `configure_provider` row permits no write, or is not declared.
fn declared_support_reason(adapter: &dyn Adapter) -> Option<String> {
    match adapter
        .supported_operations()
        .into_iter()
        .find(|(name, _)| name == CONFIGURE_PROVIDER)
    {
        Some((_, support)) if support.permits_mutation() => None,
        Some((_, support)) => Some(format!(
            "harness declares `{CONFIGURE_PROVIDER}` as `{support}`, which permits no provider change"
        )),
        None => Some(format!(
            "harness declares no `{CONFIGURE_PROVIDER}` operation"
        )),
    }
}

/// Render a provider into typed adapter mutations (PRV-03): pure, nothing
/// is written; auth appears as a sink/variable name only, never a secret.
pub fn render_provider_into_adapter(
    provider: &ProviderDefinition,
    template: Option<&Template>,
    adapter: &dyn Adapter,
    instance: &Instance,
) -> RenderOutcome {
    render_provider_with_surfaces(
        provider,
        template,
        adapter,
        instance,
        &adapter.config_surfaces(),
    )
}

#[expect(clippy::too_many_lines, reason = "strategy table is deliberate")]
fn render_provider_with_surfaces(
    provider: &ProviderDefinition,
    template: Option<&Template>,
    adapter: &dyn Adapter,
    instance: &Instance,
    surfaces: &[ConfigSurface],
) -> RenderOutcome {
    if let Some(reason) = declared_support_reason(adapter) {
        return RenderOutcome::Unsupported(RenderUnsupported {
            harness: adapter.id().to_string(),
            protocol: provider.protocol,
            reason,
        });
    }
    let mut warnings: Vec<String> = Vec::new();
    if !instance.harness.eq_case_fold(&adapter.id()) {
        warnings.push(format!(
            "instance harness `{}` differs from adapter `{}`; rendering targets the adapter's surfaces",
            instance.harness, adapter.id()
        ));
    }
    if let Some(tmpl) = template
        && tmpl.provider != provider.id
    {
        warnings.push(format!(
            "template `{}` targets provider `{}`, rendering provider `{}` anyway",
            tmpl.id, tmpl.provider, provider.id
        ));
    }
    // Render to the FIRST writable surface in declaration order; per-profile
    // override layers are user-created and must not be hijacked.
    let Some((surface, strategy)) = first_renderable_surface(surfaces, adapter) else {
        return RenderOutcome::Unsupported(RenderUnsupported {
            harness: adapter.id().to_string(),
            protocol: provider.protocol,
            reason: no_strategy_reason(surfaces),
        });
    };
    // The entry name is one level of a dotted selector, so an id the engine
    // would split is refused before any operation is built.
    if matches!(
        strategy,
        RenderStrategy::ModelProvidersTable
            | RenderStrategy::ProvidersTable
            | RenderStrategy::ProviderMap
    ) && let Some(reason) = entry_id_flaw(provider.id.as_str())
    {
        return RenderOutcome::Unsupported(RenderUnsupported {
            harness: adapter.id().to_string(),
            protocol: provider.protocol,
            reason,
        });
    }
    let owned_keys = surface.owned_selectors.clone();
    let owned = |needle: &str| {
        surface
            .owned_selectors
            .iter()
            .any(|s| s.eq_ignore_ascii_case(needle))
    };
    let model_default = effective_default_model(provider, template);
    let mut operations: Vec<EngineOperation> = Vec::new();
    let mut auth_env_var_out: Option<String> = None;
    let mut wrote_api_key = false;
    let mut extra_files: Vec<RenderedExtraFile> = Vec::new();

    match strategy {
        RenderStrategy::EnvKeys => {
            // The harness speaks one wire protocol and takes an endpoint via
            // env keys; rendering requires an endpoint that serves it.
            let Some(endpoint) = provider.endpoint_for_protocol(Protocol::Anthropic) else {
                return RenderOutcome::Unsupported(RenderUnsupported {
                    harness: adapter.id().to_string(),
                    protocol: provider.protocol,
                    reason: format!(
                        "harness transport is the anthropic messages protocol; provider `{}` exposes no anthropic-capable endpoint (protocol `{}`, {} endpoint variant(s))",
                        provider.id,
                        provider.protocol,
                        provider.endpoints.len()
                    ),
                });
            };
            let mut wrote_base = false;
            for sel in &surface.owned_selectors {
                let lower = sel.to_ascii_lowercase();
                if lower.contains("base_url") {
                    operations.push(set_op(
                        sel,
                        Value::String(endpoint.to_owned()),
                        owned_keys.clone(),
                    ));
                    wrote_base = true;
                } else if lower.contains("auth_token") || lower.contains("api_key") {
                    auth_env_var_out = Some(sel.split('.').next_back().unwrap_or(sel).to_owned());
                }
            }
            if !wrote_base {
                return RenderOutcome::Unsupported(RenderUnsupported {
                    harness: adapter.id().to_string(),
                    protocol: provider.protocol,
                    reason: "env-key surface declares no base-url selector".to_owned(),
                });
            }
            // A role the provider leaves out is not written: the value on
            // disk stays whatever the user or an earlier render put there.
            for (role, selector) in adapter.model_role_selectors() {
                let Some(model) = provider
                    .defaults
                    .model_roles
                    .iter()
                    .find(|assign| assign.role.eq_ignore_ascii_case(role))
                else {
                    continue;
                };
                operations.push(set_op(
                    selector,
                    Value::String(model.model.clone()),
                    owned_keys.clone(),
                ));
            }
            if owned("model")
                && let Some(model) = model_default
            {
                operations.push(set_op("model", Value::String(model), owned_keys));
            }
        }
        RenderStrategy::ModelProvidersTable => {
            // Current Codex builds speak responses alone (codex-cli.md §1), so a
            // provider serving it, by itself or through a variant, goes on that wire.
            let codex = adapter.provider_shape() == Some(ProviderShape::CodexModelProviders);
            let responses = codex
                .then(|| provider.endpoint_for_protocol(Protocol::OpenAiResponses))
                .flatten();
            let (wire_api, base_url) = match responses {
                Some(base_url) => ("responses", base_url),
                None => match provider.protocol {
                    Protocol::OpenAiChat => ("chat", provider.base_url.as_str()),
                    Protocol::OpenAiResponses => ("responses", provider.base_url.as_str()),
                    Protocol::Anthropic | Protocol::Gemini | Protocol::Other => {
                        return RenderOutcome::Unsupported(RenderUnsupported {
                            harness: adapter.id().to_string(),
                            protocol: provider.protocol,
                            reason: format!(
                                "model_providers table speaks the openai wire_api (chat|responses); provider `{}` protocol has no mapping",
                                provider.id
                            ),
                        });
                    }
                },
            };
            let entry = serde_json::json!({
                "name": name_or_id(&provider.display_name, provider.id.as_str()),
                "base_url": base_url,
                "env_key": auth_env_var(provider, &mut warnings),
                "wire_api": wire_api,
            });
            let table = format!("model_providers.{}", provider.id.as_str());
            operations.push(merge_op(&table, entry, owned_keys.clone()));
            if adapter.provider_shape() == Some(ProviderShape::CodexModelProviders) {
                // Checked here as well as at load: a definition built in code
                // never went through `validate`.
                let headers = match static_headers(provider) {
                    Ok(headers) => headers,
                    Err(reason) => {
                        return RenderOutcome::Unsupported(RenderUnsupported {
                            harness: adapter.id().to_string(),
                            protocol: provider.protocol,
                            reason,
                        });
                    }
                };
                // A merge of its own, so a header the user wrote in the table
                // stays beside the provider's.
                if !headers.is_empty() {
                    operations.push(merge_op(
                        &format!("{table}.http_headers"),
                        Value::Object(headers),
                        owned_keys.clone(),
                    ));
                }
                match codex_model_catalog(provider, &mut warnings) {
                    Ok(Some(content)) if owned("model_catalog_json") => {
                        operations.push(set_op(
                            "model_catalog_json",
                            Value::String(CODEX_MODEL_CATALOG_FILE.to_owned()),
                            owned_keys.clone(),
                        ));
                        extra_files.push(RenderedExtraFile {
                            relative_path: CODEX_MODEL_CATALOG_FILE.to_owned(),
                            content,
                            kind: DocumentKind::Json,
                        });
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => warnings.push(format!(
                        "provider `{}` lists no model; no catalog written",
                        provider.id
                    )),
                    Err(reason) => {
                        return RenderOutcome::Unsupported(RenderUnsupported {
                            harness: adapter.id().to_string(),
                            protocol: provider.protocol,
                            reason,
                        });
                    }
                }
            }
            if owned("model_provider") {
                operations.push(set_op(
                    "model_provider",
                    Value::String(provider.id.to_string()),
                    owned_keys.clone(),
                ));
            }
            if owned("model")
                && let Some(model) = model_default
            {
                operations.push(set_op("model", Value::String(model), owned_keys));
            }
        }
        RenderStrategy::ProvidersTable => {
            if !matches!(
                provider.protocol,
                Protocol::OpenAiChat | Protocol::OpenAiResponses
            ) {
                return RenderOutcome::Unsupported(RenderUnsupported {
                    harness: adapter.id().to_string(),
                    protocol: provider.protocol,
                    reason: format!(
                        "providers table speaks the openai-compatible protocol; provider `{}` does not",
                        provider.id
                    ),
                });
            }
            let entry = serde_json::json!({
                "base_url": provider.base_url,
                "api_key_env": auth_env_var(provider, &mut warnings),
            });
            let table = format!("providers.{}", provider.id.as_str());
            operations.push(merge_op(&table, entry, owned_keys.clone()));
            if owned("default_model")
                && let Some(model) = model_default
            {
                operations.push(set_op("default_model", Value::String(model), owned_keys));
            }
        }
        RenderStrategy::ProviderOptions => {
            if !matches!(provider.protocol, Protocol::OpenAiChat) {
                return RenderOutcome::Unsupported(RenderUnsupported {
                    harness: adapter.id().to_string(),
                    protocol: provider.protocol,
                    reason: format!(
                        "provider/options shape maps a single openai_chat endpoint; provider `{}` protocol has no mapping",
                        provider.id
                    ),
                });
            }
            warnings.push(
                "zcode config schema research is incomplete; verify the provider/options keys after render"
                    .to_owned(),
            );
            operations.push(set_op(
                "provider",
                Value::String(provider.id.to_string()),
                owned_keys.clone(),
            ));
            let options = serde_json::json!({
                "baseUrl": provider.base_url,
                "apiKeyEnv": auth_env_var(provider, &mut warnings),
            });
            operations.push(merge_op("options", options, owned_keys));
        }
        RenderStrategy::ProviderMap => {
            let unsupported = |reason: String| {
                RenderOutcome::Unsupported(RenderUnsupported {
                    harness: adapter.id().to_string(),
                    protocol: provider.protocol,
                    reason,
                })
            };
            let entry = match provider_map_entry(provider, &mut warnings) {
                Ok(entry) => entry,
                Err(reason) => return unsupported(reason),
            };
            wrote_api_key = entry.options.contains_key("apiKey");
            let model = match model_default {
                Some(model) => match map_model(provider, "default model", &model) {
                    Ok(model) => Some(Value::String(model)),
                    Err(reason) => return unsupported(reason),
                },
                None => None,
            };
            let table = format!("provider.{}", provider.id.as_str());
            operations.push(merge_op(
                &table,
                serde_json::json!({ "npm": entry.npm, "name": entry.name }),
                owned_keys.clone(),
            ));
            operations.push(merge_op(
                &format!("{table}.options"),
                Value::Object(entry.options),
                owned_keys.clone(),
            ));
            // A merge of its own, so a header the user wrote stays beside the
            // provider's.
            if !entry.headers.is_empty() {
                operations.push(merge_op(
                    &format!("{table}.options.headers"),
                    Value::Object(entry.headers),
                    owned_keys.clone(),
                ));
            }
            if let Some(model) = model {
                operations.push(set_op("model", model, owned_keys));
            }
        }
        RenderStrategy::ZedOpenAiCompatible => {
            if provider.protocol != Protocol::OpenAiChat {
                return RenderOutcome::Unsupported(RenderUnsupported {
                    harness: adapter.id().to_string(),
                    protocol: provider.protocol,
                    reason: format!(
                        "language_models.openai_compatible speaks the openai chat completions protocol; provider `{}` protocol has no mapping",
                        provider.id
                    ),
                });
            }
            // Zed names the key variable after the entry's id and reads no
            // other, so a provider declaring a different name gets no entry.
            let Some(zed_var) = zed_api_key_var(provider.id.as_str()) else {
                return RenderOutcome::Unsupported(RenderUnsupported {
                    harness: adapter.id().to_string(),
                    protocol: provider.protocol,
                    reason: format!(
                        "zed names the key variable after the provider id in upper snake case, which superai derives only for an id of lowercase letters, digits, `-` and `_`; provider id is `{}`",
                        provider.id
                    ),
                });
            };
            match provider.auth.env_var_names.first() {
                Some(name) if name == &zed_var => {}
                Some(name) => {
                    return RenderOutcome::Unsupported(RenderUnsupported {
                        harness: adapter.id().to_string(),
                        protocol: provider.protocol,
                        reason: format!(
                            "zed reads the key of provider `{}` only from `{zed_var}`; the provider declares `{name}`",
                            provider.id
                        ),
                    });
                }
                None => warnings.push(format!(
                    "provider `{}` declares no auth env var; zed reads `{zed_var}`",
                    provider.id
                )),
            }
            let table = format!("language_models.openai_compatible.{}", provider.id.as_str());
            operations.push(merge_op(
                &table,
                serde_json::json!({ "api_url": provider.base_url }),
                owned_keys.clone(),
            ));
            let models_path = format!("{table}.available_models");
            let positive = |tokens: Option<u64>| tokens.filter(|tokens| *tokens > 0);
            for model in &provider.model_list {
                if model.status == crate::provider::ModelStatus::Retired {
                    continue;
                }
                // Zed reads `max_tokens` as the context window. Without a
                // declared context, input plus output stands in for it.
                let output = positive(model.limits.output_tokens);
                let Some(window) = zed_max_tokens(model, provider.id.as_str(), &mut warnings)
                else {
                    continue;
                };
                let mut item = serde_json::Map::new();
                item.insert("name".to_owned(), Value::String(model.id.clone()));
                item.insert(
                    "display_name".to_owned(),
                    Value::String(name_or_id(
                        model.display_name.as_deref().unwrap_or_default(),
                        &model.id,
                    )),
                );
                item.insert("max_tokens".to_owned(), Value::from(window));
                if let Some(out) = output {
                    item.insert("max_output_tokens".to_owned(), Value::from(out));
                }
                // Written keys merge into any capabilities object already on disk.
                item.insert(
                    "capabilities".to_owned(),
                    serde_json::json!({
                        "tools": model.supports_tools,
                        "images": model.input_modalities.contains(&Modality::Image),
                        "parallel_tool_calls": false,
                        "prompt_cache_key": false,
                        "chat_completions": true,
                    }),
                );
                // Zed offers its thinking toggle only when `reasoning_effort` is
                // set and not `none`; models without explicit levels default to `high`.
                if model.supports_reasoning {
                    item.insert(
                        "reasoning_effort".to_owned(),
                        Value::String("high".to_owned()),
                    );
                }
                operations.push(item_op(
                    &models_path,
                    Value::Object(item),
                    "name",
                    &owned_keys,
                ));
            }
            if (owned("agent") || owned("agent.default_model"))
                && let Some(model) = model_default
            {
                operations.push(merge_op(
                    "agent.default_model",
                    serde_json::json!({
                        "provider": provider.id.as_str(),
                        "model": model,
                    }),
                    owned_keys,
                ));
            }
        }
        RenderStrategy::ClineOpenAiCompatible => {
            if provider.protocol != Protocol::OpenAiChat {
                return RenderOutcome::Unsupported(RenderUnsupported {
                    harness: adapter.id().to_string(),
                    protocol: provider.protocol,
                    reason: format!(
                        "`apiProvider` `{CLINE_OPENAI_COMPATIBLE}` speaks the openai chat completions protocol; provider `{}` protocol has no mapping",
                        provider.id
                    ),
                });
            }
            // Only the adapter's selectors and the cline fixtures name these
            // keys; whether a Cline reads them is not established here.
            operations.push(set_op(
                "apiProvider",
                Value::String(CLINE_OPENAI_COMPATIBLE.to_owned()),
                owned_keys.clone(),
            ));
            operations.push(set_op(
                "openAiBaseUrl",
                Value::String(provider.base_url.clone()),
                owned_keys.clone(),
            ));
            if let Some(model) = model_default {
                operations.push(set_op("openAiModelId", Value::String(model), owned_keys));
            }
        }
    }

    let resolved_sink = crate::provider::resolve_api_key_sink_in(surfaces, &adapter.id()).ok();
    let auth_sink = resolved_sink.or_else(|| {
        wrote_api_key.then(|| ApiKeySink {
            kind: ApiKeySinkKind::ConfigField,
            surface_id: surface.id.clone(),
            selector: format!("provider.{}.options.apiKey", provider.id),
            description: format!("env reference at `provider.{}.options.apiKey`", provider.id),
        })
    });
    if auth_sink.is_none() && strategy != RenderStrategy::ProviderMap {
        warnings.push(format!(
            "harness `{}` declares no config/env key sink; auth placement may require external login",
            adapter.id()
        ));
    }
    RenderOutcome::Supported(ProviderRender {
        surface_id: surface.id.clone(),
        kind: surface.kind,
        operations,
        auth_sink,
        auth_env_var: auth_env_var_out,
        warnings,
        extra_files,
    })
}

/// Where a detected credential lives (type only, never the secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum CredentialSourceKind {
    /// Non-empty env-style field inside the harness config.
    ConfigEnvField,
    /// Env file entry under the isolated root.
    EnvFile,
    /// Externally managed (keychain/login); presence inferred from config shape.
    External,
}

/// Credential presence without the secret (PRV-05).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CredentialPresence {
    /// Whether a credential-shaped field is set.
    pub present: bool,
    /// Where it lives.
    pub source: CredentialSourceKind,
    /// Selector the field was found at.
    pub selector: String,
}

/// One detected model-role slot (default model, provider switch, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelRole {
    /// Role name, e.g. `model`, or the `opus` a harness pins.
    pub role: String,
    /// Selector the role was read from.
    pub selector: String,
    /// Value read (model id / provider id, never secret-shaped).
    pub value: String,
    /// Surface the value was read from.
    pub surface: String,
}

/// Adapter/template compatibility verdict for the detected pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum CompatVerdict {
    /// Declared support permits the write, and nothing found counts against
    /// the pair.
    Compatible,
    /// The harness cannot express the detected provider, or its declared
    /// support permits no write; `reason` says which.
    Incompatible {
        /// Why the pair is incompatible.
        reason: String,
    },
    /// Nothing detected to check.
    NothingDetected,
}

/// Effective provider state, read FRESH from the instance config (PRV-05);
/// ephemeral by design, never persisted, never carries a secret.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EffectiveProviderReport {
    /// Instance whose config was inspected.
    pub instance_id: String,
    /// Detected provider, when one matches known data.
    pub detected_provider: Option<DetectedProvider>,
    /// Model-role slots currently set.
    pub model_roles: Vec<ModelRole>,
    /// Credential presence (never the value).
    pub credential: Option<CredentialPresence>,
    /// Surface that won for provider configuration (highest precedence with
    /// a provider-ish value present).
    pub winning_layer: Option<String>,
    /// Provider-shaped fields outside adapter-owned selectors.
    pub unknown_fields: Vec<String>,
    /// Adapter/template compatibility verdict.
    pub compatibility: CompatVerdict,
}

/// The provider detected from live config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedProvider {
    /// Matching provider id from the supplied definitions, when found.
    pub id: Option<String>,
    /// Protocol the harness pair speaks (from the matched definition or the
    /// surface shape).
    pub protocol: Option<Protocol>,
    /// Endpoint in use (never secret-shaped; query strings are redacted).
    pub endpoint: String,
}

/// Read a surface's document fresh from the instance root.
fn load_surface_value(path: &std::path::Path, kind: DocumentKind) -> Result<Option<Value>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(CoreError::InvalidPath {
                kind: "instance_config".to_owned(),
                value: path.display().to_string(),
                reason: format!("cannot read config: {e}"),
            });
        }
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    parse_surface_bytes(path, &bytes, kind)
}

/// A TOML parser message without the line it points at: that line may hold a key.
fn toml_parse_message(error: &toml_edit::TomlError, text: &str) -> String {
    let at = error
        .span()
        .map(|span| {
            let before = text.get(..span.start).unwrap_or_default();
            let line = before.matches('\n').count() + 1;
            let column = before
                .rsplit('\n')
                .next()
                .map_or(0, |last| last.chars().count())
                + 1;
            format!(" at line {line}, column {column}")
        })
        .unwrap_or_default();
    format!("{}{at}", error.message())
}

/// The `bytes` of a `kind` document as a value; blank bytes and a kind with
/// no codec read as `None`.
fn parse_surface_bytes(
    path: &std::path::Path,
    bytes: &[u8],
    kind: DocumentKind,
) -> Result<Option<Value>> {
    Ok(match kind {
        DocumentKind::Json => {
            Some(
                serde_json::from_slice::<Value>(bytes).map_err(|e| CoreError::Parse {
                    path: path.to_path_buf(),
                    kind: "json".to_owned(),
                    message: e.to_string(),
                })?,
            )
        }
        DocumentKind::Jsonc => {
            let text = std::str::from_utf8(bytes).map_err(|e| CoreError::Parse {
                path: path.to_path_buf(),
                kind: "jsonc".to_owned(),
                message: format!("invalid utf-8: {e}"),
            })?;
            let stripped = superai_config::jsonc::strip_jsonc(text);
            if stripped.trim().is_empty() {
                None
            } else {
                Some(
                    serde_json::from_str::<Value>(&stripped).map_err(|e| CoreError::Parse {
                        path: path.to_path_buf(),
                        kind: "jsonc".to_owned(),
                        message: e.to_string(),
                    })?,
                )
            }
        }
        DocumentKind::Yaml => {
            Some(
                yaml_serde::from_slice::<Value>(bytes).map_err(|e| CoreError::Parse {
                    path: path.to_path_buf(),
                    kind: "yaml".to_owned(),
                    message: e.to_string(),
                })?,
            )
        }
        DocumentKind::Toml => {
            let text = String::from_utf8_lossy(bytes);
            let doc = text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|e| CoreError::Parse {
                    path: path.to_path_buf(),
                    kind: "toml".to_owned(),
                    message: toml_parse_message(&e, &text),
                })?;
            Some(crate::toml_convert::document_into_value(doc))
        }
        _ => None,
    })
}

fn normalize_endpoint_for_match(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// The endpoint a provider entry holds: `base_url`, `baseUrl`, Zed's `api_url`
/// or, for an `OpenCode`-style entry, `options.baseURL`.
fn entry_endpoint(entry: &Value) -> Option<&str> {
    let fields = entry.as_object()?;
    fields
        .get("base_url")
        .or_else(|| fields.get("baseUrl"))
        .or_else(|| fields.get("api_url"))
        .or_else(|| {
            fields
                .get("options")
                .and_then(|options| options.get("baseURL"))
        })
        .and_then(Value::as_str)
}

fn model_slot_role<'a>(adapter: &dyn Adapter, selector: &'a str) -> Option<&'a str> {
    adapter
        .model_role_selectors()
        .iter()
        .find(|(_, pinned)| *pinned == selector)
        .map(|(role, _)| *role)
        .or(matches!(
            selector,
            "model" | "default_model" | "model_provider" | "small_model"
        )
        .then_some(selector))
}

fn match_endpoint_in(endpoint: &str, providers: &[ProviderDefinition]) -> DetectedProvider {
    let normalized = normalize_endpoint_for_match(endpoint);
    let matched = providers.iter().find(|p| {
        normalize_endpoint_for_match(&p.base_url) == normalized
            || p.endpoints
                .iter()
                .any(|v| normalize_endpoint_for_match(&v.base_url) == normalized)
    });
    DetectedProvider {
        id: matched.map(|p| p.id.to_string()),
        protocol: matched.map(|p| p.protocol),
        endpoint: crate::health::redact_url(endpoint),
    }
}

/// Extract Zed's `agent.default_model` (`{provider, model}`) into `model_roles`
/// and prefer its provider when resolving `detected`.
fn inspect_zed_default_model(
    root: &Value,
    surface_id: &str,
    providers: &[ProviderDefinition],
    model_roles: &mut Vec<ModelRole>,
    detected: &mut Option<DetectedProvider>,
) -> bool {
    let Some(default_model) = root
        .get("agent")
        .and_then(|agent| agent.get("default_model"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    let mut found_any = false;
    if let Some(provider_value) = default_model.get("provider").and_then(Value::as_str) {
        found_any = true;
        model_roles.push(ModelRole {
            role: "model_provider".to_owned(),
            selector: "agent.default_model.provider".to_owned(),
            value: provider_value.to_owned(),
            surface: surface_id.to_owned(),
        });
        let entry_match = root
            .get("language_models")
            .and_then(|lm| lm.get("openai_compatible"))
            .and_then(|oc| oc.get(provider_value))
            .and_then(entry_endpoint)
            .map(|endpoint| {
                let mut found = match_endpoint_in(endpoint, providers);
                found.id.get_or_insert_with(|| provider_value.to_owned());
                found
            });
        let catalog_match = providers
            .iter()
            .find(|p| p.id.as_str().eq_ignore_ascii_case(provider_value))
            .map(|p| DetectedProvider {
                id: Some(p.id.to_string()),
                protocol: Some(p.protocol),
                endpoint: crate::health::redact_url(&p.base_url),
            });
        if let Some(active) = entry_match.or(catalog_match) {
            *detected = Some(active);
        }
    }
    if let Some(model_value) = default_model.get("model").and_then(Value::as_str) {
        found_any = true;
        model_roles.push(ModelRole {
            role: "model".to_owned(),
            selector: "agent.default_model.model".to_owned(),
            value: model_value.to_owned(),
            surface: surface_id.to_owned(),
        });
    }
    found_any
}

/// Inspect the effective provider state (PRV-05): reads every writable
/// surface FRESH, reports credential PRESENCE only, never writes.
#[expect(
    clippy::excessive_nesting,
    reason = "fresh-scan branches over surfaces and selectors"
)]
#[expect(clippy::too_many_lines, reason = "strategy table is deliberate")]
pub fn inspect_effective_provider(
    instance: &Instance,
    adapter: &dyn Adapter,
    providers: &[ProviderDefinition],
) -> Result<EffectiveProviderReport> {
    let mut detected: Option<DetectedProvider> = None;
    let mut model_roles: Vec<ModelRole> = Vec::new();
    let mut credential: Option<CredentialPresence> = None;
    let mut winning_layer: Option<String> = None;
    let mut unknown_fields: Vec<String> = Vec::new();
    let mut winning_precedence: Option<u8> = None;

    let all_surfaces = adapter.config_surfaces();
    let mut surfaces: Vec<&ConfigSurface> = all_surfaces
        .iter()
        .filter(|s| {
            writable_surface_kinds(s.kind)
                && !matches!(
                    s.ownership,
                    crate::adapter::SurfaceOwnership::ExternalSecretStore
                )
        })
        .collect();
    surfaces.sort_by_key(|s| s.precedence);

    for surface in &surfaces {
        let path = crate::paths::join_surface_path(instance.config_root.as_path(), &surface.id);
        let Some(value) = load_surface_value(&path, surface.kind)? else {
            continue;
        };
        if !matches!(value, Value::Object(_)) {
            continue;
        }
        // Cline's flat endpoint and model belong to its openai-compatible
        // provider; under another `apiProvider` they are leftovers.
        let cline_openai_compatible = adapter.provider_shape()
            == Some(ProviderShape::ClineOpenAiCompatible)
            && surface.id == CLINE_PROVIDERS
            && value.get("apiProvider").and_then(Value::as_str) == Some(CLINE_OPENAI_COMPATIBLE);
        let mut surface_has_provider_value = false;
        let match_endpoint = |endpoint: &str| Some(match_endpoint_in(endpoint, providers));
        for sel in &surface.owned_selectors {
            let lower = sel.to_ascii_lowercase();
            let segments: Vec<&str> = sel.split('.').collect();
            let mut current: Option<&Value> = Some(&value);
            for segment in &segments {
                current = current.and_then(|v| v.as_object().and_then(|o| o.get(*segment)));
            }
            let Some(found) = current else {
                continue;
            };
            if lower.contains("base_url") || (cline_openai_compatible && sel == "openAiBaseUrl") {
                if let Value::String(endpoint) = found {
                    surface_has_provider_value = true;
                    if detected.is_none()
                        && let Some(found_provider) = match_endpoint(endpoint)
                    {
                        detected = Some(found_provider);
                    }
                }
            } else if lower.contains("auth_token")
                || lower.contains("api_key")
                || lower.contains("apikey")
            {
                let present = matches!(found, Value::String(s) if !s.trim().is_empty());
                if present && credential.is_none() {
                    credential = Some(CredentialPresence {
                        present: true,
                        source: CredentialSourceKind::ConfigEnvField,
                        selector: sel.clone(),
                    });
                }
            } else if let Some(role) = model_slot_role(adapter, sel)
                .or_else(|| (cline_openai_compatible && sel == "openAiModelId").then_some("model"))
                && let Value::String(role_value) = found
            {
                surface_has_provider_value = true;
                model_roles.push(ModelRole {
                    role: role.to_owned(),
                    selector: sel.clone(),
                    value: role_value.clone(),
                    surface: surface.id.clone(),
                });
                // A provider-switch role also identifies the provider by id.
                if sel.as_str() == "model_provider" && detected.is_none() {
                    let matched = providers
                        .iter()
                        .find(|p| p.id.as_str().eq_ignore_ascii_case(role_value));
                    detected = matched.map(|p| DetectedProvider {
                        id: Some(p.id.to_string()),
                        protocol: Some(p.protocol),
                        endpoint: crate::health::redact_url(&p.base_url),
                    });
                }
            }
            if adapter.provider_shape() == Some(ProviderShape::ZedOpenAiCompatible)
                && sel == "agent"
                && inspect_zed_default_model(
                    &value,
                    &surface.id,
                    providers,
                    &mut model_roles,
                    &mut detected,
                )
            {
                surface_has_provider_value = true;
            }
            // Table-shaped owned selectors carry per-provider entries, found by
            // their endpoint here or one table deeper, where Zed nests its own.
            if let Value::Object(entries) = found {
                let entries = entries.iter().flat_map(|(key, entry)| {
                    std::iter::once((key.as_str(), entry)).chain(
                        entry
                            .as_object()
                            .into_iter()
                            .flatten()
                            .map(|(key, nested)| (key.as_str(), nested)),
                    )
                });
                for (entry_key, entry) in entries {
                    let Some(endpoint) = entry_endpoint(entry) else {
                        continue;
                    };
                    surface_has_provider_value = true;
                    if detected.is_none() {
                        detected = match_endpoint(endpoint).map(|mut found| {
                            if found.id.is_none() {
                                found.id = Some(entry_key.to_owned());
                            }
                            found
                        });
                    }
                }
            }
        }
        // Provider-shaped keys the adapter does NOT own; read-only
        // observation, unowned tables count via provider-ish children.
        if let Value::Object(root) = &value {
            let providerish = |name: &str| -> bool {
                let lower = name.to_ascii_lowercase();
                lower.contains("model")
                    || lower.contains("provider")
                    || lower.contains("base_url")
                    || lower.contains("apikey")
            };
            for (key, value) in root {
                if surface
                    .owned_selectors
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(key) || crate::template::extends_by_dot(key, s))
                {
                    continue;
                }
                if providerish(key) && !matches!(value, Value::Null) {
                    unknown_fields.push(format!("{}#{}", surface.id, key));
                } else if let Value::Object(children) = value {
                    for (child, child_value) in children {
                        if providerish(child) && !matches!(child_value, Value::Null) {
                            unknown_fields.push(format!("{}#{}.{}", surface.id, key, child));
                        }
                    }
                }
            }
        }
        if surface_has_provider_value && winning_precedence.is_none_or(|p| surface.precedence >= p)
        {
            winning_precedence = Some(surface.precedence);
            winning_layer = Some(surface.id.clone());
        }
    }

    let compatibility = match (&detected, &model_roles) {
        (None, roles) if roles.is_empty() => CompatVerdict::NothingDetected,
        (Some(found), _) => {
            let matched = providers
                .iter()
                .find(|p| Some(p.id.to_string()) == found.id);
            match matched {
                Some(provider) => {
                    let outcome = render_provider_with_surfaces(
                        provider,
                        None,
                        adapter,
                        instance,
                        &all_surfaces,
                    );
                    match outcome {
                        RenderOutcome::Supported(_) => CompatVerdict::Compatible,
                        RenderOutcome::Unsupported(reason) => CompatVerdict::Incompatible {
                            reason: reason.reason,
                        },
                    }
                }
                None => match declared_support_reason(adapter) {
                    Some(reason) => CompatVerdict::Incompatible { reason },
                    None => CompatVerdict::Compatible,
                },
            }
        }
        (None, _) => CompatVerdict::NothingDetected,
    };

    Ok(EffectiveProviderReport {
        instance_id: instance.id.to_string(),
        detected_provider: detected,
        model_roles,
        credential,
        winning_layer,
        unknown_fields,
        compatibility,
    })
}

/// One lifecycle change to apply to an instance's provider configuration.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderChange<'a> {
    /// Add or update a provider's entries (endpoint/model defaults).
    AddOrUpdate {
        /// Provider definition to render in.
        provider: &'a ProviderDefinition,
    },
    /// Switch the default model (and provider-derived role slots).
    SwitchDefaultModel {
        /// Provider whose catalog the model must belong to.
        provider: &'a ProviderDefinition,
        /// Model id or alias to make the default.
        model: &'a str,
    },
    /// Write the provider's model list into its entry: each model the
    /// provider has not retired, by name, token limits and modalities.
    /// Nothing is removed.
    SyncModelList {
        /// Provider whose models to list; its entry must already be there.
        provider: &'a ProviderDefinition,
    },
    /// Remove a provider's owned entries only.
    RemoveProvider {
        /// Provider to remove.
        provider_id: &'a ProviderId,
        /// Optional provider to reassign dangling defaults to.
        reassign_to: Option<&'a ProviderDefinition>,
    },
}

/// Options for a lifecycle commit.
#[derive(Debug, Clone, Default)]
pub struct ProviderChangeOptions {
    /// Journal root for crash-journal recovery; `None` commits without one.
    pub journal_root: Option<PathBuf>,
}

/// Redacted preview of one lifecycle change (PRV-08 preview).
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderChangePreview {
    /// Surface that would change.
    pub surface_id: String,
    /// File that would change.
    pub path: PathBuf,
    /// Redacted edit descriptions (`selector: old -> new`, then what the
    /// change keeps); secrets never appear; auth fields are presence-only.
    pub edits: Vec<String>,
    /// Leaves whose values `edits` hides.
    pub redacted_fields: Vec<String>,
    /// Warnings (dangling references, unsupported notes).
    pub warnings: Vec<String>,
    /// Whether the harness can express the change and its declared support
    /// permits the write.
    pub supported: bool,
    /// Reason when unsupported.
    pub unsupported_reason: Option<String>,
    /// Backups the change reads to put values back; a change that only
    /// writes takes its backups at the commit, so it plans none.
    pub backups: Vec<crate::operation::BackupPlan>,
    /// Extra whole files the change would write or remove.
    pub extra_files: Vec<PathBuf>,
}

/// Outcome of a committed lifecycle change.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderChangeOutcome {
    /// Edits applied (redacted descriptions).
    pub applied: Vec<String>,
    /// Path of the file that changed.
    pub path: PathBuf,
    /// Warnings from the commit.
    pub warnings: Vec<String>,
    /// Backups the commit took before it wrote.
    pub backups: Vec<crate::operation::BackupRecord>,
    /// Extra whole files the commit wrote or removed.
    pub extra_paths: Vec<PathBuf>,
}

/// The surface a change targets, resolved from the render strategy. Declared
/// support that permits no write is refused before any surface is considered.
fn target_surface(
    surfaces: &[ConfigSurface],
    adapter: &dyn Adapter,
) -> Result<(ConfigSurface, RenderStrategy)> {
    if let Some(reason) = declared_support_reason(adapter) {
        return Err(CoreError::UnsupportedOperation {
            harness: adapter.id().to_string(),
            operation: CONFIGURE_PROVIDER.to_owned(),
            reason,
        });
    }
    first_renderable_surface(surfaces, adapter)
        .map(|(surface, strategy)| (surface.clone(), strategy))
        .ok_or_else(|| CoreError::UnsupportedOperation {
            harness: adapter.id().to_string(),
            operation: "provider_lifecycle".to_owned(),
            reason: no_strategy_reason(surfaces),
        })
}

/// Selector names that carry provider secrets. Field semantics decide
/// redaction; the `sk-` value shape is only a backstop.
fn is_secret_selector(selector: &str) -> bool {
    let lower = selector.to_ascii_lowercase();
    [
        "api_key", "apikey", "api-key", "secret", "token", "password", "passwd", "auth", "bearer",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
}

/// Whether showing `value` under `selector` gives a secret away: the name
/// says so, the `sk-` shape does, or a container may nest one.
fn is_redacted(selector: &str, value: &Value) -> bool {
    is_secret_selector(selector)
        || value.is_object()
        || value.is_array()
        || value.as_str().is_some_and(|s| s.contains("sk-"))
}

/// Secret-bearing fields display set-ness and length only, never the value.
fn secret_display(value: &Value) -> String {
    match value {
        Value::String(s) => format!("[REDACTED len={}]", s.chars().count()),
        _ => "[REDACTED]".to_owned(),
    }
}

/// A field as a diff line shows it, and whether any of it stayed hidden.
fn describe_field(selector: &str, value: Option<&Value>) -> (String, bool) {
    let is_url = selector.to_ascii_lowercase().contains("url");
    match value {
        Some(v) if is_redacted(selector, v) => (secret_display(v), true),
        Some(Value::String(s)) if is_url => {
            let shown = crate::health::redact_url(s);
            let hidden = shown != *s;
            (shown, hidden)
        }
        Some(Value::String(s)) => (s.clone(), false),
        Some(v) => (v.to_string(), false),
        None => ("(absent)".to_owned(), false),
    }
}

/// Whether `value` is a string a diff line would print under `selector` as it stands.
fn shown_as_written(selector: &str, value: &Value) -> bool {
    let (shown, hidden) = describe_field(selector, Some(value));
    !hidden && value.as_str() == Some(shown.as_str())
}

fn value_at<'a>(root: &'a Value, selector: &str) -> Option<&'a Value> {
    let mut current = root;
    for segment in selector.split('.') {
        current = current.as_object()?.get(segment)?;
    }
    Some(current)
}

/// Every key and string value under `value`, so a model slug listed in a
/// provider entry can be recognized without the provider's definition.
fn collect_strings(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                out.extend(collect_strings(item));
            }
        }
        Value::Object(map) => {
            for (key, child) in map {
                out.push(key.clone());
                out.extend(collect_strings(child));
            }
        }
        _ => {}
    }
    out
}
/// The keys of `map` that `kept` accepts, as a `keeps` line shows them.
fn kept_keys(map: Option<&serde_json::Map<String, Value>>, kept: impl Fn(&str) -> bool) -> String {
    kept_names(
        map.into_iter()
            .flat_map(|map| map.keys())
            .map(String::as_str),
        kept,
    )
}

/// Existing item keys a written item keeps: unwritten top-level keys, and
/// unwritten subkeys of objects on both sides, named `key.subkey`.
fn kept_item_keys(
    written: &serde_json::Map<String, Value>,
    existing: &serde_json::Map<String, Value>,
) -> Vec<String> {
    existing
        .iter()
        .flat_map(|(key, existing_value)| {
            let kept_object = match (written.get(key), existing_value) {
                (None, _) => return vec![key.clone()],
                (Some(Value::Object(written_leaf)), Value::Object(existing_leaf)) => existing_leaf
                    .keys()
                    .filter(move |subkey| !written_leaf.contains_key(*subkey)),
                _ => return Vec::new(),
            };
            kept_object
                .map(|subkey| format!("{key}.{subkey}"))
                .collect()
        })
        .collect()
}

/// `names` that `kept` accepts, joined for a `keeps` line; `(none)` without one.
fn kept_names<'a>(names: impl IntoIterator<Item = &'a str>, kept: impl Fn(&str) -> bool) -> String {
    let names: Vec<&str> = names.into_iter().filter(|name| kept(name)).collect();
    if names.is_empty() {
        "(none)".to_owned()
    } else {
        names.join(", ")
    }
}

fn addressed_paths(op: &EngineOperation) -> Vec<String> {
    let Selector::Key(target) = op.selector() else {
        return Vec::new();
    };
    let mut paths = vec![target.clone()];
    if let EditOperation::Merge { value, .. } = &op.kind
        && let Some(leaves) = value.as_object()
    {
        paths.extend(leaves.keys().map(|key| format!("{target}.{key}")));
    }
    paths
}

#[derive(Debug, Default)]
struct EditLines {
    lines: Vec<String>,
    redacted: Vec<String>,
}

impl EditLines {
    fn changed(&mut self, selector: &str, old: Option<&Value>, new: &Value) {
        let (old, old_hidden) = describe_field(selector, old);
        let (new, new_hidden) = describe_field(selector, Some(new));
        if old_hidden || new_hidden {
            self.redacted.push(selector.to_owned());
        }
        self.lines.push(format!("{selector}: {old} -> {new}"));
    }

    /// `changed` for a list of the harness's own words, which as an array it would
    /// hide. A list on disk shows only as strings, each shown as it stands.
    fn changed_words(&mut self, selector: &str, old: Option<&Value>, new: &[String]) {
        let new = Value::Array(new.iter().map(|word| Value::String(word.clone())).collect());
        if is_secret_selector(selector) {
            return self.changed(selector, old, &new);
        }
        let (was, hidden) = match old {
            None => ("(absent)".to_owned(), false),
            Some(value @ Value::Array(words)) => (
                value.to_string(),
                !words.iter().all(|word| shown_as_written(selector, word)),
            ),
            Some(value) => describe_field(selector, Some(value)),
        };
        if hidden {
            self.changed(selector, old, &new);
        } else {
            self.lines.push(format!("{selector}: {was} -> {new}"));
        }
    }

    fn removed(&mut self, selector: &str, old: Option<&Value>) {
        let (old, hidden) = describe_field(selector, old);
        if hidden {
            self.redacted.push(selector.to_owned());
        }
        self.lines.push(format!("{selector}: {old} -> (removed)"));
    }

    fn kept(&mut self, selector: &str, value: &Value) {
        let (shown, hidden) = describe_field(selector, Some(value));
        if hidden {
            self.redacted.push(selector.to_owned());
        }
        self.lines.push(format!("{selector}: keeps {shown}"));
    }

    /// A merge into the entry at `selector`: one line per leaf, then the
    /// entry's keys that nothing in `addressed` touches.
    fn merged(
        &mut self,
        selector: &str,
        leaves: &serde_json::Map<String, Value>,
        current: &Value,
        addressed: &[String],
    ) {
        for (key, value) in leaves {
            let leaf = format!("{selector}.{key}");
            self.changed(&leaf, value_at(current, &leaf), value);
        }
        let keeps = kept_keys(
            value_at(current, selector).and_then(Value::as_object),
            |key| {
                !addressed
                    .iter()
                    .any(|path| path == &format!("{selector}.{key}"))
            },
        );
        self.lines.push(format!("{selector}: keeps {keeps}"));
    }

    /// An identity item upserted into the array at `selector`: named by its identity
    /// and the keys written into it, never by a value from the file; then the keys that stay.
    fn upserted(
        &mut self,
        selector: &str,
        written: &serde_json::Map<String, Value>,
        identity_key: &str,
        existing: Option<&serde_json::Map<String, Value>>,
    ) {
        let Some(identity) = written.get(identity_key) else {
            return;
        };
        let (identity, hidden) = describe_field(identity_key, Some(identity));
        if hidden {
            self.redacted.push(format!("{selector}.{identity_key}"));
        }
        let slot = format!("{selector}[{identity_key}={identity}]");
        let was = if existing.is_some() {
            "(present)"
        } else {
            "(absent)"
        };
        self.lines.push(format!(
            "{slot}: {was} -> {}",
            kept_keys(Some(written), |_| true)
        ));
        let kept: Vec<String> = existing.map_or_else(Vec::new, |existing_map| {
            kept_item_keys(written, existing_map)
        });
        self.lines.push(format!(
            "{slot}: keeps {}",
            kept_names(kept.iter().map(String::as_str), |_| true)
        ));
    }

    /// The identities in the array at `selector` that `kept` accepts.
    fn kept_items(
        &mut self,
        selector: &str,
        identity_key: &str,
        items: &[Value],
        kept: impl Fn(&str) -> bool,
    ) {
        let identities = items
            .iter()
            .filter_map(|item| item.get(identity_key).and_then(Value::as_str));
        self.lines.push(format!(
            "{selector}: keeps {}",
            kept_names(identities, kept)
        ));
    }
}

struct ChangePlan {
    ops: Vec<EngineOperation>,
    diff: EditLines,
    warnings: Vec<String>,
    kind: DocumentKind,
    surface: ConfigSurface,
    extra_writes: Vec<ExtraWrite>,
    extra_removes: Vec<String>,
}

/// A whole file written beside the surface in the same transaction.
struct ExtraWrite {
    relative_path: String,
    content: Vec<u8>,
    kind: DocumentKind,
    record_selector: Option<String>,
}

/// The selectors an env-key render writes a model to: the `model` slot when
/// the surface owns it, then one per selector declared for a model role.
fn env_model_slots(adapter: &dyn Adapter, model_owned: bool) -> impl Iterator<Item = &'static str> {
    model_owned.then_some("model").into_iter().chain(
        adapter
            .model_role_selectors()
            .iter()
            .map(|(_, selector)| *selector),
    )
}

/// Build the operations for a change; `removed_models` (the removed provider's
/// declared ids) let a slug default match the removed provider by model.
#[expect(
    clippy::excessive_nesting,
    reason = "per-strategy lifecycle planning branches"
)]
#[expect(clippy::too_many_lines, reason = "strategy table is deliberate")]
fn plan_change_with_removed_models(
    instance: &Instance,
    adapter: &dyn Adapter,
    change: &ProviderChange<'_>,
    surfaces: &[ConfigSurface],
    removed_models: &[String],
) -> Result<ChangePlan> {
    let (surface, strategy) = target_surface(surfaces, adapter)?;
    let owned_keys = surface.owned_selectors.clone();
    let owned = |needle: &str| {
        surface
            .owned_selectors
            .iter()
            .any(|s| s.eq_ignore_ascii_case(needle))
    };
    let path = crate::paths::join_surface_path(instance.config_root.as_path(), &surface.id);
    let current =
        load_surface_value(&path, surface.kind)?.unwrap_or(Value::Object(serde_json::Map::new()));
    let mut ops: Vec<EngineOperation> = Vec::new();
    let mut diff = EditLines::default();
    let mut warnings: Vec<String> = Vec::new();
    let mut extra_writes: Vec<ExtraWrite> = Vec::new();
    let mut extra_removes: Vec<String> = Vec::new();

    let record = |ops: &mut Vec<EngineOperation>,
                  diff: &mut EditLines,
                  selector: &str,
                  value: Value,
                  owned_keys: &[String]| {
        diff.changed(selector, value_at(&current, selector), &value);
        ops.push(set_op(selector, value, owned_keys.to_vec()));
    };
    let list_kept_roles = |ops: &[EngineOperation], diff: &mut EditLines| {
        let addressed: Vec<String> = ops.iter().flat_map(addressed_paths).collect();
        for (_, selector) in adapter.model_role_selectors() {
            if let Some(value) = value_at(&current, selector)
                && value.is_string()
                && !addressed.iter().any(|path| path == selector)
            {
                diff.kept(selector, value);
            }
        }
    };

    match change {
        ProviderChange::AddOrUpdate { provider } => {
            let outcome =
                render_provider_with_surfaces(provider, None, adapter, instance, surfaces);
            match outcome {
                RenderOutcome::Supported(render) => {
                    if render.surface_id != surface.id {
                        return Err(CoreError::Validation {
                            field: "surface".to_owned(),
                            reason: format!(
                                "render targeted `{}`, lifecycle targets `{}`",
                                render.surface_id, surface.id
                            ),
                        });
                    }
                    let addressed: Vec<String> =
                        render.operations.iter().flat_map(addressed_paths).collect();
                    for op in &render.operations {
                        match &op.kind {
                            EditOperation::Set {
                                selector: Selector::Key(key),
                                value,
                            } => diff.changed(key, value_at(&current, key), value),
                            EditOperation::Merge {
                                selector: Selector::Key(key),
                                value,
                            } => {
                                if strategy == RenderStrategy::ZedOpenAiCompatible {
                                    ensure_object_path(&current, key, &surface.id)?;
                                }
                                let Some(leaves) = value.as_object() else {
                                    continue;
                                };
                                diff.merged(key, leaves, &current, &addressed);
                            }
                            // Only what the lines describe reaches the file.
                            _ => continue,
                        }
                        ops.push(op.clone());
                    }
                    ops.extend(merged_items(
                        &render.operations,
                        &current,
                        &surface.id,
                        &mut diff,
                    )?);
                    for file in &render.extra_files {
                        diff.lines.push(catalog_written_line(
                            &file.relative_path,
                            provider.id.as_str(),
                            codex_catalog_model_count(provider),
                        ));
                        extra_writes.push(ExtraWrite {
                            relative_path: file.relative_path.clone(),
                            content: file.content.clone(),
                            kind: file.kind,
                            record_selector: Some("model_catalog_json".to_owned()),
                        });
                    }
                    warnings.extend(render.warnings);
                }
                RenderOutcome::Unsupported(reason) => {
                    return Err(CoreError::UnsupportedOperation {
                        harness: reason.harness,
                        operation: "add_or_update_provider".to_owned(),
                        reason: reason.reason,
                    });
                }
            }
        }
        ProviderChange::SwitchDefaultModel { provider, model } => {
            let found = provider
                .model_list
                .iter()
                .find(|m| m.id == *model || m.alias.as_deref() == Some(model));
            let Some(model_entry) = found else {
                return Err(CoreError::Validation {
                    field: "model".to_owned(),
                    reason: format!(
                        "model `{model}` not found in provider `{}` catalog",
                        provider.id
                    ),
                });
            };
            if matches!(model_entry.status, crate::provider::ModelStatus::Retired) {
                return Err(CoreError::Validation {
                    field: "model".to_owned(),
                    reason: format!("model `{model}` is retired; refusing to make it the default"),
                });
            }
            if strategy == RenderStrategy::ZedOpenAiCompatible {
                if !owned("agent") && !owned("agent.default_model") {
                    return Err(CoreError::UnsupportedOperation {
                        harness: adapter.id().to_string(),
                        operation: "switch_default_model".to_owned(),
                        reason: "harness owns no `agent` selector".to_owned(),
                    });
                }
                ensure_object_path(&current, "agent.default_model", &surface.id)?;
                push_zed_default_model(
                    provider.id.as_str(),
                    &model_entry.id,
                    &current,
                    owned_keys,
                    &mut ops,
                    &mut diff,
                );
            } else {
                let model_selector = match strategy {
                    RenderStrategy::ProvidersTable => "default_model",
                    RenderStrategy::ClineOpenAiCompatible => "openAiModelId",
                    _ => "model",
                };
                if !owned(model_selector) {
                    return Err(CoreError::UnsupportedOperation {
                        harness: adapter.id().to_string(),
                        operation: "switch_default_model".to_owned(),
                        reason: format!("harness owns no `{model_selector}` selector"),
                    });
                }
                let value = match strategy {
                    RenderStrategy::ProviderMap => {
                        Value::String(match map_model(provider, "model id", &model_entry.id) {
                            Ok(model) => model,
                            Err(reason) => {
                                return Err(map_refused(adapter, "switch_default_model", reason));
                            }
                        })
                    }
                    _ => Value::String(model_entry.id.clone()),
                };
                record(&mut ops, &mut diff, model_selector, value, &owned_keys);
            }
        }
        ProviderChange::SyncModelList { provider } => {
            let refused = |reason: &str| CoreError::UnsupportedOperation {
                harness: adapter.id().to_string(),
                operation: "sync_model_list".to_owned(),
                reason: reason.to_owned(),
            };
            let mut codex_synced = false;
            if strategy == RenderStrategy::ModelProvidersTable
                && adapter.provider_shape() == Some(ProviderShape::CodexModelProviders)
            {
                if let Some(reason) = entry_id_flaw(provider.id.as_str()) {
                    return Err(CoreError::Validation {
                        field: "provider".to_owned(),
                        reason,
                    });
                }
                let entry_selector = format!("model_providers.{}", provider.id);
                match value_at(&current, &entry_selector) {
                    Some(Value::Object(_)) => {}
                    Some(_) => return Err(not_an_object(&entry_selector, &surface.id)),
                    None => {
                        return Err(CoreError::Validation {
                            field: "provider".to_owned(),
                            reason: format!(
                                "`{entry_selector}` is absent from `{}`; apply the provider first",
                                surface.id
                            ),
                        });
                    }
                }
                let mut build_warnings: Vec<String> = Vec::new();
                let content = match codex_model_catalog(provider, &mut build_warnings) {
                    Ok(Some(content)) => content,
                    Ok(None) => {
                        return Err(CoreError::Validation {
                            field: "model_list".to_owned(),
                            reason: format!(
                                "provider `{}` lists no model that is not retired",
                                provider.id
                            ),
                        });
                    }
                    Err(reason) => {
                        return Err(CoreError::Validation {
                            field: "model_list".to_owned(),
                            reason,
                        });
                    }
                };
                warnings.extend(build_warnings);
                let desired = Value::String(CODEX_MODEL_CATALOG_FILE.to_owned());
                if value_at(&current, "model_catalog_json") != Some(&desired) {
                    if !owned("model_catalog_json") {
                        return Err(refused("harness owns no `model_catalog_json` selector"));
                    }
                    diff.changed(
                        "model_catalog_json",
                        value_at(&current, "model_catalog_json"),
                        &desired,
                    );
                    ops.push(set_op("model_catalog_json", desired, owned_keys.clone()));
                }
                diff.lines.push(catalog_written_line(
                    CODEX_MODEL_CATALOG_FILE,
                    provider.id.as_str(),
                    codex_catalog_model_count(provider),
                ));
                extra_writes.push(ExtraWrite {
                    relative_path: CODEX_MODEL_CATALOG_FILE.to_owned(),
                    content,
                    kind: DocumentKind::Json,
                    record_selector: Some("model_catalog_json".to_owned()),
                });
                codex_synced = true;
            }
            if !codex_synced {
                if strategy != RenderStrategy::ProviderMap {
                    return Err(refused(
                        "a model list goes under `provider.<id>.models`; \
                     the harness reads another provider shape",
                    ));
                }
                if let Some(reason) = entry_id_flaw(provider.id.as_str()) {
                    return Err(CoreError::Validation {
                        field: "provider".to_owned(),
                        reason,
                    });
                }
                if !adapter.documents_provider_models() {
                    return Err(refused(
                        "harness documents no `models` map under a provider entry",
                    ));
                }
                if surface.kind == DocumentKind::Toml {
                    return Err(refused(
                        "the toml writer splits a key on dots, which a model id may hold; \
                     the model list is written to json and yaml documents only",
                    ));
                }
                // A model's id is a key and its name a value in the file's text.
                for model in provider
                    .model_list
                    .iter()
                    .filter(|model| model.status != crate::provider::ModelStatus::Retired)
                {
                    if harness_substitution(&model.id) {
                        return Err(refused(&substituted_part_reason(provider, "model id")));
                    }
                    if model
                        .display_name
                        .as_deref()
                        .is_some_and(harness_substitution)
                    {
                        return Err(refused(&substituted_part_reason(
                            provider,
                            "model display name",
                        )));
                    }
                }
                ops.push(plan_model_list(
                    provider,
                    &surface,
                    &current,
                    &owned_keys,
                    &mut diff,
                )?);
            }
        }
        ProviderChange::RemoveProvider {
            provider_id,
            reassign_to,
        } => {
            // As in the render: a dotted id, once the selector is split, reaches
            // a key inside another provider's entry.
            if matches!(
                strategy,
                RenderStrategy::ModelProvidersTable
                    | RenderStrategy::ProvidersTable
                    | RenderStrategy::ProviderMap
            ) && let Some(reason) = entry_id_flaw(provider_id.as_str())
            {
                return Err(CoreError::Validation {
                    field: "provider".to_owned(),
                    reason,
                });
            }
            let entry_selector = match strategy {
                RenderStrategy::ModelProvidersTable => {
                    format!("model_providers.{provider_id}")
                }
                RenderStrategy::ProvidersTable => format!("providers.{provider_id}"),
                RenderStrategy::ProviderMap => format!("provider.{provider_id}"),
                RenderStrategy::ZedOpenAiCompatible => {
                    // The same ids the render writes: another would address a
                    // key inside some other entry once the selector is split.
                    if zed_api_key_var(provider_id.as_str()).is_none() {
                        return Err(CoreError::Validation {
                            field: "provider".to_owned(),
                            reason: format!(
                                "provider id `{provider_id}` cannot be a zed entry: zed names the key variable after the id in upper snake case, which needs lowercase letters, digits, `-` and `_`"
                            ),
                        });
                    }
                    format!("language_models.openai_compatible.{provider_id}")
                }
                RenderStrategy::ProviderOptions => {
                    // Single-provider shape: removal clears provider/options,
                    // valid only when they point at the removed provider.
                    let matches_removed = value_at(&current, "provider")
                        .and_then(Value::as_str)
                        .is_some_and(|v| v == provider_id.as_str());
                    if !matches_removed {
                        return Err(CoreError::Validation {
                            field: "provider".to_owned(),
                            reason: format!(
                                "single-provider surface is not set to `{provider_id}`; nothing owned by it to remove"
                            ),
                        });
                    }
                    "provider".to_owned()
                }
                RenderStrategy::EnvKeys => {
                    // No entry to name: what goes is read from the write record below.
                    String::new()
                }
                RenderStrategy::ClineOpenAiCompatible => {
                    // One flat provider: no entry carries its id.
                    String::new()
                }
            };
            let mut dangling: Vec<String> = Vec::new();

            if strategy == RenderStrategy::EnvKeys {
                // No entry carries the provider's id: the endpoint and a model pin go
                // only where the write record names the removed provider as their writer.
                let (record, _) = crate::provider_writes::load(instance)?;
                let mut take = |selector: &str| {
                    let Some(value) = value_at(&current, selector) else {
                        return;
                    };
                    let by_removed = record.writes.iter().any(|write| {
                        write.surface == surface.id
                            && write.selector == selector
                            && write.identity().is_none()
                            && write.provider.eq_ignore_ascii_case(provider_id.as_str())
                    });
                    if !by_removed {
                        return;
                    }
                    diff.removed(selector, Some(value));
                    // The file is read again at the commit: a value that changed
                    // since refuses the removal, and the refusal prints no value.
                    ops.push(
                        remove_op(selector, owned_keys.clone())
                            .with_expected_old(Some(value.clone()))
                            .with_redaction_policy(RedactionPolicy::RedactValue),
                    );
                };
                let endpoints = surface
                    .owned_selectors
                    .iter()
                    .filter(|selector| selector.to_ascii_lowercase().contains("base_url"));
                for selector in endpoints {
                    take(selector);
                }
                for selector in env_model_slots(adapter, owned("model")) {
                    take(selector);
                }
                if ops.is_empty() {
                    return Err(CoreError::UnsupportedOperation {
                        harness: adapter.id().to_string(),
                        operation: "remove_provider".to_owned(),
                        reason: format!(
                            "provider `{provider_id}` wrote nothing recorded on `{}` that is still there to remove",
                            surface.id
                        ),
                    });
                }
            } else if strategy == RenderStrategy::ClineOpenAiCompatible {
                remove_cline_provider(&current, &surface.id, &owned_keys, &mut ops, &mut diff)?;
            } else if strategy == RenderStrategy::ProviderOptions {
                diff.removed("provider", value_at(&current, "provider"));
                ops.push(remove_op("provider", owned_keys.clone()));
                if owned("options") {
                    diff.removed("options", value_at(&current, "options"));
                    ops.push(remove_op("options", owned_keys));
                }
            } else {
                if value_at(&current, &entry_selector).is_some() {
                    diff.lines.push(format!("{entry_selector}: (removed)"));
                    ops.push(remove_op(&entry_selector, owned_keys.clone()));
                }
                // Dangling-default detection on the remaining references.
                let default_provider_selectors: &[&str] = match strategy {
                    RenderStrategy::ModelProvidersTable => &["model_provider"],
                    RenderStrategy::ProvidersTable => &["default_model"],
                    RenderStrategy::ProviderMap => &["model"],
                    _ => &[],
                };
                // Kimi's default_model is a model slug, not a provider id: it references
                // the removed provider by write record, entry strings, or declared models.
                let removed_default_writer = strategy == RenderStrategy::ProvidersTable
                    && crate::provider_writes::load(instance).is_ok_and(|(record, _)| {
                        record.writes.iter().any(|write| {
                            write.surface == surface.id
                                && write.selector == "default_model"
                                && write.provider.eq_ignore_ascii_case(provider_id.as_str())
                        })
                    });
                let entry_strings: Vec<String> = value_at(&current, &entry_selector)
                    .map(collect_strings)
                    .unwrap_or_default();
                for selector in default_provider_selectors {
                    if !owned(selector) {
                        continue;
                    }
                    let value = value_at(&current, selector);
                    let references_removed = value.and_then(Value::as_str).is_some_and(|v| {
                        v == provider_id.as_str()
                            || v.starts_with(&format!("{}/", provider_id.as_str()))
                            || (strategy == RenderStrategy::ProvidersTable
                                && (removed_default_writer
                                    || entry_strings.iter().any(|s| s == v)
                                    || removed_models.iter().any(|m| m == v)))
                    });
                    if references_removed {
                        match reassign_to {
                            Some(next) => {
                                let new_value = match strategy {
                                    RenderStrategy::ProviderMap => {
                                        let Some(model) = next
                                            .defaults
                                            .default_model
                                            .as_deref()
                                            .filter(|m| !m.trim().is_empty())
                                        else {
                                            return Err(CoreError::Validation {
                                                field: "reassign_to".to_owned(),
                                                reason: format!(
                                                    "reassignment provider `{}` declares no default model for `model`",
                                                    next.id
                                                ),
                                            });
                                        };
                                        Value::String(
                                            match map_model(next, "default model", model) {
                                                Ok(model) => model,
                                                Err(reason) => {
                                                    return Err(map_refused(
                                                        adapter,
                                                        "remove_provider",
                                                        reason,
                                                    ));
                                                }
                                            },
                                        )
                                    }
                                    RenderStrategy::ProvidersTable => {
                                        let Some(model) = next
                                            .defaults
                                            .default_model
                                            .as_deref()
                                            .filter(|m| !m.trim().is_empty())
                                        else {
                                            return Err(CoreError::Validation {
                                                field: "reassign_to".to_owned(),
                                                reason: format!(
                                                    "reassignment provider `{}` declares no default model for `default_model`",
                                                    next.id
                                                ),
                                            });
                                        };
                                        Value::String(model.to_owned())
                                    }
                                    _ => Value::String(next.id.to_string()),
                                };
                                diff.changed(selector, value, &new_value);
                                ops.push(set_op(selector, new_value, owned_keys.clone()));
                            }
                            None => {
                                dangling.push(format!(
                                    "{selector}={}",
                                    describe_field(selector, value).0
                                ));
                            }
                        }
                    }
                }
                // Codex selects by provider id and model slug together: a
                // hand-on moves both, or `model` dangles on the old provider.
                if strategy == RenderStrategy::ModelProvidersTable
                    && owned("model")
                    && value_at(&current, "model_provider").and_then(Value::as_str)
                        == Some(provider_id.as_str())
                    && let Some(next) = reassign_to
                    && let Some(model) = next
                        .defaults
                        .default_model
                        .as_deref()
                        .filter(|m| !m.trim().is_empty())
                    && value_at(&current, "model").and_then(Value::as_str) != Some(model)
                {
                    let new_value = Value::String(model.to_owned());
                    diff.changed("model", value_at(&current, "model"), &new_value);
                    ops.push(set_op("model", new_value, owned_keys.clone()));
                }
                if strategy == RenderStrategy::ZedOpenAiCompatible
                    && (owned("agent") || owned("agent.default_model"))
                {
                    let provider_sel = "agent.default_model.provider";
                    let value = value_at(&current, provider_sel);
                    if value.and_then(Value::as_str) == Some(provider_id.as_str()) {
                        match reassign_to {
                            Some(next) => {
                                let Some(model) = next
                                    .defaults
                                    .default_model
                                    .as_deref()
                                    .filter(|m| !m.trim().is_empty())
                                else {
                                    return Err(CoreError::Validation {
                                        field: "reassign_to".to_owned(),
                                        reason: format!(
                                            "reassignment provider `{}` declares no default model for `agent.default_model`",
                                            next.id
                                        ),
                                    });
                                };
                                ensure_object_path(&current, "agent.default_model", &surface.id)?;
                                push_zed_default_model(
                                    next.id.as_str(),
                                    model,
                                    &current,
                                    owned_keys.clone(),
                                    &mut ops,
                                    &mut diff,
                                );
                            }
                            None => {
                                dangling.push(format!(
                                    "{provider_sel}={}",
                                    describe_field(provider_sel, value).0
                                ));
                            }
                        }
                    }
                }
                if !dangling.is_empty() {
                    return Err(CoreError::Validation {
                        field: "remove_provider".to_owned(),
                        reason: format!(
                            "dangling default references after removing `{provider_id}`: {}; pass a reassignment or clear the defaults",
                            dangling.join(", ")
                        ),
                    });
                }
                if strategy == RenderStrategy::ModelProvidersTable
                    && adapter.provider_shape() == Some(ProviderShape::CodexModelProviders)
                {
                    let selected_removed = value_at(&current, "model_provider")
                        .and_then(Value::as_str)
                        .is_some_and(|value| value == provider_id.as_str());
                    let pointer = value_at(&current, "model_catalog_json");
                    let pointer_ours =
                        pointer_names_catalog(pointer, instance.config_root.as_path());
                    let (record, _) = crate::provider_writes::load(instance)?;
                    let pointer_write = record.writes.iter().find(|write| {
                        write.surface == surface.id && write.selector == "model_catalog_json"
                    });
                    let by_removed = pointer_write.is_some_and(|write| {
                        write.provider.eq_ignore_ascii_case(provider_id.as_str())
                    });
                    let file_fact = pointer_write.and_then(|write| write.file.clone());
                    let mut drop_catalog = false;
                    if selected_removed {
                        if let Some(next) = reassign_to {
                            let mut build_warnings: Vec<String> = Vec::new();
                            match codex_model_catalog(next, &mut build_warnings) {
                                Ok(Some(content)) => {
                                    warnings.extend(build_warnings);
                                    let desired =
                                        Value::String(CODEX_MODEL_CATALOG_FILE.to_owned());
                                    if pointer != Some(&desired) && owned("model_catalog_json") {
                                        diff.changed("model_catalog_json", pointer, &desired);
                                        ops.push(set_op(
                                            "model_catalog_json",
                                            desired,
                                            owned_keys.clone(),
                                        ));
                                    }
                                    diff.lines.push(catalog_written_line(
                                        CODEX_MODEL_CATALOG_FILE,
                                        next.id.as_str(),
                                        codex_catalog_model_count(next),
                                    ));
                                    extra_writes.push(ExtraWrite {
                                        relative_path: CODEX_MODEL_CATALOG_FILE.to_owned(),
                                        content,
                                        kind: DocumentKind::Json,
                                        record_selector: Some("model_catalog_json".to_owned()),
                                    });
                                }
                                Ok(None) => {
                                    warnings.extend(build_warnings);
                                    warnings.push(format!(
                                        "provider `{}` lists no model; no catalog written",
                                        next.id
                                    ));
                                    drop_catalog = true;
                                }
                                Err(reason) => {
                                    return Err(CoreError::Validation {
                                        field: "reassign_to".to_owned(),
                                        reason,
                                    });
                                }
                            }
                        }
                    } else if by_removed && pointer_ours {
                        drop_catalog = true;
                    }
                    if drop_catalog
                        && pointer_ours
                        && pointer_write.is_some()
                        && owned("model_catalog_json")
                    {
                        diff.removed("model_catalog_json", pointer);
                        ops.push(remove_op("model_catalog_json", owned_keys.clone()));
                        if let Some(fact) =
                            file_fact.filter(|fact| fact.path == CODEX_MODEL_CATALOG_FILE)
                        {
                            // A backed-up user catalog goes back, not away.
                            match catalog_unwire_action(
                                "model_catalog_json",
                                &fact,
                                pointer_ours,
                                instance.config_root.as_path(),
                            ) {
                                CatalogUnwire::Restore(bytes) => {
                                    diff.lines
                                        .push(format!("{CODEX_MODEL_CATALOG_FILE}: (put back)"));
                                    extra_writes.push(ExtraWrite {
                                        relative_path: CODEX_MODEL_CATALOG_FILE.to_owned(),
                                        content: bytes,
                                        kind: DocumentKind::Json,
                                        record_selector: Some("model_catalog_json".to_owned()),
                                    });
                                }
                                CatalogUnwire::Remove => {
                                    diff.lines
                                        .push(format!("{CODEX_MODEL_CATALOG_FILE}: (removed)"));
                                    extra_removes.push(CODEX_MODEL_CATALOG_FILE.to_owned());
                                }
                                CatalogUnwire::Warn(warning) => warnings.push(warning),
                                CatalogUnwire::Nothing => {}
                            }
                        }
                    }
                }
            }
        }
    }
    if strategy == RenderStrategy::EnvKeys {
        list_kept_roles(&ops, &mut diff);
    }
    // The parsed value cannot show an inline table, so the writer is asked
    // too: a preview then reports a change the commit would refuse.
    if surface.kind == DocumentKind::Toml {
        let (mut doc, _) = load_toml_document(&path)?;
        apply_ops_to_toml(&mut doc, &ops)?;
    }
    Ok(ChangePlan {
        ops,
        diff,
        warnings,
        kind: surface.kind,
        surface,
        extra_writes,
        extra_removes,
    })
}

/// Take the endpoint and model of Cline's openai-compatible provider; `Err` when the file is
/// on another provider or holds neither. The key and `apiProvider` stay, and the lines say so.
fn remove_cline_provider(
    current: &Value,
    surface_id: &str,
    owned_keys: &[String],
    ops: &mut Vec<EngineOperation>,
    diff: &mut EditLines,
) -> Result<()> {
    let on_provider =
        value_at(current, "apiProvider").and_then(Value::as_str) == Some(CLINE_OPENAI_COMPATIBLE);
    if !on_provider {
        return Err(CoreError::Validation {
            field: "provider".to_owned(),
            reason: format!(
                "`apiProvider` on `{surface_id}` is not `{CLINE_OPENAI_COMPATIBLE}`; nothing of an openai-compatible provider to remove"
            ),
        });
    }
    for selector in ["openAiBaseUrl", "openAiModelId"] {
        if let Some(old) = value_at(current, selector) {
            diff.removed(selector, Some(old));
            // The file is read again at the commit: a value that changed
            // since refuses the removal, and the refusal prints no value.
            ops.push(
                remove_op(selector, owned_keys.to_vec())
                    .with_expected_old(Some(old.clone()))
                    .with_redaction_policy(RedactionPolicy::RedactValue),
            );
        }
    }
    if ops.is_empty() {
        return Err(CoreError::Validation {
            field: "provider".to_owned(),
            reason: format!(
                "neither `openAiBaseUrl` nor `openAiModelId` is on `{surface_id}`; nothing of the openai-compatible provider to remove"
            ),
        });
    }
    if let Some(key) = value_at(current, "openAiApiKey") {
        diff.kept("openAiApiKey", key);
    }
    // Cline stays on the provider `apiProvider` names: what it reads without
    // that key is not established, so no removal takes it.
    if let Some(selected) = value_at(current, "apiProvider") {
        diff.kept("apiProvider", selected);
    }
    Ok(())
}

fn not_an_object(path: &str, surface_id: &str) -> CoreError {
    CoreError::Validation {
        field: "models".to_owned(),
        reason: format!("`{path}` on `{surface_id}` is not an object; refusing to replace it"),
    }
}

fn not_an_array(path: &str, surface_id: &str) -> CoreError {
    CoreError::Validation {
        field: "available_models".to_owned(),
        reason: format!("`{path}` on `{surface_id}` is not an array; refusing to replace it"),
    }
}

/// Ensure `path` and its ancestors on `current` are absent or objects before a merge.
fn ensure_object_path(current: &Value, path: &str, surface_id: &str) -> Result<()> {
    let mut node = current;
    let mut walked = String::new();
    for segment in path.split('.') {
        if !walked.is_empty() {
            walked.push('.');
        }
        walked.push_str(segment);
        let Some(next) = node.as_object().and_then(|map| map.get(segment)) else {
            return Ok(());
        };
        if !next.is_object() {
            return Err(CoreError::Validation {
                field: path.to_owned(),
                reason: format!(
                    "`{walked}` on `{surface_id}` is not an object; refusing to replace it"
                ),
            });
        }
        node = next;
    }
    Ok(())
}

/// Append a merge into Zed's `agent.default_model` and record its leaf diff lines.
fn push_zed_default_model(
    provider_id: &str,
    model_id: &str,
    current: &Value,
    owned_keys: Vec<String>,
    ops: &mut Vec<EngineOperation>,
    diff: &mut EditLines,
) {
    let op = merge_op(
        "agent.default_model",
        serde_json::json!({
            "provider": provider_id,
            "model": model_id,
        }),
        owned_keys,
    );
    let addressed = addressed_paths(&op);
    if let EditOperation::Merge { value, .. } = &op.kind
        && let Some(leaves) = value.as_object()
    {
        diff.merged("agent.default_model", leaves, current, &addressed);
    }
    ops.push(op);
}

/// The array, item and identity key an identity-item op carries.
fn identity_item(op: &EngineOperation) -> Option<(&str, &Value, &str)> {
    match &op.kind {
        EditOperation::AppendIdentityItem {
            selector: Selector::Key(target),
            value,
            identity_key,
        } => Some((target.as_str(), value, identity_key.as_str())),
        _ => None,
    }
}

/// The identity items of `render`, each merged onto the item of that identity
/// on disk so an unwritten key stays; one that changed since the read refuses the write.
fn merged_items(
    render: &[EngineOperation],
    current: &Value,
    surface_id: &str,
    diff: &mut EditLines,
) -> Result<Vec<EngineOperation>> {
    let mut ops = Vec::new();
    let mut arrays: Vec<(&str, &str)> = Vec::new();
    for op in render {
        let Some((target, item, identity_key)) = identity_item(op) else {
            continue;
        };
        let items = match value_at(current, target) {
            None => None,
            Some(Value::Array(items)) => Some(items.as_slice()),
            Some(_) => return Err(not_an_array(target, surface_id)),
        };
        let existing = items.and_then(|items| {
            items
                .iter()
                .find(|candidate| candidate.get(identity_key) == item.get(identity_key))
        });
        let Some(written) = item.as_object() else {
            continue;
        };
        let existing_obj = existing.and_then(Value::as_object);
        // Keep a user-selected `reasoning_effort` (e.g. `low` or `none`).
        let keep_effort = existing_obj
            .and_then(|obj| obj.get("reasoning_effort"))
            .is_some_and(|value| !value.is_null());
        let mut effective = written.clone();
        if keep_effort {
            effective.shift_remove("reasoning_effort");
        }
        let mut merged = existing_obj.cloned().unwrap_or_default();
        // Nested objects merge key by key, so unmodelled subkeys stay.
        for (key, value) in &effective {
            match (merged.get_mut(key), value) {
                (Some(Value::Object(existing_leaf)), Value::Object(written_leaf)) => {
                    existing_leaf.extend(written_leaf.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
                _ => {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
        diff.upserted(target, &effective, identity_key, existing_obj);
        if !arrays.iter().any(|(seen, _)| *seen == target) {
            arrays.push((target, identity_key));
        }
        ops.push(
            item_op(target, Value::Object(merged), identity_key, &op.owned_keys)
                .with_expected_old(existing.cloned())
                .with_redaction_policy(RedactionPolicy::RedactValue),
        );
    }
    for (target, identity_key) in arrays {
        let listed: Vec<&str> = render
            .iter()
            .filter_map(identity_item)
            .filter(|(other, _, _)| *other == target)
            .filter_map(|(_, value, key)| value.get(key).and_then(Value::as_str))
            .collect();
        let items = value_at(current, target)
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        diff.kept_items(target, identity_key, items, |identity| {
            !listed.contains(&identity)
        });
    }
    Ok(ops)
}

/// The provider's entry and its `models` map, `None` when it has none. `Err`
/// when the entry is missing (it goes in first) or either is not an object.
fn listed_models<'a>(
    provider: &ProviderDefinition,
    surface: &ConfigSurface,
    current: &'a Value,
) -> Result<(&'a Value, Option<&'a serde_json::Map<String, Value>>)> {
    let entry_path = format!("provider.{}", provider.id);
    let refused = |reason: String| CoreError::Validation {
        field: "provider".to_owned(),
        reason,
    };
    let entry = match value_at(current, &entry_path) {
        Some(entry @ Value::Object(_)) => entry,
        Some(_) => {
            return Err(refused(format!(
                "`{entry_path}` on `{}` is not an object",
                surface.id
            )));
        }
        None => {
            return Err(refused(format!(
                "`{entry_path}` is absent from `{}`; apply the provider first",
                surface.id
            )));
        }
    };
    let models = match entry.get("models") {
        None => None,
        Some(Value::Object(models)) => Some(models),
        Some(_) => return Err(not_an_object(&format!("{entry_path}.models"), &surface.id)),
    };
    Ok((entry, models))
}

/// The `limit` leaves a model declares, minus a zero: the loader refuses
/// one, but a definition built in code never went through it.
fn model_limits(model: &crate::provider::ModelInfo) -> [(&'static str, Option<u64>); 2] {
    let positive = |tokens: Option<u64>| tokens.filter(|tokens| *tokens > 0);
    [
        ("context", positive(model.limits.context_tokens)),
        ("output", positive(model.limits.output_tokens)),
    ]
}

/// The `modalities` lists a model declares: `None` where it declares none.
fn model_modalities(
    model: &crate::provider::ModelInfo,
) -> [(&'static str, Option<&[Modality]>); 2] {
    fn declared(list: &[Modality]) -> Option<&[Modality]> {
        (!list.is_empty()).then_some(list)
    }
    [
        ("input", declared(&model.input_modalities)),
        ("output", declared(&model.output_modalities)),
    ]
}

/// Declared words merged with the base entry's, diffed per leaf.
fn planned_modalities(
    diff: &mut EditLines,
    model_path: &str,
    base: Option<&Value>,
    modalities: [(&'static str, Option<&[Modality]>); 2],
) -> Vec<(&'static str, Option<Vec<String>>)> {
    let base_modalities = base.and_then(|base| base.get("modalities"));
    let mut planned = Vec::new();
    for (leaf, list) in modalities {
        match list {
            Some(declared) => {
                let existing = base_modalities.and_then(|declared| declared.get(leaf));
                let words = merged_words(declared, existing);
                diff.changed_words(&format!("{model_path}.modalities.{leaf}"), existing, &words);
                planned.push((leaf, Some(words)));
            }
            None => planned.push((leaf, None)),
        }
    }
    planned
}

/// Declared words first, then the user's existing string words, each once.
fn merged_words(declared: &[Modality], existing: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for modality in declared {
        let word = modality.to_string();
        if !out.contains(&word) {
            out.push(word);
        }
    }
    if let Some(Value::Array(words)) = existing {
        for word in words.iter().filter_map(Value::as_str) {
            if !out.iter().any(|seen| seen == word) {
                out.push(word.to_owned());
            }
        }
    }
    out
}

/// The object the entry has under `key`, or an empty one to fill.
fn leaf_object(
    current: Option<&Value>,
    path: &str,
    key: &str,
    surface_id: &str,
) -> Result<serde_json::Map<String, Value>> {
    match current.and_then(|entry| entry.get(key)) {
        None => Ok(serde_json::Map::new()),
        Some(Value::Object(object)) => Ok(object.clone()),
        Some(_) => Err(not_an_object(&format!("{path}.{key}"), surface_id)),
    }
}

/// One model's `models` entry: what the file has under `path` plus the name,
/// limits and modalities (opencode.md §1). `Err` names one that is not an object.
fn model_entry(
    path: &str,
    name: Value,
    limits: [(&'static str, Option<u64>); 2],
    modalities: &[(&'static str, Option<Vec<String>>)],
    current: Option<&Value>,
    surface_id: &str,
) -> Result<serde_json::Map<String, Value>> {
    let mut entry = match current {
        None => serde_json::Map::new(),
        Some(Value::Object(entry)) => entry.clone(),
        Some(_) => return Err(not_an_object(path, surface_id)),
    };
    entry.insert("name".to_owned(), name);
    if limits.iter().any(|(_, tokens)| tokens.is_some()) {
        let mut limit = leaf_object(current, path, "limit", surface_id)?;
        for (leaf, tokens) in limits {
            if let Some(tokens) = tokens {
                limit.insert(leaf.to_owned(), Value::from(tokens));
            }
        }
        entry.insert("limit".to_owned(), Value::Object(limit));
    }
    if modalities.iter().any(|(_, list)| list.is_some()) {
        let mut declared = leaf_object(current, path, "modalities", surface_id)?;
        for (leaf, words) in modalities {
            if let Some(words) = words {
                let words = words
                    .iter()
                    .map(|word| Value::String(word.clone()))
                    .collect();
                declared.insert(leaf.to_string(), Value::Array(words));
            }
        }
        entry.insert("modalities".to_owned(), Value::Object(declared));
    }
    Ok(entry)
}

/// A model id is a map key in `models`, so it may hold a dot. The entry as
/// read is the op's expectation: the engine refuses the write once it changed.
fn plan_model_list(
    provider: &ProviderDefinition,
    surface: &ConfigSurface,
    current: &Value,
    owned_keys: &[String],
    diff: &mut EditLines,
) -> Result<EngineOperation> {
    let entry_path = format!("provider.{}", provider.id);
    let models_path = format!("{entry_path}.models");
    let (entry, models) = listed_models(provider, surface, current)?;
    let mut merged = models.cloned().unwrap_or_default();
    let mut written = Vec::new();
    for model in provider
        .model_list
        .iter()
        .filter(|model| model.status != crate::provider::ModelStatus::Retired)
    {
        if model.id.trim().is_empty() || model.id.chars().any(char::is_control) {
            return Err(CoreError::Validation {
                field: "model_list.id".to_owned(),
                reason: format!(
                    "provider `{}` has a model id that is blank or holds a control character",
                    provider.id
                ),
            });
        }
        let model_path = format!("{models_path}.{}", model.id);
        let base = models.and_then(|models| models.get(model.id.as_str()));
        let limits = model_limits(model);
        let wrote_limit = limits.iter().any(|(_, tokens)| tokens.is_some());
        let modalities = model_modalities(model);
        let wrote_modalities = modalities.iter().any(|(_, list)| list.is_some());
        let name = Value::String(name_or_id(
            model.display_name.as_deref().unwrap_or_default(),
            &model.id,
        ));
        diff.changed(
            &format!("{model_path}.name"),
            base.and_then(|base| base.get("name")),
            &name,
        );
        let base_limit = base.and_then(|base| base.get("limit"));
        for (leaf, tokens) in limits {
            if let Some(tokens) = tokens {
                diff.changed(
                    &format!("{model_path}.limit.{leaf}"),
                    base_limit.and_then(|limit| limit.get(leaf)),
                    &Value::from(tokens),
                );
            }
        }
        let merged_modalities = planned_modalities(&mut *diff, &model_path, base, modalities);
        merged.insert(
            model.id.clone(),
            Value::Object(model_entry(
                &model_path,
                name,
                limits,
                &merged_modalities,
                base,
                &surface.id,
            )?),
        );
        diff.lines.push(format!(
            "{model_path}: keeps {}",
            kept_keys(base.and_then(Value::as_object), |key| {
                key != "name"
                    && !(wrote_limit && key == "limit")
                    && !(wrote_modalities && key == "modalities")
            })
        ));
        written.push(model.id.as_str());
    }
    if written.is_empty() {
        return Err(CoreError::Validation {
            field: "model_list".to_owned(),
            reason: format!(
                "provider `{}` lists no model that is not retired",
                provider.id
            ),
        });
    }
    diff.lines.push(format!(
        "{models_path}: keeps {}",
        kept_keys(models, |model| !written.contains(&model))
    ));
    Ok(merge_op(
        &entry_path,
        serde_json::json!({ "models": merged }),
        owned_keys.to_vec(),
    )
    .with_expected_old(Some(entry.clone()))
    .with_redaction_policy(RedactionPolicy::RedactValue))
}

/// Preview a lifecycle change (read-only, redacted; PRV-08).
pub fn preview_provider_change(
    instance: &Instance,
    adapter: &dyn Adapter,
    change: &ProviderChange<'_>,
) -> ProviderChangePreview {
    preview_provider_change_with_removed_models(instance, adapter, change, &[])
}

/// Preview with the removed provider's declared model ids, for callers that
/// resolved its definition (a slug default matches by model id then).
pub(crate) fn preview_provider_change_with_removed_models(
    instance: &Instance,
    adapter: &dyn Adapter,
    change: &ProviderChange<'_>,
    removed_models: &[String],
) -> ProviderChangePreview {
    let surfaces = adapter.config_surfaces();
    let surface_id = target_surface(&surfaces, adapter).map(|(s, _)| s.id);
    match surface_id {
        Ok(surface_id) => {
            let path = crate::paths::join_surface_path(instance.config_root.as_path(), &surface_id);
            match plan_change_with_removed_models(
                instance,
                adapter,
                change,
                &surfaces,
                removed_models,
            ) {
                Ok(plan) => {
                    let extra_files = joined_extra_paths(
                        instance.config_root.as_path(),
                        &plan.extra_writes,
                        &plan.extra_removes,
                    );
                    ProviderChangePreview {
                        surface_id,
                        path,
                        edits: plan.diff.lines,
                        redacted_fields: plan.diff.redacted,
                        warnings: plan.warnings,
                        supported: true,
                        unsupported_reason: None,
                        backups: Vec::new(),
                        extra_files,
                    }
                }
                Err(CoreError::UnsupportedOperation { reason, .. }) => ProviderChangePreview {
                    surface_id,
                    path,
                    edits: Vec::new(),
                    redacted_fields: Vec::new(),
                    warnings: Vec::new(),
                    supported: false,
                    unsupported_reason: Some(reason),
                    backups: Vec::new(),
                    extra_files: Vec::new(),
                },
                Err(other) => ProviderChangePreview {
                    surface_id,
                    path,
                    edits: Vec::new(),
                    redacted_fields: Vec::new(),
                    warnings: vec![other.to_string()],
                    supported: true,
                    unsupported_reason: None,
                    backups: Vec::new(),
                    extra_files: Vec::new(),
                },
            }
        }
        Err(CoreError::UnsupportedOperation { reason, .. }) => ProviderChangePreview {
            surface_id: "(none)".to_owned(),
            path: PathBuf::new(),
            edits: Vec::new(),
            redacted_fields: Vec::new(),
            warnings: Vec::new(),
            supported: false,
            unsupported_reason: Some(reason),
            backups: Vec::new(),
            extra_files: Vec::new(),
        },
        Err(other) => ProviderChangePreview {
            surface_id: "(none)".to_owned(),
            path: PathBuf::new(),
            edits: Vec::new(),
            redacted_fields: Vec::new(),
            warnings: vec![other.to_string()],
            supported: false,
            unsupported_reason: None,
            backups: Vec::new(),
            extra_files: Vec::new(),
        },
    }
}

fn engine_kind_for(kind: DocumentKind) -> EngineKind {
    match kind {
        DocumentKind::Json => EngineKind::StrictJson,
        DocumentKind::Jsonc => EngineKind::JsonC,
        DocumentKind::Toml => EngineKind::Toml,
        DocumentKind::Yaml => EngineKind::Yaml,
        DocumentKind::Env => EngineKind::Env,
        DocumentKind::TextFragment => EngineKind::TextFragment,
        DocumentKind::Executable
        | DocumentKind::Sqlite
        | DocumentKind::Keychain
        | DocumentKind::Opaque => EngineKind::Opaque,
    }
}

/// Navigate (creating as needed) the parent tables for a dotted key.
fn ensure_table<'t>(
    table: &'t mut toml_edit::Table,
    parents: &[&str],
) -> Option<&'t mut toml_edit::Table> {
    if parents.is_empty() {
        return Some(table);
    }
    let (first, rest) = parents.split_first()?;
    if table.get(first).is_none() {
        table.insert(first, toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let child = table.get_mut(first)?.as_table_mut()?;
    ensure_table(child, rest)
}

/// The inline table a merge into `key` writes inside. Only a map nested in
/// an entry of this batch may be inline; an entry itself stays a real table.
fn nested_inline_table<'t>(
    doc: &'t mut toml_edit::DocumentMut,
    key: &str,
    merge_targets: &[&str],
) -> Option<&'t mut toml_edit::InlineTable> {
    if !merge_targets
        .iter()
        .any(|target| key.starts_with(&format!("{target}.")))
    {
        return None;
    }
    let segments: Vec<&str> = key.split('.').collect();
    let (last, parents) = segments.split_last()?;
    let mut table = doc.as_table_mut();
    for segment in parents {
        table = table.get_mut(segment)?.as_table_mut()?;
    }
    table.get_mut(last)?.as_inline_table_mut()
}

/// Write one leaf inside an inline table, keeping the spelling of a key
/// already there; a leaf that is not a value cannot go in.
fn set_inline_leaf(
    inline: &mut toml_edit::InlineTable,
    key: &str,
    leaf: &str,
    value: &Value,
) -> Result<()> {
    let toml_edit::Item::Value(value) = crate::toml_convert::json_value_to_toml_lenient(value)
    else {
        return Err(CoreError::UnsupportedOperation {
            harness: "toml".to_owned(),
            operation: "provider_render".to_owned(),
            reason: format!(
                "`{key}.{leaf}` is not a value and cannot go inside an inline table; refusing the write"
            ),
        });
    };
    match inline.entry(leaf.to_owned()) {
        toml_edit::InlineEntry::Occupied(mut slot) => {
            slot.insert(value);
        }
        toml_edit::InlineEntry::Vacant(slot) => {
            slot.insert(value);
        }
    }
    Ok(())
}

/// The TOML document at `path`; a missing or blank file is an empty document.
/// A read error propagates, so the file is never silently rewritten.
fn load_toml_document(
    path: &std::path::Path,
) -> Result<(toml_edit::DocumentMut, superai_config::snapshot::Snapshot)> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(CoreError::Config(ConfigError::Io {
                path: path.to_path_buf(),
                source: e,
            }));
        }
    };
    let snapshot = match bytes.as_deref() {
        Some(bytes) => superai_config::snapshot::snapshot_with_bytes(path, bytes),
        None => superai_config::snapshot::snapshot(path),
    };
    let doc = match bytes.as_deref() {
        Some(bytes) if !bytes.iter().all(u8::is_ascii_whitespace) => {
            let text = String::from_utf8(bytes.to_vec()).map_err(|e| CoreError::Parse {
                path: path.to_path_buf(),
                kind: "toml".to_owned(),
                message: format!("invalid utf-8: {e}"),
            })?;
            text.parse::<toml_edit::DocumentMut>()
                .map_err(|e| CoreError::Parse {
                    path: path.to_path_buf(),
                    kind: "toml".to_owned(),
                    message: toml_parse_message(&e, &text),
                })?
        }
        _ => toml_edit::DocumentMut::new(),
    };
    Ok((doc, snapshot))
}

/// Write `value` at the dotted `key`, creating the parent tables.
fn set_toml_leaf(doc: &mut toml_edit::DocumentMut, key: &str, value: &Value) -> Result<()> {
    let segments: Vec<&str> = key.split('.').collect();
    let Some((last, parents)) = segments.split_last() else {
        return Ok(());
    };
    let Some(table) = ensure_table(doc.as_table_mut(), parents) else {
        return Err(CoreError::UnsupportedOperation {
            harness: "toml".to_owned(),
            operation: "provider_render".to_owned(),
            reason: format!("dotted key `{key}` crosses a non-table value; refusing the write"),
        });
    };
    if table.get(last).is_some() {
        // Index assignment keeps the existing key's decor
        // (comments, spacing); `insert` would drop it.
        table[last] = crate::toml_convert::json_value_to_toml_lenient(value);
    } else {
        table.insert(last, crate::toml_convert::json_value_to_toml_lenient(value));
    }
    Ok(())
}

/// Merge `leaves` into the table at `key`: inside it when it is an inline
/// table [`nested_inline_table`] accepts, else one dotted key per leaf.
fn merge_toml_leaves(
    doc: &mut toml_edit::DocumentMut,
    key: &str,
    leaves: &serde_json::Map<String, Value>,
    merge_targets: &[&str],
) -> Result<()> {
    if let Some(inline) = nested_inline_table(doc, key, merge_targets) {
        for (leaf, value) in leaves {
            set_inline_leaf(inline, key, leaf, value)?;
        }
        return Ok(());
    }
    for (leaf, value) in leaves {
        set_toml_leaf(doc, &format!("{key}.{leaf}"), value)?;
    }
    Ok(())
}

/// The value engine refuses an operation whose `expected_old` the document no
/// longer holds; `toml_edit` has no such gate, so the document is checked as a value.
fn expect_unchanged_toml(doc: &toml_edit::DocumentMut, op: &EngineOperation) -> Result<()> {
    let Some(expected) = &op.expected_old else {
        return Ok(());
    };
    let Selector::Key(key) = op.selector() else {
        return Ok(());
    };
    let value = crate::toml_convert::document_to_value(doc);
    let current = value_at(&value, key);
    let held = match (expected, current) {
        (Some(expected), Some(current)) => expected == current,
        (None, None) => true,
        _ => false,
    };
    if held {
        return Ok(());
    }
    let hides_key = matches!(
        op.redaction_policy,
        RedactionPolicy::RedactKey | RedactionPolicy::Full
    );
    let slot = |some: bool| if some { "[REDACTED]" } else { "(absent)" };
    Err(CoreError::UnsupportedOperation {
        harness: "toml".to_owned(),
        operation: "provider_render".to_owned(),
        reason: format!(
            "`{}` was {} when the change was planned and is {} now; refusing the write",
            if hides_key {
                "[REDACTED]"
            } else {
                key.as_str()
            },
            slot(expected.is_some()),
            slot(current.is_some()),
        ),
    })
}

/// Remove `segments` from `table`; a missing segment is a no-op, a scalar
/// crossing refuses like the set path does.
fn remove_toml_key(table: &mut toml_edit::Table, segments: &[&str], full_key: &str) -> Result<()> {
    let Some((first, rest)) = segments.split_first() else {
        return Ok(());
    };
    if rest.is_empty() {
        table.remove(first);
        return Ok(());
    }
    let Some(item) = table.get_mut(first) else {
        return Ok(());
    };
    match item {
        toml_edit::Item::Table(child) => remove_toml_key(child, rest, full_key),
        toml_edit::Item::Value(toml_edit::Value::InlineTable(inline)) => {
            remove_inline_key(inline, rest, full_key)
        }
        _ => Err(CoreError::UnsupportedOperation {
            harness: "toml".to_owned(),
            operation: "provider_render".to_owned(),
            reason: format!(
                "dotted key `{full_key}` crosses a non-table value; refusing the removal"
            ),
        }),
    }
}

/// Remove `segments` from an inline table; missing segments are no-ops.
fn remove_inline_key(
    inline: &mut toml_edit::InlineTable,
    segments: &[&str],
    full_key: &str,
) -> Result<()> {
    let Some((first, rest)) = segments.split_first() else {
        return Ok(());
    };
    if rest.is_empty() {
        inline.remove(first);
        return Ok(());
    }
    let Some(value) = inline.get_mut(first) else {
        return Ok(());
    };
    match value {
        toml_edit::Value::InlineTable(child) => remove_inline_key(child, rest, full_key),
        _ => Err(CoreError::UnsupportedOperation {
            harness: "toml".to_owned(),
            operation: "provider_render".to_owned(),
            reason: format!(
                "dotted key `{full_key}` crosses a non-table value; refusing the removal"
            ),
        }),
    }
}
/// Apply engine Set/Merge/Remove operations to a TOML document in place,
/// preserving decor of untouched keys.
fn apply_ops_to_toml(doc: &mut toml_edit::DocumentMut, ops: &[EngineOperation]) -> Result<()> {
    let non_key = || CoreError::UnsupportedOperation {
        harness: "toml".to_owned(),
        operation: "provider_render".to_owned(),
        reason: "only key selectors render into toml".to_owned(),
    };
    let merge_targets: Vec<&str> = ops
        .iter()
        .filter_map(|op| match &op.kind {
            EditOperation::Merge {
                selector: Selector::Key(key),
                ..
            } => Some(key.as_str()),
            _ => None,
        })
        .collect();
    for op in ops {
        expect_unchanged_toml(doc, op)?;
        match &op.kind {
            EditOperation::Set { selector, value } => {
                let Selector::Key(key) = selector else {
                    return Err(non_key());
                };
                set_toml_leaf(doc, key, value)?;
            }
            EditOperation::Merge { selector, value } => {
                let Selector::Key(key) = selector else {
                    return Err(non_key());
                };
                let Some(entry) = value.as_object() else {
                    return Err(CoreError::UnsupportedOperation {
                        harness: "toml".to_owned(),
                        operation: "provider_render".to_owned(),
                        reason: "a toml merge needs an object of leaves".to_owned(),
                    });
                };
                merge_toml_leaves(doc, key, entry, &merge_targets)?;
            }
            EditOperation::Remove { selector } => {
                let Selector::Key(key) = selector else {
                    continue;
                };
                let segments: Vec<&str> = key.split('.').collect();
                remove_toml_key(doc.as_table_mut(), &segments, key)?;
            }
            _ => {
                return Err(CoreError::UnsupportedOperation {
                    harness: "toml".to_owned(),
                    operation: "provider_render".to_owned(),
                    reason: "provider rendering uses set, merge and remove only".to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// Bytes `ops` leave `path` with, read fresh (TOML via `toml_edit`, decor survives);
/// the snapshot describes the bytes read, so a foreign edit since refuses.
#[expect(clippy::excessive_nesting, reason = "per-kind serialization branches")]
#[expect(
    clippy::too_many_lines,
    reason = "per-kind parse, gate and serialize branches"
)]
fn render_surface_bytes(
    path: &std::path::Path,
    kind: DocumentKind,
    ops: &[EngineOperation],
    harness: &str,
) -> Result<(Vec<u8>, superai_config::snapshot::Snapshot)> {
    match kind {
        DocumentKind::Toml => {
            let (mut doc, snapshot) = load_toml_document(path)?;
            apply_ops_to_toml(&mut doc, ops)?;
            Ok((doc.to_string().into_bytes(), snapshot))
        }
        DocumentKind::Json | DocumentKind::Jsonc | DocumentKind::Yaml => {
            // Absent file means a fresh document; a read error must not be
            // silently rewritten, so it propagates.
            let existing = match std::fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(source) => {
                    return Err(CoreError::Config(ConfigError::Io {
                        path: path.to_path_buf(),
                        source,
                    }));
                }
            };
            let snapshot = match existing.as_deref() {
                Some(bytes) => superai_config::snapshot::snapshot_with_bytes(path, bytes),
                None => superai_config::snapshot::snapshot(path),
            };
            let bytes = existing.as_deref().unwrap_or_default();
            let blank = bytes.is_empty() || bytes.iter().all(u8::is_ascii_whitespace);
            let parse_failed = |kind_name: &str, message: String| CoreError::Parse {
                path: path.to_path_buf(),
                kind: kind_name.to_owned(),
                message,
            };
            let mut value = if blank {
                Value::Object(serde_json::Map::new())
            } else {
                match kind {
                    DocumentKind::Json => {
                        superai_config::json::load_value(path).map_err(|e| match e {
                            ConfigError::Json { source, .. } => {
                                parse_failed("json", source.to_string())
                            }
                            other => CoreError::Config(other),
                        })?
                    }
                    DocumentKind::Jsonc => {
                        std::str::from_utf8(bytes)
                            .map_err(|e| parse_failed("jsonc", format!("invalid utf-8: {e}")))?;
                        superai_config::jsonc::load_value(path).map_err(|e| match e {
                            ConfigError::Json { source, .. } => {
                                parse_failed("jsonc", source.to_string())
                            }
                            other => CoreError::Config(other),
                        })?
                    }
                    _ => yaml_serde::from_slice::<Value>(bytes)
                        .map_err(|e| parse_failed("yaml", e.to_string()))?,
                }
            };
            if !value.is_object() {
                return Err(CoreError::Parse {
                    path: path.to_path_buf(),
                    kind: match kind {
                        DocumentKind::Yaml => "yaml".to_owned(),
                        DocumentKind::Jsonc => "jsonc".to_owned(),
                        _ => "json".to_owned(),
                    },
                    message: "document root is not an object; refusing the rewrite".to_owned(),
                });
            }
            let original = value.clone();
            for op in ops {
                superai_config::executor::apply_to_value(path, &mut value, op)
                    .map_err(CoreError::Config)?;
            }
            // No value change: hand back the bytes as read, since
            // re-serializing would drop comments for nothing.
            if value == original && !blank {
                return Ok((bytes.to_vec(), snapshot));
            }
            if kind == DocumentKind::Jsonc && !blank {
                let text = std::str::from_utf8(bytes)
                    .map_err(|e| parse_failed("jsonc", format!("invalid utf-8: {e}")))?;
                if superai_config::jsonc::strip_jsonc(text) != text {
                    return Err(CoreError::Config(ConfigError::LossyWrite {
                        path: path.to_path_buf(),
                        format: "jsonc",
                    }));
                }
            }
            if kind == DocumentKind::Yaml {
                if value != original && yaml_has_comment(&String::from_utf8_lossy(bytes)) {
                    return Err(CoreError::Config(ConfigError::LossyWrite {
                        path: path.to_path_buf(),
                        format: "yaml",
                    }));
                }
                let text =
                    yaml_serde::to_string(&value).map_err(|e| CoreError::SchemaValidation {
                        path: path.to_path_buf(),
                        details: format!("yaml serialize failed: {e}"),
                    })?;
                Ok((text.into_bytes(), snapshot))
            } else {
                let mut text = serde_json::to_string_pretty(&value).map_err(|e| {
                    CoreError::SchemaValidation {
                        path: path.to_path_buf(),
                        details: format!("json serialize failed: {e}"),
                    }
                })?;
                text.push('\n');
                Ok((text.into_bytes(), snapshot))
            }
        }
        _ => Err(CoreError::UnsupportedOperation {
            harness: harness.to_owned(),
            operation: "provider_lifecycle".to_owned(),
            reason: format!("surface kind `{kind}` cannot carry provider entries"),
        }),
    }
}

/// Whether YAML text carries a comment a re-serialization would drop.
fn yaml_has_comment(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim_start().starts_with('#') || line.contains(" #"))
}
/// A surface write that landed, with the transaction that made it so it can
/// be taken back whole.
struct Written {
    transaction: Transaction,
    /// Digest expected at each written path (`None` means absent), so a
    /// later edit of any step stops the rollback.
    digests: Vec<(PathBuf, Option<String>)>,
}

enum TakenBack {
    All,
    ChangedSince,
    Left(String),
}

impl Written {
    /// The backups the transaction took before it wrote.
    fn backups(&self) -> &[BackupEntry] {
        &self.transaction.backups
    }

    /// What the transaction noted about the write, a secret left where other
    /// users can reach it among them.
    fn warnings(&self) -> &[String] {
        self.transaction.warnings()
    }

    fn take_back(&mut self) -> TakenBack {
        for (path, expected) in &self.digests {
            let live = std::fs::read(path)
                .ok()
                .map(|bytes| superai_config::snapshot::snapshot_with_bytes(path, &bytes).digest);
            let live = live.flatten();
            if live.as_ref() != expected.as_ref() {
                return TakenBack::ChangedSince;
            }
        }
        match self.transaction.rollback() {
            Ok(rollback) if rollback.verification_ok => TakenBack::All,
            Ok(rollback) => TakenBack::Left(format!(
                "{} in place",
                rollback
                    .residuals
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Err(error) => TakenBack::Left(format!("it in place ({error})")),
        }
    }

    /// The error for a write whose record could not be stored. The write is
    /// taken back while the file still holds it; the reason says which stands.
    fn unrecorded(
        &mut self,
        path: &std::path::Path,
        what: &str,
        error: impl std::fmt::Display,
    ) -> CoreError {
        let stands = format!("the {what} stands applied and its write record failed ({error})");
        let reason = match self.take_back() {
            TakenBack::All => {
                format!("the {what} was taken back: its write record failed ({error})")
            }
            TakenBack::ChangedSince => {
                format!("{stands}; the file changed since the write, so it was left as written")
            }
            TakenBack::Left(left) => format!("{stands}; taking it back left {left}"),
        };
        CoreError::Commit {
            path: path.to_path_buf(),
            reason,
        }
    }
}

/// All `actions` in one transaction, so prepare backs every file up before
/// anything lands and a failure rolls the whole change back.
fn write_transaction(
    prefix: &str,
    instance: &Instance,
    actions: Vec<FileAction>,
    options: &ProviderChangeOptions,
    error_path: PathBuf,
    expected: Option<&superai_config::snapshot::Snapshot>,
) -> Result<Written> {
    // The surface bytes were read to render; a foreign edit since that read
    // refuses the write instead of being clobbered.
    if let Some(expected) = expected {
        let current = superai_config::snapshot::snapshot(&expected.path);
        if superai_config::snapshot::is_modified(expected, &current) {
            return Err(CoreError::ConcurrentModification {
                path: expected.path.clone(),
                expected: expected.digest.clone().unwrap_or_default(),
                actual: current.digest.unwrap_or_default(),
            });
        }
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let op_id = format!("{prefix}-{}-{millis}", instance.id.as_str());
    let tx_op_id = superai_config::transaction::OperationId::new(&op_id).map_err(|e| {
        CoreError::Validation {
            field: "operation_id".to_owned(),
            reason: format!("op id invalid: {e}"),
        }
    })?;
    let mut transaction = Transaction::new(tx_op_id, actions);
    if let Some(journal_root) = options.journal_root.as_ref() {
        transaction = transaction.with_journal(journal_root.clone());
    }
    let outcome = transaction.execute().map_err(CoreError::Config)?;
    if !outcome.success {
        return Err(CoreError::Commit {
            path: error_path,
            reason: "provider change transaction failed; old content retained".to_owned(),
        });
    }
    let digests = transaction
        .steps
        .iter()
        .map(|step| match step {
            FileAction::Write { path, content, .. } => (
                path.clone(),
                superai_config::snapshot::snapshot_with_bytes(path, content).digest,
            ),
            _ => (step.primary_path().to_path_buf(), None),
        })
        .collect();
    Ok(Written {
        transaction,
        digests,
    })
}
/// The backups a commit took, as the operation result reports them.
fn backup_records(backups: &[BackupEntry]) -> Result<Vec<crate::operation::BackupRecord>> {
    backups
        .iter()
        .map(|entry| {
            Ok(crate::operation::BackupRecord {
                backup_id: crate::ids::BackupId::new(entry.id.as_str())?,
                source_path: crate::paths::AbsolutePath::from_path(&entry.original_path)?,
                backup_path: Some(crate::paths::AbsolutePath::from_path(&entry.backup_path)?),
                digest_before: Some(entry.digest.clone()),
                created: true,
            })
        })
        .collect()
}

/// The provider a change's writes count under. A removal replaces nothing,
/// but a default it reassigned to the next provider is that provider's write.
fn recorded_provider<'a>(change: &ProviderChange<'a>) -> Option<&'a ProviderId> {
    match change {
        ProviderChange::AddOrUpdate { provider }
        | ProviderChange::SwitchDefaultModel { provider, .. }
        | ProviderChange::SyncModelList { provider } => Some(&provider.id),
        ProviderChange::RemoveProvider { reassign_to, .. } => {
            reassign_to.as_ref().map(|next| &next.id)
        }
    }
}

/// The file facts a commit records for its extra writes: each write's
/// selector, path, digest as written, and the backup taken before it.
fn written_file_facts(
    config_root: &std::path::Path,
    backups: &[BackupEntry],
    extra_writes: &[ExtraWrite],
) -> Vec<(String, WrittenFile)> {
    let mut facts: Vec<(String, WrittenFile)> = Vec::new();
    for write in extra_writes {
        let Some(selector) = write.record_selector.clone() else {
            continue;
        };
        let file_path = crate::paths::join_surface_path(config_root, &write.relative_path);
        let Some(digest) =
            superai_config::snapshot::snapshot_with_bytes(&file_path, &write.content).digest
        else {
            continue;
        };
        let file_backup = backups
            .iter()
            .find(|entry| entry.original_path == file_path)
            .map(|entry| ProviderWriteBackup {
                id: entry.id.as_str().to_owned(),
                digest: entry.digest.clone(),
            });
        facts.push((
            selector,
            WrittenFile {
                path: write.relative_path.clone(),
                digest,
                backup: file_backup,
            },
        ));
    }
    facts
}
/// Commit a lifecycle change (PRV-08) through a backup and an atomic Transaction,
/// recording what it replaced; JSONC with comments refuses the lossy write.
pub fn commit_provider_change(
    instance: &Instance,
    adapter: &dyn Adapter,
    change: &ProviderChange<'_>,
    options: &ProviderChangeOptions,
) -> Result<ProviderChangeOutcome> {
    commit_provider_change_inner(instance, adapter, change, options, &[])
}

/// Commit with the removed provider's declared model ids, for callers that
/// resolved its definition (a slug default matches by model id then).
pub(crate) fn commit_provider_change_with_removed_models(
    instance: &Instance,
    adapter: &dyn Adapter,
    change: &ProviderChange<'_>,
    options: &ProviderChangeOptions,
    removed_models: &[String],
) -> Result<ProviderChangeOutcome> {
    commit_provider_change_inner(instance, adapter, change, options, removed_models)
}

#[expect(
    clippy::too_many_lines,
    reason = "one commit flow: plan, render, transact, record"
)]
fn commit_provider_change_inner(
    instance: &Instance,
    adapter: &dyn Adapter,
    change: &ProviderChange<'_>,
    options: &ProviderChangeOptions,
    removed_models: &[String],
) -> Result<ProviderChangeOutcome> {
    let ChangePlan {
        ops,
        diff,
        mut warnings,
        kind,
        surface,
        extra_writes,
        extra_removes,
    } = plan_change_with_removed_models(
        instance,
        adapter,
        change,
        &adapter.config_surfaces(),
        removed_models,
    )?;
    if ops.is_empty() && extra_writes.is_empty() && extra_removes.is_empty() {
        return Err(CoreError::Validation {
            field: "provider_change".to_owned(),
            reason: "change produced no operations".to_owned(),
        });
    }
    let path = crate::paths::join_surface_path(instance.config_root.as_path(), &surface.id);
    let mut actions: Vec<FileAction> = Vec::new();
    let mut expected_snapshot: Option<superai_config::snapshot::Snapshot> = None;
    if !ops.is_empty() {
        let (new_bytes, snapshot) = render_surface_bytes(&path, kind, &ops, adapter.id().as_str())?;
        expected_snapshot = Some(snapshot);
        actions.push(FileAction::Write {
            path: path.clone(),
            content: new_bytes,
            kind: engine_kind_for(kind),
        });
    }
    for write in &extra_writes {
        actions.push(FileAction::Write {
            path: crate::paths::join_surface_path(
                instance.config_root.as_path(),
                &write.relative_path,
            ),
            content: write.content.clone(),
            kind: engine_kind_for(write.kind),
        });
    }
    for remove in &extra_removes {
        actions.push(FileAction::RemoveFile {
            path: crate::paths::join_surface_path(instance.config_root.as_path(), remove),
        });
    }
    let extra_paths = joined_extra_paths(
        instance.config_root.as_path(),
        &extra_writes,
        &extra_removes,
    );
    let catalog_removed = !extra_removes.is_empty();
    let mut written = write_transaction(
        "provider-change",
        instance,
        actions,
        options,
        path.clone(),
        expected_snapshot.as_ref(),
    )?;
    // The record is a second file, outside the transaction: when it cannot be
    // written the write goes back where the file still holds it; the error says which stands.
    let removed = match change {
        ProviderChange::RemoveProvider { provider_id, .. } => Some(*provider_id),
        _ => None,
    };
    // One write to the record carries what the change wrote and what a removal
    // takes away, under the provider its default went to or else the removed one.
    let writer = recorded_provider(change).or(removed);
    let backup = written
        .backups()
        .iter()
        .find(|entry| entry.original_path == path);
    let file_facts = written_file_facts(
        instance.config_root.as_path(),
        written.backups(),
        &extra_writes,
    );
    let surface_id = surface.id.clone();
    let gone = |write: &ProviderWrite| {
        removed.is_some_and(|removed| write.provider.eq_ignore_ascii_case(removed.as_str()))
            || (catalog_removed
                && write.surface == surface_id
                && write.selector == "model_catalog_json")
    };
    let recorded = writer.map(|writer| {
        if file_facts.is_empty() {
            crate::provider_writes::record(instance, writer, &surface.id, backup, &ops, gone)
        } else {
            crate::provider_writes::record_with_files(
                instance,
                writer,
                &surface.id,
                backup,
                &ops,
                gone,
                &file_facts,
            )
        }
    });
    if let Some(Err(error)) = recorded {
        let what = match removed {
            Some(removed) => format!("removal of provider `{removed}` on `{}`", surface.id),
            None => format!("provider change to `{}`", surface.id),
        };
        return Err(written.unrecorded(&path, &what, error));
    }
    warnings.extend_from_slice(written.warnings());
    Ok(ProviderChangeOutcome {
        applied: diff.lines,
        path,
        warnings,
        backups: backup_records(written.backups())?,
        extra_paths,
    })
}
/// A recorded backup: the file as it was before the write, or why it cannot
/// be read. The document lives only until the transaction lands.
enum BackedUp {
    Before {
        entry: Box<BackupEntry>,
        document: Box<Value>,
    },
    Unusable(String),
}

/// The file as a recorded backup holds it, or why not. The catalog hashes whatever
/// is on disk, so only the digest the record kept tells a changed backup from the real one.
fn read_backup(
    path: &std::path::Path,
    kind: DocumentKind,
    recorded: &ProviderWriteBackup,
) -> BackedUp {
    let unusable = |reason: &str| BackedUp::Unusable(reason.to_owned());
    let id = superai_config::backup::BackupId::new(recorded.id.as_str());
    let entry = match superai_config::backup::find_backup_by_id(path, &id) {
        Ok(Some(entry)) => entry,
        Ok(None) => return unusable("is gone"),
        Err(_) => return unusable("cannot be listed"),
    };
    let Ok(bytes) = std::fs::read(&entry.backup_path) else {
        return unusable("cannot be read");
    };
    let held = superai_config::snapshot::snapshot_with_bytes(&entry.backup_path, &bytes).digest;
    if held.as_deref() != Some(recorded.digest.as_str()) {
        return unusable("no longer holds the bytes it was taken from");
    }
    let document = match parse_surface_bytes(&entry.backup_path, &bytes, kind) {
        Ok(document) => document.unwrap_or_else(|| Value::Object(serde_json::Map::new())),
        Err(_) => return unusable(&format!("does not parse as {kind}")),
    };
    BackedUp::Before {
        entry: Box::new(entry),
        document: Box::new(document),
    }
}

/// The bytes a recorded backup holds, digest-checked, or why not.
fn read_backup_bytes(
    path: &std::path::Path,
    recorded: &ProviderWriteBackup,
) -> std::result::Result<(BackupEntry, Vec<u8>), String> {
    let id = superai_config::backup::BackupId::new(recorded.id.as_str());
    let entry = match superai_config::backup::find_backup_by_id(path, &id) {
        Ok(Some(entry)) => entry,
        Ok(None) => return Err("is gone".to_owned()),
        Err(_) => return Err("cannot be listed".to_owned()),
    };
    let Ok(bytes) = std::fs::read(&entry.backup_path) else {
        return Err("cannot be read".to_owned());
    };
    let held = superai_config::snapshot::snapshot_with_bytes(&entry.backup_path, &bytes).digest;
    if held.as_deref() != Some(recorded.digest.as_str()) {
        return Err("no longer holds the bytes it was taken from".to_owned());
    }
    Ok((entry, bytes))
}
/// The proper dotted prefixes of `selector`, shortest first.
fn ancestors(selector: &str) -> impl Iterator<Item = &str> {
    selector
        .match_indices('.')
        .map(|(at, _)| selector.get(..at).unwrap_or_default())
}

/// The surface as an unwire plans it: writes are applied in memory so the next sees
/// them; each carries what the surface held when planned, so a later edit refuses the commit.
struct Restore {
    path: PathBuf,
    owned_keys: Vec<String>,
    working: Value,
    ops: Vec<EngineOperation>,
    diff: EditLines,
}

impl Restore {
    fn apply(&mut self, op: EngineOperation) -> Result<()> {
        superai_config::executor::apply_to_value(&self.path, &mut self.working, &op)
            .map_err(CoreError::Config)?;
        self.ops.push(op);
        Ok(())
    }

    /// The leaf at `selector` as `before` held it: set, or removed when absent.
    /// `false` when nothing is left to put it into, so an entry the user took away stays away.
    fn leaf(&mut self, selector: &str, before: &Value) -> Result<bool> {
        let parent = selector.rsplit_once('.').map_or("", |(parent, _)| parent);
        let held = if parent.is_empty() {
            Some(&self.working)
        } else {
            value_at(&self.working, parent)
        };
        if !held.is_some_and(Value::is_object) {
            return Ok(false);
        }
        let now = value_at(&self.working, selector).cloned();
        match value_at(before, selector) {
            Some(old) => {
                let op = set_op(selector, old.clone(), self.owned_keys.clone())
                    .with_expected_old(now.clone())
                    .with_redaction_policy(RedactionPolicy::Full);
                self.diff.changed(selector, now.as_ref(), old);
                self.apply(op)?;
            }
            None => {
                if let Some(current) = &now {
                    self.diff.removed(selector, Some(current));
                    let op = remove_op(selector, self.owned_keys.clone())
                        .with_expected_old(now.clone())
                        .with_redaction_policy(RedactionPolicy::Full);
                    self.apply(op)?;
                }
            }
        }
        Ok(true)
    }

    /// The item `key`=`value` of the array at `selector`: replaced by the one `before`
    /// held, appended when absent, or dropped when `before` had none; `false` without an array.
    fn item(&mut self, selector: &str, key: &str, value: &str, before: &Value) -> Result<bool> {
        let Some(Value::Array(items)) = value_at(&self.working, selector) else {
            return Ok(false);
        };
        let identifies = |item: &Value| item.get(key).and_then(Value::as_str) == Some(value);
        let was = value_at(before, selector)
            .and_then(Value::as_array)
            .and_then(|old| old.iter().find(|item| identifies(item)));
        let at = items.iter().position(identifies);
        let expected = Some(Value::Array(items.clone()));
        let mut rebuilt = items.clone();
        let line = match (was.cloned(), at) {
            (_, Some(at)) if was == items.get(at) => return Ok(true),
            (Some(old), Some(at)) => {
                if let Some(slot) = rebuilt.get_mut(at) {
                    *slot = old;
                }
                "(present) -> (put back)"
            }
            (Some(old), None) => {
                rebuilt.push(old);
                "(absent) -> (put back)"
            }
            (None, Some(at)) => {
                rebuilt.remove(at);
                "(present) -> (dropped)"
            }
            (None, None) => return Ok(true),
        };
        let op = set_op(selector, Value::Array(rebuilt), self.owned_keys.clone())
            .with_expected_old(expected)
            .with_redaction_policy(RedactionPolicy::Full);
        self.diff
            .lines
            .push(format!("{selector}[{key}={value}]: {line}"));
        self.apply(op)?;
        Ok(true)
    }

    /// The table at `selector` key by key: each key the write put there returns to what
    /// `before` held or goes; a key of the user's stays. `false` with no table there.
    fn table(&mut self, selector: &str, keys: &[String], before: &Value) -> Result<bool> {
        let Some(Value::Object(now)) = value_at(&self.working, selector) else {
            return Ok(false);
        };
        let was = value_at(before, selector).and_then(Value::as_object);
        let mut rebuilt = now.clone();
        for key in keys {
            let leaf = format!("{selector}.{key}");
            if let Some(old) = was.and_then(|was| was.get(key)) {
                self.diff.changed(&leaf, rebuilt.get(key), old);
                rebuilt.insert(key.clone(), old.clone());
            } else if let Some(current) = rebuilt.remove(key) {
                self.diff.removed(&leaf, Some(&current));
            }
        }
        if rebuilt == *now {
            return Ok(true);
        }
        let op = set_op(selector, Value::Object(rebuilt), self.owned_keys.clone())
            .with_expected_old(Some(Value::Object(now.clone())))
            .with_redaction_policy(RedactionPolicy::Full);
        self.apply(op)?;
        Ok(true)
    }

    /// Take away what the writes created and putting their leaves back left empty:
    /// an ancestor `before` never held, or an emptied array or table.
    fn prune(&mut self, emptied: &[String]) -> Result<()> {
        let mut paths: Vec<&str> = emptied.iter().map(String::as_str).collect();
        paths.sort_unstable_by_key(|path| (std::cmp::Reverse(ancestors(path).count()), *path));
        paths.dedup();
        for path in paths {
            let left = value_at(&self.working, path).cloned();
            let empty = matches!(
                left,
                Some(Value::Object(ref left)) if left.is_empty()
            ) || matches!(left, Some(Value::Array(ref left)) if left.is_empty());
            if !empty {
                continue;
            }
            self.diff.lines.push(format!("{path}: (removed)"));
            // The container was verified empty above, so it owns its own
            // removal; the executor requires exact-or-descendant ownership.
            let mut owned_keys = self.owned_keys.clone();
            if !owned_keys.iter().any(|key| key == path) {
                owned_keys.push(path.to_owned());
            }
            let op = remove_op(path, owned_keys)
                .with_expected_old(left)
                .with_redaction_policy(RedactionPolicy::Full);
            self.apply(op)?;
        }
        Ok(())
    }
}

struct UnwirePlan {
    ops: Vec<EngineOperation>,
    diff: EditLines,
    warnings: Vec<String>,
    surface_id: String,
    kind: DocumentKind,
    path: PathBuf,
    backups: Vec<crate::operation::BackupPlan>,
    restored: Vec<ProviderWrite>,
    extra_writes: Vec<ExtraWrite>,
    extra_removes: Vec<String>,
}

/// What unwiring does with a recorded catalog file.
enum CatalogUnwire {
    Remove,
    Restore(Vec<u8>),
    Warn(String),
    Nothing,
}

/// The unwire action for a recorded catalog file: restore or remove it
/// only while the pointer names it and the bytes are as superai left them.
fn catalog_unwire_action(
    selector: &str,
    fact: &WrittenFile,
    pointer_ours: bool,
    config_root: &std::path::Path,
) -> CatalogUnwire {
    if fact.path != CODEX_MODEL_CATALOG_FILE {
        return CatalogUnwire::Warn(format!(
            "`{selector}`: recorded file `{}` is not the codex catalog; left as it is",
            fact.path
        ));
    }
    if !pointer_ours {
        return CatalogUnwire::Warn(format!(
            "`{CODEX_MODEL_CATALOG_FILE}`: the pointer does not name it; left as it is"
        ));
    }
    let catalog_path = config_root.join(CODEX_MODEL_CATALOG_FILE);
    let on_disk = catalog_file_digest(config_root);
    let unchanged = on_disk.as_deref() == Some(fact.digest.as_str());
    let missing = on_disk.is_none() && !catalog_path.exists();
    if unchanged || (missing && fact.backup.is_some()) {
        return match &fact.backup {
            Some(file_backup) => match read_backup_bytes(&catalog_path, file_backup) {
                Ok((_, bytes)) => CatalogUnwire::Restore(bytes),
                Err(reason) => CatalogUnwire::Warn(format!(
                    "`{CODEX_MODEL_CATALOG_FILE}`: backup `{}` {reason}; left as it is",
                    file_backup.id
                )),
            },
            None if unchanged => CatalogUnwire::Remove,
            None => CatalogUnwire::Nothing,
        };
    }
    if on_disk.is_some() {
        return CatalogUnwire::Warn(format!(
            "`{CODEX_MODEL_CATALOG_FILE}`: changed since superai wrote it; left as it is"
        ));
    }
    CatalogUnwire::Nothing
}
/// Plan the unwire of `provider`: each recorded selector goes back to what its backup
/// holds, read now. A write with no usable backup or nowhere to go is reported, stays recorded.
#[expect(clippy::too_many_lines, reason = "one pass over the recorded writes")]
fn plan_unwire(
    instance: &Instance,
    adapter: &dyn Adapter,
    provider_id: &ProviderId,
) -> Result<UnwirePlan> {
    if let Some(reason) = declared_support_reason(adapter) {
        return Err(CoreError::UnsupportedOperation {
            harness: adapter.id().to_string(),
            operation: CONFIGURE_PROVIDER.to_owned(),
            reason,
        });
    }
    let (record, _) = crate::provider_writes::load(instance)?;
    let writes: Vec<&ProviderWrite> = record
        .writes
        .iter()
        .filter(|write| write.provider.eq_ignore_ascii_case(provider_id.as_str()))
        .collect();
    let Some(first) = writes.first() else {
        return Err(CoreError::Validation {
            field: "provider".to_owned(),
            reason: format!(
                "provider `{provider_id}` has no recorded write on this instance; nothing to put back"
            ),
        });
    };
    let surfaces = adapter.config_surfaces();
    let surface = surfaces
        .iter()
        .find(|candidate| {
            candidate.id == first.surface
                && is_writable(candidate)
                && !candidate.owned_selectors.is_empty()
        })
        .ok_or_else(|| CoreError::UnsupportedOperation {
            harness: adapter.id().to_string(),
            operation: "unwire_provider".to_owned(),
            reason: format!(
                "provider `{provider_id}` is recorded on `{}`, which the harness declares no writable selector for",
                first.surface
            ),
        })?;
    let path = crate::paths::join_surface_path(instance.config_root.as_path(), &surface.id);
    let current =
        load_surface_value(&path, surface.kind)?.unwrap_or(Value::Object(serde_json::Map::new()));
    let mut restore = Restore {
        path,
        owned_keys: surface.owned_selectors.clone(),
        working: current,
        ops: Vec::new(),
        diff: EditLines::default(),
    };
    let mut warnings: Vec<String> = Vec::new();
    let mut backups: Vec<crate::operation::BackupPlan> = Vec::new();
    let mut restored: Vec<ProviderWrite> = Vec::new();
    let mut sources: HashMap<ProviderWriteBackup, BackedUp> = HashMap::new();
    let mut emptied: Vec<String> = Vec::new();
    let mut extra_writes: Vec<ExtraWrite> = Vec::new();
    let mut extra_removes: Vec<String> = Vec::new();
    let pointer_ours = pointer_names_catalog(
        value_at(&restore.working, "model_catalog_json"),
        instance.config_root.as_path(),
    );

    for write in writes {
        let selector = write.selector.as_str();
        if write.surface != surface.id {
            warnings.push(format!(
                "`{selector}`: recorded on `{}`, unwire reads `{}`; left as it is",
                write.surface, surface.id
            ));
            continue;
        }
        let identity = write.identity();
        let Some(recorded) = write.backup.as_ref() else {
            warnings.push(format!(
                "`{selector}`: no backup holds `{}` as it was before superai wrote it; left as it is",
                surface.id
            ));
            continue;
        };
        // Each backup is read and digest-checked once, whichever of its
        // entries comes first.
        let source = sources
            .entry(recorded.clone())
            .or_insert_with(|| read_backup(&restore.path, surface.kind, recorded));
        let (entry, before) = match source {
            BackedUp::Before { entry, document } => (&**entry, &**document),
            BackedUp::Unusable(reason) => {
                warnings.push(format!(
                    "`{selector}`: backup `{}` of `{}` {reason}; left as it is",
                    recorded.id, surface.id
                ));
                continue;
            }
        };
        let settled = match (identity, write.keys.as_slice()) {
            (Some((key, value)), _) => restore.item(selector, key, value, before)?,
            (None, []) => restore.leaf(selector, before)?,
            (None, keys) => restore.table(selector, keys, before)?,
        };
        if !settled {
            let place = match (identity.is_some(), write.keys.is_empty()) {
                (true, _) => "holds no array",
                (false, false) => "holds no table",
                (false, true) => "holds nowhere",
            };
            warnings.push(format!(
                "`{selector}`: `{}` {place} to put it back into; left as it is",
                surface.id
            ));
            continue;
        }
        restored.push(write.clone());
        if let Some(fact) = &write.file {
            match catalog_unwire_action(
                selector,
                fact,
                pointer_ours,
                instance.config_root.as_path(),
            ) {
                CatalogUnwire::Remove => {
                    restore
                        .diff
                        .lines
                        .push(format!("{CODEX_MODEL_CATALOG_FILE}: (removed)"));
                    extra_removes.push(CODEX_MODEL_CATALOG_FILE.to_owned());
                }
                CatalogUnwire::Restore(bytes) => {
                    restore
                        .diff
                        .lines
                        .push(format!("{CODEX_MODEL_CATALOG_FILE}: (put back)"));
                    extra_writes.push(ExtraWrite {
                        relative_path: CODEX_MODEL_CATALOG_FILE.to_owned(),
                        content: bytes,
                        kind: DocumentKind::Json,
                        record_selector: Some("model_catalog_json".to_owned()),
                    });
                }
                CatalogUnwire::Warn(warning) => warnings.push(warning),
                CatalogUnwire::Nothing => {}
            }
        }
        emptied.extend(
            ancestors(selector)
                .filter(|ancestor| value_at(before, ancestor).is_none())
                .map(str::to_owned),
        );
        let whole = identity.is_some() || !write.keys.is_empty();
        if whole && value_at(before, selector).is_none() {
            emptied.push(selector.to_owned());
        }
        if !backups
            .iter()
            .any(|seen| seen.backup_id.as_str() == recorded.id)
        {
            backups.push(crate::operation::BackupPlan {
                backup_id: crate::ids::BackupId::new(recorded.id.as_str())?,
                source_path: crate::paths::AbsolutePath::from_path(&entry.original_path)?,
                backup_path: Some(crate::paths::AbsolutePath::from_path(&entry.backup_path)?),
                reason: "holds the file before the provider change; unwire reads it".to_owned(),
                digest_before: Some(recorded.digest.clone()),
            });
        }
    }
    restore.prune(&emptied)?;
    if surface.kind == DocumentKind::Toml {
        let (mut doc, _) = load_toml_document(&restore.path)?;
        apply_ops_to_toml(&mut doc, &restore.ops)?;
    }
    Ok(UnwirePlan {
        extra_writes,
        extra_removes,
        ops: restore.ops,
        diff: restore.diff,
        warnings,
        surface_id: surface.id.clone(),
        kind: surface.kind,
        path: restore.path.clone(),
        backups,
        restored,
    })
}

/// An error as a preview states a refusal: a validation's own reason, since
/// the conflict around it already says "refused".
fn stated(error: CoreError) -> String {
    match error {
        CoreError::Validation { reason, .. } => reason,
        other => other.to_string(),
    }
}

/// Why an unwire would change nothing, as the preview and the commit both say it.
fn nothing_to_put_back(plan: &UnwirePlan, provider_id: &ProviderId) -> String {
    format!(
        "nothing of provider `{provider_id}` was put back on `{}`: {}",
        plan.surface_id,
        plan.warnings.join("; ")
    )
}

/// Preview unwiring a provider (read-only): what its recorded writes would put back,
/// redacted, and the backups that hold it. One that cannot be planned is unsupported.
pub(crate) fn preview_unwire_provider(
    instance: &Instance,
    adapter: &dyn Adapter,
    provider_id: &ProviderId,
) -> ProviderChangePreview {
    let planned = plan_unwire(instance, adapter, provider_id).and_then(|plan| {
        if plan.ops.is_empty() && plan.extra_writes.is_empty() && plan.extra_removes.is_empty() {
            Err(CoreError::Validation {
                field: "unwire_provider".to_owned(),
                reason: nothing_to_put_back(&plan, provider_id),
            })
        } else {
            Ok(plan)
        }
    });
    match planned {
        Ok(plan) => {
            let extra_files = joined_extra_paths(
                instance.config_root.as_path(),
                &plan.extra_writes,
                &plan.extra_removes,
            );
            ProviderChangePreview {
                surface_id: plan.surface_id,
                path: plan.path,
                edits: plan.diff.lines,
                redacted_fields: plan.diff.redacted,
                warnings: plan.warnings,
                supported: true,
                unsupported_reason: None,
                backups: plan.backups,
                extra_files,
            }
        }
        Err(error) => ProviderChangePreview {
            surface_id: "(none)".to_owned(),
            path: PathBuf::new(),
            edits: Vec::new(),
            redacted_fields: Vec::new(),
            warnings: Vec::new(),
            supported: false,
            unsupported_reason: Some(stated(error)),
            backups: Vec::new(),
            extra_files: Vec::new(),
        },
    }
}

/// Unwire a provider: what its writes replaced goes back, read from the backups
/// now and written through a transaction. The entries put back leave the record.
pub(crate) fn commit_unwire_provider(
    instance: &Instance,
    adapter: &dyn Adapter,
    provider_id: &ProviderId,
    options: &ProviderChangeOptions,
) -> Result<ProviderChangeOutcome> {
    let plan = plan_unwire(instance, adapter, provider_id)?;
    if plan.ops.is_empty() && plan.extra_writes.is_empty() && plan.extra_removes.is_empty() {
        return Err(CoreError::Validation {
            field: "unwire_provider".to_owned(),
            reason: nothing_to_put_back(&plan, provider_id),
        });
    }
    let extra_paths = joined_extra_paths(
        instance.config_root.as_path(),
        &plan.extra_writes,
        &plan.extra_removes,
    );
    let mut actions: Vec<FileAction> = Vec::new();
    let mut expected_snapshot: Option<superai_config::snapshot::Snapshot> = None;
    if !plan.ops.is_empty() {
        let (new_bytes, snapshot) =
            render_surface_bytes(&plan.path, plan.kind, &plan.ops, adapter.id().as_str())?;
        expected_snapshot = Some(snapshot);
        actions.push(FileAction::Write {
            path: plan.path.clone(),
            content: new_bytes,
            kind: engine_kind_for(plan.kind),
        });
    }
    for write in &plan.extra_writes {
        actions.push(FileAction::Write {
            path: crate::paths::join_surface_path(
                instance.config_root.as_path(),
                &write.relative_path,
            ),
            content: write.content.clone(),
            kind: engine_kind_for(write.kind),
        });
    }
    for remove in &plan.extra_removes {
        actions.push(FileAction::RemoveFile {
            path: crate::paths::join_surface_path(instance.config_root.as_path(), remove),
        });
    }
    let mut written = write_transaction(
        "provider-unwire",
        instance,
        actions,
        options,
        plan.path.clone(),
        expected_snapshot.as_ref(),
    )?;
    let forgot = crate::provider_writes::forget(instance, |write| plan.restored.contains(write));
    if let Err(error) = forgot {
        let what = format!(
            "unwire of provider `{provider_id}` on `{}`",
            plan.surface_id
        );
        return Err(written.unrecorded(&plan.path, &what, error));
    }
    let mut warnings = plan.warnings;
    warnings.extend_from_slice(written.warnings());
    Ok(ProviderChangeOutcome {
        applied: plan.diff.lines,
        path: plan.path,
        warnings,
        backups: backup_records(written.backups())?,
        extra_paths,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{HarnessId, InstanceId, InstanceName};
    use crate::paths::AbsolutePath;
    use crate::state::{InstanceOrigin, Isolation, Ownership};

    fn tmp_dir(name: &str) -> PathBuf {
        crate::test_util::temp_dir_unique(&format!("provider-render-{name}"))
    }

    fn instance_in(dir: &std::path::Path, harness: &str, name: &str) -> Instance {
        let config_root = dir.join(name);
        std::fs::create_dir_all(&config_root).unwrap();
        Instance {
            id: InstanceId::new(&format!("id-{name}")).unwrap(),
            name: InstanceName::new(name).unwrap(),
            harness: HarnessId::new(harness).unwrap(),
            config_root: AbsolutePath::from_path(&config_root).unwrap(),
            binary: None,
            wrapper: None,
            isolation: Isolation::RelocatedRoot,
            origin: InstanceOrigin::Created,
            ownership: Ownership::SuperaiCreated,
            template: None,
            created_at: "2026-08-26T12:00:00Z".to_owned(),
            adapter_revision: "0.1.0".to_owned(),
        }
    }

    /// Entry names under an instance root, sorted.
    fn entries_under(instance: &Instance) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(instance.config_root.as_path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A provider that can render for all five fixture harnesses:
    /// `openai_chat` by default plus an anthropic-compatible variant.
    fn universal_provider(id: &str) -> ProviderDefinition {
        let mut def =
            ProviderDefinition::new(ProviderId::new(id).unwrap(), "https://api.example.com/v1");
        def.display_name = "Universal".to_owned();
        def.protocol = Protocol::OpenAiChat;
        def.auth.env_var_names = vec!["UNIVERSAL_API_KEY".to_owned()];
        def.endpoints = vec![crate::provider::EndpointVariant {
            name: "anthropic-compat".to_owned(),
            base_url: "https://api.example.com/anthropic".to_owned(),
            protocols: vec![Protocol::Anthropic],
        }];
        def.model_list = vec![crate::provider::ModelInfo {
            id: "model-a".to_owned(),
            display_name: None,
            status: crate::provider::ModelStatus::Active,
            alias: None,
            health_eligible: true,
            limits: crate::provider::ModelLimits::default(),
            input_modalities: vec![],
            output_modalities: vec![],
            supports_tools: false,
            supports_reasoning: false,
        }];
        def.defaults.default_model = Some("model-a".to_owned());
        def
    }

    #[test]
    fn same_provider_renders_differently_for_five_harnesses() {
        let dir = tmp_dir("five-harnesses");
        let provider = universal_provider("universal-prov");
        let adapters: Vec<Box<dyn Adapter>> = vec![
            Box::new(crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap()),
            Box::new(crate::adapters::codex_cli::CodexCliAdapter::new().unwrap()),
            Box::new(crate::adapters::kimi_code::KimiCodeAdapter::new().unwrap()),
            Box::new(crate::adapters::opencode::OpenCodeAdapter::new().unwrap()),
            Box::new(crate::adapters::zcode::ZcodeAdapter::new().unwrap()),
        ];
        let mut shapes = Vec::new();
        for adapter in &adapters {
            let instance = instance_in(&dir, adapter.id().as_str(), adapter.id().as_str());
            let outcome =
                render_provider_into_adapter(&provider, None, adapter.as_ref(), &instance);
            let RenderOutcome::Supported(render) = outcome else {
                panic!("render failed for {}", adapter.id());
            };
            let selector_summary: Vec<String> = render
                .operations
                .iter()
                .filter_map(|op| match op.selector() {
                    Selector::Key(k) => Some(k.clone()),
                    _ => None,
                })
                .collect();
            shapes.push((render.surface_id.clone(), selector_summary));
        }
        let (claude_surface, claude_sels) = &shapes[0];
        assert_eq!(claude_surface, "settings.json");
        assert!(claude_sels.iter().any(|s| s.contains("BASE_URL")));
        let (codex_surface, codex_sels) = &shapes[1];
        assert_eq!(codex_surface, "config.toml");
        assert!(
            codex_sels
                .iter()
                .any(|s| s == "model_providers.universal-prov")
        );
        assert!(
            codex_sels.iter().any(|s| s == "model_catalog_json"),
            "codex gains the catalog pointer: {codex_sels:?}"
        );
        let (kimi_surface, kimi_sels) = &shapes[2];
        assert_eq!(kimi_surface, "config.toml");
        assert!(kimi_sels.iter().any(|s| s == "providers.universal-prov"));
        assert!(kimi_sels.iter().any(|s| s == "default_model"));
        let (opencode_surface, opencode_sels) = &shapes[3];
        assert_eq!(opencode_surface, "opencode.json");
        assert!(opencode_sels.iter().any(|s| s == "provider.universal-prov"));
        let (zcode_surface, zcode_sels) = &shapes[4];
        assert_eq!(zcode_surface, "config.json");
        assert!(zcode_sels.iter().any(|s| s == "provider"));
        assert!(zcode_sels.iter().any(|s| s == "options"));
        let surface_ids: Vec<&String> = shapes.iter().map(|(s, _)| s).collect();
        assert_eq!(
            surface_ids.len(),
            5,
            "expected five renders, got {surface_ids:?}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn render_operations_carry_owned_keys_and_create_parents() {
        let dir = tmp_dir("owned-keys");
        let provider = universal_provider("owned-prov");
        let adapter = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "owned");
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(&provider, None, &adapter, &instance)
        else {
            panic!("render failed");
        };
        for op in &render.operations {
            assert!(
                !op.owned_keys.is_empty(),
                "every render op declares the surface's owned keys"
            );
            assert!(op.create_parent, "render ops create missing parents");
        }
        let mut value = serde_json::json!({"foreignRoot": {"keep": 1}});
        for op in &render.operations {
            let path = instance.config_root.as_path().join("config.toml");
            superai_config::executor::apply_to_value(&path, &mut value, op).unwrap();
        }
        assert_eq!(
            value.get("foreignRoot").and_then(|v| v.get("keep")),
            Some(&serde_json::json!(1)),
            "foreign keys survive"
        );
        assert!(
            value
                .get("model_providers")
                .and_then(|v| v.get("owned-prov"))
                .is_some()
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn unsupported_harness_and_protocol_return_reason_without_mutation() {
        let dir = tmp_dir("unsupported");
        let provider = universal_provider("unsupported-prov");
        let instance = instance_in(&dir, "generic", "gen");
        // A catalog-row placeholder that declares no provider operation.
        let generic = crate::adapter::GenericAdapter::new(
            HarnessId::new("generic-harness").unwrap(),
            "Generic",
            crate::adapter::ProductStatus::Active,
            "docs/harness-configs/generic.md",
            "2026-08-25",
            crate::state::AdapterSupport::ResearchBlocked,
            "managed backend",
            "docs/harness-configs/generic.md",
        );
        let outcome = render_provider_into_adapter(&provider, None, &generic, &instance);
        let RenderOutcome::Unsupported(reason) = outcome else {
            panic!("expected unsupported");
        };
        assert_eq!(reason.harness, "generic-harness");
        assert!(
            reason
                .reason
                .contains("declares no `configure_provider` operation"),
            "got: {}",
            reason.reason
        );

        let preview = preview_provider_change(
            &instance,
            &generic,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(!preview.supported);
        assert!(
            preview.unsupported_reason.as_deref().is_some_and(|reason| reason
                .contains("declares no `configure_provider` operation")),
            "got: {:?}",
            preview.unsupported_reason
        );
        match commit_provider_change(
            &instance,
            &generic,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        ) {
            Err(CoreError::UnsupportedOperation { operation, .. }) => {
                assert_eq!(operation, "configure_provider");
            }
            Err(other) => panic!("expected UnsupportedOperation, got {other:?}"),
            Ok(outcome) => panic!("the placeholder took a provider: {:?}", outcome.applied),
        }
        assert_eq!(entries_under(&instance), Vec::<String>::new());

        // A harness that owns no provider selector keeps the surface reason.
        let hax = crate::adapters::hax::HaxAdapter::new().unwrap();
        let instance = instance_in(&dir, "hax", "hax");
        let outcome = render_provider_into_adapter(&provider, None, &hax, &instance);
        let RenderOutcome::Unsupported(reason) = outcome else {
            panic!("expected unsupported for hax");
        };
        assert!(
            reason
                .reason
                .contains("no writable provider-owned selectors"),
            "got: {}",
            reason.reason
        );
        let preview = preview_provider_change(
            &instance,
            &hax,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert_eq!(
            preview.unsupported_reason.as_deref(),
            Some(reason.reason.as_str())
        );

        let codex = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let mut anthropic_only = ProviderDefinition::new(
            ProviderId::new("anthropic-only").unwrap(),
            "https://api.anthropic.com",
        );
        anthropic_only.protocol = Protocol::Anthropic;
        let codex_instance = instance_in(&dir, "codex-cli", "codex");
        let outcome = render_provider_into_adapter(&anthropic_only, None, &codex, &codex_instance);
        let RenderOutcome::Unsupported(reason) = outcome else {
            panic!("expected unsupported for anthropic on codex");
        };
        assert!(reason.reason.contains("wire_api"), "got: {}", reason.reason);
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn render_never_emits_secret_values() {
        let dir = tmp_dir("no-secrets");
        let provider = universal_provider("secret-free");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "sf");
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(&provider, None, &adapter, &instance)
        else {
            panic!("render failed");
        };
        let dumped = format!("{render:?}");
        assert!(!dumped.contains("sk-"));
        assert!(!dumped.contains("UNIVERSAL_API_KEY="));
        // The auth reference is a variable NAME only, never a value.
        if let Some(var) = render.auth_env_var.as_deref() {
            assert!(!var.contains('=') && !var.contains("sk-"));
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn commit_adds_provider_preserving_foreign_entries_and_backup() {
        let dir = tmp_dir("add-provider");
        let adapter = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "add");
        let config = instance.config_root.as_path().join("config.toml");
        std::fs::write(
            &config,
            "# user comment\nmodel = \"gpt-4o\"\n\n[model_providers.openai]\nname = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n\n[foreign_root]\nkeep = true\n",
        )
        .unwrap();

        let provider = universal_provider("glm-add");
        let outcome = commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert!(!outcome.applied.is_empty());
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains("[model_providers.glm-add]"), "got: {text}");
        assert!(
            text.contains("[model_providers.openai]"),
            "foreign provider preserved: {text}"
        );
        assert!(
            text.contains("# user comment"),
            "comments preserved: {text}"
        );
        assert!(text.contains("[foreign_root]"), "foreign keys preserved");
        assert!(superai_config::backup::list_backups(&config).is_ok_and(|b| !b.is_empty()));
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn remove_provider_preserves_foreign_and_catches_dangling_defaults() {
        let dir = tmp_dir("remove-provider");
        let adapter = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "remove");
        let config = instance.config_root.as_path().join("config.toml");
        std::fs::write(
            &config,
            "model_provider = \"glm-rm\"\nmodel = \"glm-4.5\"\n\n[model_providers.glm-rm]\nname = \"GLM\"\nbase_url = \"https://api.example.com/v1\"\n\n[model_providers.openai]\nname = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n",
        )
        .unwrap();

        let removed = ProviderId::new("glm-rm").unwrap();
        let err = commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::RemoveProvider {
                provider_id: &removed,
                reassign_to: None,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("dangling default references"), "got: {msg}");
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains("[model_providers.glm-rm]"));

        let next = universal_provider("openai");
        commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::RemoveProvider {
                provider_id: &removed,
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(!text.contains("model_providers.glm-rm"), "got: {text}");
        assert!(text.contains("[model_providers.openai]"));
        assert!(text.contains("model_provider = \"openai\""));
        assert!(
            text.contains("model = \"model-a\""),
            "the hand-on moves `model` to the next provider's default too: {text}"
        );
        assert!(!text.contains("glm-4.5"), "no dangling old model: {text}");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Kimi's `default_model` holds a model slug: removing its writer
    /// without a hand-on dangles, and a hand-on writes the next slug.
    #[test]
    fn kimi_removal_hands_on_the_default_model_slug() {
        let dir = tmp_dir("kimi-hand-on");
        let adapter = crate::adapters::kimi_code::KimiCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "kimi-code", "hand-on");
        let mut old = universal_provider("old-prov");
        old.defaults.default_model = Some("old-model".to_owned());
        old.model_list[0].id = "old-model".to_owned();
        commit_add(&instance, &adapter, &old);
        let config = instance.config_root.as_path().join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(
            text.contains("default_model = \"old-model\""),
            "got: {text}"
        );

        let removed = ProviderId::new("old-prov").unwrap();
        let err = commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::RemoveProvider {
                provider_id: &removed,
                reassign_to: None,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("dangling default"),
            "slug hand-on must be detected: {err}"
        );

        let mut next = universal_provider("next-prov");
        next.defaults.default_model = Some("next-model".to_owned());
        next.model_list[0].id = "next-model".to_owned();
        commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::RemoveProvider {
                provider_id: &removed,
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(
            text.contains("default_model = \"next-model\""),
            "got: {text}"
        );
        assert!(
            !text.contains("default_model = \"next-prov\""),
            "a provider id is not a kimi default_model: {text}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn render_surface_bytes_keeps_commented_yaml_on_a_noop_change() {
        let dir = tmp_dir("yaml-render-noop");
        let path = dir.join("config.yaml");
        let seed = "# user comment\nmodel: glm-4 # pinned\n";
        std::fs::write(&path, seed).unwrap();
        let owned = vec!["model".to_owned()];

        let (bytes, _) = render_surface_bytes(
            &path,
            DocumentKind::Yaml,
            &[set_op("model", serde_json::json!("glm-4"), owned.clone())],
            "goose",
        )
        .unwrap();
        assert_eq!(
            bytes,
            seed.as_bytes(),
            "a no-change render must keep the commented bytes"
        );

        let err = render_surface_bytes(
            &path,
            DocumentKind::Yaml,
            &[set_op("model", serde_json::json!("glm-4.5"), owned)],
            "goose",
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                CoreError::Config(ConfigError::LossyWrite { format: "yaml", .. })
            ),
            "{err}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A provider-map hand-on to a provider with no default model refuses
    /// instead of writing `<next>/`.
    #[test]
    fn provider_map_removal_refuses_a_model_less_reassign() {
        let dir = tmp_dir("map-hand-on");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "hand-on");
        commit_add(&instance, &adapter, &universal_provider("old-prov"));
        let config = instance.config_root.as_path().join("opencode.json");
        let before = std::fs::read_to_string(&config).unwrap();
        assert!(before.contains("\"old-prov/model-a\""), "got: {before}");

        let mut next = universal_provider("next-prov");
        next.defaults.default_model = None;
        let err = commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("old-prov").unwrap(),
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no default model"), "got: {err}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removing the selected Codex provider for a model-less one puts the
    /// user's pre-existing catalog back instead of deleting it.
    #[test]
    fn codex_removal_restores_the_backed_up_user_catalog() {
        let dir = tmp_dir("codex-remove-restore");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "restore");
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        let user_catalog = b"{\"user\":true}\n";
        std::fs::write(&catalog_path, user_catalog).unwrap();
        commit_add(&instance, &cx, &universal_provider("a-prov"));
        assert_ne!(std::fs::read(&catalog_path).unwrap(), user_catalog.to_vec());

        let mut next = universal_provider("b-prov");
        next.model_list = Vec::new();
        commit_provider_change(
            &instance,
            &cx,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("a-prov").unwrap(),
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&catalog_path).unwrap(),
            user_catalog.to_vec(),
            "the backed-up user catalog is restored, not deleted"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removing a missing nested TOML key inserts no empty parent tables;
    /// removing inside an inline table works.
    #[test]
    fn toml_removal_of_missing_keys_is_a_noop_and_inline_removal_works() {
        let mut doc = "a = 1\n".parse::<toml_edit::DocumentMut>().unwrap();
        apply_ops_to_toml(&mut doc, &[remove_op("x.y.z", Vec::new())]).unwrap();
        assert_eq!(doc.to_string(), "a = 1\n", "no empty tables inserted");

        let mut doc = "[a]\nb = 1\n".parse::<toml_edit::DocumentMut>().unwrap();
        apply_ops_to_toml(&mut doc, &[remove_op("a.c.d", Vec::new())]).unwrap();
        assert_eq!(doc.to_string(), "[a]\nb = 1\n");

        let mut doc = "point = { x = 1, y = 2 }\n"
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        apply_ops_to_toml(&mut doc, &[remove_op("point.x", Vec::new())]).unwrap();
        let value = crate::toml_convert::document_to_value(&doc);
        assert_eq!(value["point"], serde_json::json!({"y": 2}));

        let mut doc = "a = { b = { c = 1, d = 2 } }\n"
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        apply_ops_to_toml(&mut doc, &[remove_op("a.b.c", Vec::new())]).unwrap();
        let value = crate::toml_convert::document_to_value(&doc);
        assert_eq!(value["a"]["b"], serde_json::json!({"d": 2}));
    }

    #[test]
    fn toml_load_rejects_invalid_utf8() {
        let dir = tmp_dir("toml-utf8");
        let instance = instance_in(&dir, "codex-cli", "utf8");
        let path = instance.config_root.as_path().join("config.toml");
        std::fs::write(&path, [0xff, 0xfe, b'a', b' ', b'=', b' ', b'1', b'\n']).unwrap();
        let err = load_toml_document(&path).unwrap_err();
        assert!(
            err.to_string().to_ascii_lowercase().contains("utf-8"),
            "got: {err}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A surface edited between render and commit refuses the write.
    #[test]
    fn write_transaction_refuses_a_surface_changed_since_render() {
        let dir = tmp_dir("commit-conflict");
        let instance = instance_in(&dir, "codex-cli", "conflict");
        let path = instance.config_root.as_path().join("config.toml");
        std::fs::write(&path, "model = \"a\"\n").unwrap();
        let rendered = superai_config::snapshot::snapshot(&path);
        std::fs::write(&path, "model = \"foreign\"\n").unwrap();
        let actions = vec![FileAction::Write {
            path: path.clone(),
            content: b"model = \"b\"\n".to_vec(),
            kind: EngineKind::Toml,
        }];
        let Err(err) = write_transaction(
            "provider-change",
            &instance,
            actions,
            &ProviderChangeOptions::default(),
            path.clone(),
            Some(&rendered),
        ) else {
            panic!("a stale snapshot must refuse the write");
        };
        assert!(
            matches!(err, CoreError::ConcurrentModification { .. }),
            "got: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = \"foreign\"\n"
        );

        let fresh = superai_config::snapshot::snapshot(&path);
        write_transaction(
            "provider-change",
            &instance,
            vec![FileAction::Write {
                path: path.clone(),
                content: b"model = \"b\"\n".to_vec(),
                kind: EngineKind::Toml,
            }],
            &ProviderChangeOptions::default(),
            path.clone(),
            Some(&fresh),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "model = \"b\"\n");
        drop(std::fs::remove_dir_all(&dir));
    }
    #[test]
    fn switch_default_model_validates_catalog_and_writes_role() {
        let dir = tmp_dir("switch-model");
        let adapter = crate::adapters::kimi_code::KimiCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "kimi-code", "switch");
        let provider = universal_provider("switch-prov");
        let mut second = provider.clone();
        second.model_list[0].id = "model-b".to_owned();
        let mut provider = provider;
        provider.model_list.push(crate::provider::ModelInfo {
            id: "model-b".to_owned(),
            display_name: None,
            status: crate::provider::ModelStatus::Active,
            alias: Some("alias-b".to_owned()),
            health_eligible: true,
            limits: crate::provider::ModelLimits::default(),
            input_modalities: vec![],
            output_modalities: vec![],
            supports_tools: false,
            supports_reasoning: false,
        });

        let err = commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SwitchDefaultModel {
                provider: &provider,
                model: "no-such-model",
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not found in provider"));

        commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SwitchDefaultModel {
                provider: &provider,
                model: "alias-b",
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        let text =
            std::fs::read_to_string(instance.config_root.as_path().join("config.toml")).unwrap();
        assert!(text.contains("default_model = \"model-b\""), "got: {text}");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn commit_refuses_jsonc_comments_instead_of_stripping() {
        let dir = tmp_dir("jsonc-refusal");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "jsonc");
        let settings = instance.config_root.as_path().join("settings.json");
        let original = b"{\n  // user comment\n  \"foreign\": true\n}\n";
        std::fs::write(&settings, original).unwrap();

        let provider = universal_provider("jsonc-prov");
        let err = commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.to_lowercase().contains("lossy") || msg.contains("jsonc"),
            "got: {msg}"
        );
        assert_eq!(std::fs::read(&settings).unwrap(), original.to_vec());

        // Without comments, the same commit succeeds and preserves foreign keys.
        std::fs::write(&settings, b"{\n  \"foreign\": true\n}\n").unwrap();
        commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        let text = std::fs::read_to_string(&settings).unwrap();
        assert!(text.contains("\"foreign\": true"));
        assert!(text.contains("BASE_URL"));
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn inspect_effective_provider_reads_fresh_and_reports_without_secrets() {
        let dir = tmp_dir("inspect");
        let adapter = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "inspect");
        let config = instance.config_root.as_path().join("config.toml");
        std::fs::write(
            &config,
            "model_provider = \"glm\"\nmodel = \"glm-4.5\"\n\n[model_providers.glm]\nname = \"GLM\"\nbase_url = \"https://open.bigmodel.cn/api/paas/v4\"\n\n[mystery]\nmodel_hint = \"x\"\n",
        )
        .unwrap();
        let providers = crate::provider::load_bundled_providers().unwrap();
        let report = inspect_effective_provider(&instance, &adapter, &providers).unwrap();
        let detected = report.detected_provider.clone().expect("provider detected");
        assert_eq!(detected.id.as_deref(), Some("glm"));
        assert_eq!(detected.protocol, Some(Protocol::OpenAiChat));
        assert!(detected.endpoint.contains("bigmodel"));
        let roles: Vec<&str> = report.model_roles.iter().map(|r| r.role.as_str()).collect();
        assert!(roles.contains(&"model"));
        assert!(roles.contains(&"model_provider"));
        assert_eq!(report.winning_layer.as_deref(), Some("config.toml"));
        assert!(
            !report.unknown_fields.is_empty(),
            "unowned provider-shaped fields are flagged"
        );
        assert_eq!(report.compatibility, CompatVerdict::Compatible);
        let dumped = format!("{report:?}");
        assert!(!dumped.contains("sk-"));
        assert!(
            std::fs::read_to_string(&config).is_ok_and(|t| t.contains("model_provider = \"glm\""))
        );

        // Claude env-key fixture: credential presence without the value.
        let claude = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let claude_instance = instance_in(&dir, "claude-code", "cred");
        let settings = claude_instance.config_root.as_path().join("settings.json");
        std::fs::write(
            &settings,
            r#"{"env": {"ANTHROPIC_BASE_URL": "https://open.bigmodel.cn/api/anthropic", "ANTHROPIC_AUTH_TOKEN": "sk-superai-test-sentinel-12345-fake"}}"#,
        )
        .unwrap();
        let report = inspect_effective_provider(&claude_instance, &claude, &providers).unwrap();
        let cred = report.credential.clone().expect("credential presence");
        assert!(cred.present);
        assert_eq!(cred.source, CredentialSourceKind::ConfigEnvField);
        assert!(cred.selector.contains("AUTH_TOKEN"));
        let dumped = format!("{report:?}");
        assert!(
            !dumped.contains("sk-superai-test-sentinel-12345-fake"),
            "report leaked the secret: {dumped}"
        );
        assert_eq!(
            report.detected_provider.expect("detected").id.as_deref(),
            Some("glm")
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Redaction is decided by field semantics: a secret-typed selector
    /// shows set-ness and length only, in any key format, not just `sk-`.
    #[test]
    fn previews_redact_secret_typed_fields_by_selector() {
        assert!(is_secret_selector("env.ANTHROPIC_AUTH_TOKEN"));
        assert!(is_secret_selector("api_key"));
        assert!(is_secret_selector("providers.glm.api_key"));
        assert!(!is_secret_selector("model"));
        assert!(!is_secret_selector("base_url"));

        let ghp = Value::String("ghp_16charssecretvalue".to_owned());
        let (shown, hidden) = describe_field("env.GITHUB_TOKEN", Some(&ghp));
        assert!(hidden);
        assert!(shown.contains("[REDACTED len="), "shown: {shown}");
        assert!(!shown.contains("ghp_"), "token leaked: {shown}");
        let xoxb = Value::String("xoxb-secret-slack-token".to_owned());
        assert!(!describe_field("api_key", Some(&xoxb)).0.contains("xoxb-"));
        assert_eq!(
            describe_field("model", Some(&Value::String("glm-4".to_owned()))),
            ("glm-4".to_owned(), false)
        );
        assert_eq!(
            describe_field("api_key", None),
            ("(absent)".to_owned(), false)
        );
        // The sk- shape stays redacted even under an innocent selector.
        let sk = Value::String("sk-live-abc123".to_owned());
        assert!(
            !describe_field("model", Some(&sk))
                .0
                .contains("sk-live-abc123")
        );
        // A container may nest a secret its selector does not name.
        let nested = serde_json::json!({"apiKey": "hidden-under-an-innocent-name"});
        assert_eq!(
            describe_field("provider.glm", Some(&nested)),
            ("[REDACTED]".to_owned(), true)
        );
        // A URL can carry its key in the query string.
        let url = Value::String("https://gw.example/v1?api_key=qwertyuiop123&v=4".to_owned());
        assert_eq!(
            describe_field("model_providers.glm.base_url", Some(&url)),
            (
                "https://gw.example/v1?api_key=[REDACTED]&v=4".to_owned(),
                true
            )
        );
        let plain = Value::String("https://api.example.com/v1".to_owned());
        assert_eq!(
            describe_field("model_providers.glm.base_url", Some(&plain)),
            ("https://api.example.com/v1".to_owned(), false)
        );
    }

    #[test]
    fn preview_is_read_only_and_redacted() {
        let dir = tmp_dir("preview");
        let adapter = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "preview");
        let config = instance.config_root.as_path().join("config.toml");
        std::fs::write(&config, "model = \"old-model\"\n").unwrap();
        let provider = universal_provider("preview-prov");
        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(preview.supported);
        assert!(!preview.edits.is_empty());
        for edit in &preview.edits {
            assert!(!edit.contains("sk-"), "edit leaked secret: {edit}");
        }
        assert!(preview.edits.iter().any(|e| e.starts_with("model:")));
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "model = \"old-model\"\n",
            "preview must not write"
        );
        drop(std::fs::remove_dir_all(&dir));
    }
    #[test]
    fn apply_ops_to_toml_refuses_ops_through_scalar_parents() {
        let mut doc = "a = 1\n".parse::<toml_edit::DocumentMut>().unwrap();
        let ops = vec![set_op("a.b", Value::Bool(true), Vec::new())];
        let err = apply_ops_to_toml(&mut doc, &ops).unwrap_err();
        assert!(
            err.to_string().contains("crosses a non-table value"),
            "got: {err}"
        );
        assert_eq!(doc.to_string(), "a = 1\n");

        let mut doc = "a = 1\n".parse::<toml_edit::DocumentMut>().unwrap();
        let ops = vec![remove_op("a.b", Vec::new())];
        let err = apply_ops_to_toml(&mut doc, &ops).unwrap_err();
        assert!(
            err.to_string().contains("crosses a non-table value"),
            "got: {err}"
        );
        assert_eq!(doc.to_string(), "a = 1\n");
    }

    /// A merge into an inline table goes inside it, and only a value fits.
    #[test]
    fn a_nested_merge_writes_inside_an_inline_table_but_only_values() {
        const SEED: &str = "[model_providers.x]\nhttp_headers = { \"X-Trace\" = \"on\" }\n";
        let entry = merge_op(
            "model_providers.x",
            serde_json::json!({ "name": "X" }),
            Vec::new(),
        );

        let headers = merge_op(
            "model_providers.x.http_headers",
            serde_json::json!({ "X-Title": "Codex" }),
            Vec::new(),
        );
        let mut doc = SEED.parse::<toml_edit::DocumentMut>().unwrap();
        apply_ops_to_toml(&mut doc, &[entry.clone(), headers]).unwrap();
        let after = crate::toml_convert::document_to_value(&doc);
        assert_eq!(
            value_at(&after, "model_providers.x.http_headers"),
            Some(&serde_json::json!({ "X-Trace": "on", "X-Title": "Codex" }))
        );
        assert_eq!(
            value_at(&after, "model_providers.x.name"),
            Some(&Value::String("X".to_owned()))
        );

        let nested = merge_op(
            "model_providers.x.http_headers",
            serde_json::json!({ "deep": { "b": "1" } }),
            Vec::new(),
        );
        let mut doc = SEED.parse::<toml_edit::DocumentMut>().unwrap();
        let ops = [nested, entry];
        let err = apply_ops_to_toml(&mut doc, &ops).unwrap_err();
        assert!(
            err.to_string().contains("cannot go inside an inline table"),
            "got: {err}"
        );
        assert_eq!(doc.to_string(), SEED);
    }

    #[test]
    fn commit_refuses_unparseable_yaml_instead_of_resetting() {
        let dir = tmp_dir("yaml-unparseable");
        let adapter = crate::adapters::hermes::HermesAdapter::new().unwrap();
        let instance = instance_in(&dir, "hermes-agent", "yaml-bad");
        let config = instance.config_root.as_path().join("config.yaml");
        let original = b"{ [ this is not yaml";
        std::fs::write(&config, original).unwrap();
        let provider = universal_provider("yaml-bad-prov");
        let err = commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("yaml"), "got: {err}");
        assert_eq!(std::fs::read(&config).unwrap(), original.to_vec());
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn commit_refuses_yaml_sequence_root_instead_of_resetting() {
        let dir = tmp_dir("yaml-sequence");
        let adapter = crate::adapters::hermes::HermesAdapter::new().unwrap();
        let instance = instance_in(&dir, "hermes-agent", "yaml-seq");
        let config = instance.config_root.as_path().join("config.yaml");
        let original = b"- a\n- b\n";
        std::fs::write(&config, original).unwrap();
        let provider = universal_provider("yaml-seq-prov");
        let err = commit_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("root is not an object"),
            "got: {err}"
        );
        assert_eq!(std::fs::read(&config).unwrap(), original.to_vec());
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn inspect_reads_jsonc_comments_and_refuses_broken_jsonc() {
        let dir = tmp_dir("jsonc-inspect");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "jsonc-inspect");
        let settings = instance.config_root.as_path().join("settings.json");
        std::fs::write(
            &settings,
            b"{\n  // user comment\n  \"env\": {\"ANTHROPIC_BASE_URL\": \"https://api.anthropic.com\"}\n}\n",
        )
        .unwrap();
        let providers = crate::provider::bundled_providers().unwrap();
        let report = inspect_effective_provider(&instance, &adapter, providers).unwrap();
        let detected = report
            .detected_provider
            .expect("endpoint visible through comments");
        assert!(detected.endpoint.contains("anthropic"));

        std::fs::write(&settings, b"{ broken").unwrap();
        let err = inspect_effective_provider(&instance, &adapter, providers).unwrap_err();
        assert!(err.to_string().contains("jsonc"), "got: {err}");

        std::fs::write(&settings, b"// only a comment\n/* and a block */\n").unwrap();
        let report = inspect_effective_provider(&instance, &adapter, providers)
            .expect("comments-only jsonc is content-free, not an error");
        assert!(
            report.detected_provider.is_none(),
            "no provider can be detected from comments alone"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn commit_json_yaml_and_toml_output_bytes_are_pinned() {
        let dir = tmp_dir("byte-pins");
        let cc = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let inst = instance_in(&dir, "claude-code", "pin-json");
        commit_provider_change(
            &inst,
            &cc,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("pin-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(inst.config_root.as_path().join("settings.json")).unwrap(),
            "{\n  \"env\": {\n    \"ANTHROPIC_BASE_URL\": \"https://api.example.com/anthropic\"\n  },\n  \"model\": \"model-a\"\n}\n"
        );

        let hermes = crate::adapters::hermes::HermesAdapter::new().unwrap();
        let inst = instance_in(&dir, "hermes-agent", "pin-yaml");
        commit_provider_change(
            &inst,
            &hermes,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("pin-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(inst.config_root.as_path().join("config.yaml")).unwrap(),
            "providers:\n  pin-prov:\n    base_url: https://api.example.com/v1\n    api_key_env: UNIVERSAL_API_KEY\n"
        );

        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let inst = instance_in(&dir, "codex-cli", "pin-toml");
        commit_provider_change(
            &inst,
            &cx,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("pin-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(inst.config_root.as_path().join("config.toml")).unwrap(),
            "model_catalog_json = \"superai-models.json\"\nmodel_provider = \"pin-prov\"\nmodel = \"model-a\"\n\n[model_providers]\n\n[model_providers.pin-prov]\nname = \"Universal\"\nbase_url = \"https://api.example.com/v1\"\nenv_key = \"UNIVERSAL_API_KEY\"\nwire_api = \"chat\"\n"
        );
        drop(std::fs::remove_dir_all(&dir));
    }
    #[test]
    fn commit_rewrite_preserves_foreign_order_bytes_are_pinned() {
        let dir = tmp_dir("rewrite-pins");
        let cc = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let inst = instance_in(&dir, "claude-code", "rw-json");
        let settings = inst.config_root.as_path().join("settings.json");
        std::fs::write(
            &settings,
            b"{\n  \"zebra\": 1,\n  \"foreign\": true,\n  \"alpha\": [1, 2]\n}\n",
        )
        .unwrap();
        commit_provider_change(
            &inst,
            &cc,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("rw-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            "{\n  \"zebra\": 1,\n  \"foreign\": true,\n  \"alpha\": [\n    1,\n    2\n  ],\n  \"env\": {\n    \"ANTHROPIC_BASE_URL\": \"https://api.example.com/anthropic\"\n  },\n  \"model\": \"model-a\"\n}\n",
            "foreign keys keep their original order ahead of appended provider keys"
        );

        let hermes = crate::adapters::hermes::HermesAdapter::new().unwrap();
        let inst = instance_in(&dir, "hermes-agent", "rw-yaml");
        let config = inst.config_root.as_path().join("config.yaml");
        std::fs::write(&config, "zebra: 1\nforeign: true\nalpha:\n  - 1\n  - 2\n").unwrap();
        commit_provider_change(
            &inst,
            &hermes,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("rw-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "zebra: 1\nforeign: true\nalpha:\n- 1\n- 2\nproviders:\n  rw-prov:\n    base_url: https://api.example.com/v1\n    api_key_env: UNIVERSAL_API_KEY\n"
        );

        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let inst = instance_in(&dir, "codex-cli", "rw-toml");
        let config = inst.config_root.as_path().join("config.toml");
        std::fs::write(
            &config,
            "# top comment\nzebra = 1\nforeign = true\n\n[alpha]\nid = 2\n",
        )
        .unwrap();
        commit_provider_change(
            &inst,
            &cx,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("rw-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "# top comment\nzebra = 1\nforeign = true\nmodel_catalog_json = \"superai-models.json\"\nmodel_provider = \"rw-prov\"\nmodel = \"model-a\"\n\n[alpha]\nid = 2\n\n[model_providers]\n\n[model_providers.rw-prov]\nname = \"Universal\"\nbase_url = \"https://api.example.com/v1\"\nenv_key = \"UNIVERSAL_API_KEY\"\nwire_api = \"chat\"\n",
            "toml decor, foreign scalars, and foreign tables survive the rewrite verbatim"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn commit_rewrite_string_escaping_bytes_are_pinned() {
        let dir = tmp_dir("escape-pins");
        let cc = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let inst = instance_in(&dir, "claude-code", "esc-json");
        let settings = inst.config_root.as_path().join("settings.json");
        std::fs::write(
            &settings,
            b"{\n  \"msg\": \"she said \\\"hi\\\" \\\\tab \\u00e9nd\\n\",\n  \"done\": true\n}\n",
        )
        .unwrap();
        commit_provider_change(
            &inst,
            &cc,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("esc-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            "{\n  \"msg\": \"she said \\\"hi\\\" \\\\tab \u{e9}nd\\n\",\n  \"done\": true,\n  \"env\": {\n    \"ANTHROPIC_BASE_URL\": \"https://api.example.com/anthropic\"\n  },\n  \"model\": \"model-a\"\n}\n",
            "quote/backslash/newline stay escaped, non-ASCII stays raw"
        );

        let hermes = crate::adapters::hermes::HermesAdapter::new().unwrap();
        let inst = instance_in(&dir, "hermes-agent", "esc-yaml");
        let config = inst.config_root.as_path().join("config.yaml");
        std::fs::write(
            &config,
            "msg: \"she said \\\"hi\\\" \\ttab \u{e9}nd\"\ndone: true\n",
        )
        .unwrap();
        commit_provider_change(
            &inst,
            &hermes,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("esc-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "msg: \"she said \\\"hi\\\" \\ttab \u{e9}nd\"\ndone: true\nproviders:\n  esc-prov:\n    base_url: https://api.example.com/v1\n    api_key_env: UNIVERSAL_API_KEY\n"
        );

        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let inst = instance_in(&dir, "codex-cli", "esc-toml");
        let config = inst.config_root.as_path().join("config.toml");
        std::fs::write(
            &config,
            "msg = \"she said \\\"hi\\\" \\\\ \u{e9}nd\"\ndone = true\n",
        )
        .unwrap();
        commit_provider_change(
            &inst,
            &cx,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("esc-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "msg = \"she said \\\"hi\\\" \\\\ \u{e9}nd\"\ndone = true\nmodel_catalog_json = \"superai-models.json\"\nmodel_provider = \"esc-prov\"\nmodel = \"model-a\"\n\n[model_providers]\n\n[model_providers.esc-prov]\nname = \"Universal\"\nbase_url = \"https://api.example.com/v1\"\nenv_key = \"UNIVERSAL_API_KEY\"\nwire_api = \"chat\"\n",
            "toml basic-string escapes survive verbatim"
        );

        let inst = instance_in(&dir, "claude-code", "esc-jsonc");
        let settings = inst.config_root.as_path().join("settings.json");
        std::fs::write(&settings, b"{\n  \"done\": true\n}\n").unwrap();
        commit_provider_change(
            &inst,
            &cc,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("esc-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            "{\n  \"done\": true,\n  \"env\": {\n    \"ANTHROPIC_BASE_URL\": \"https://api.example.com/anthropic\"\n  },\n  \"model\": \"model-a\"\n}\n",
            "comment-free jsonc commits through the same writer as json"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The custom-provider entry `OpenCode` reads (opencode.md §1, §3): `npm`,
    /// `name`, and an `options` object holding `baseURL` and `apiKey`.
    #[test]
    fn commit_opencode_entry_bytes_are_pinned() {
        let dir = tmp_dir("opencode-pins");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();

        let inst = instance_in(&dir, "opencode", "pin-fresh");
        commit_provider_change(
            &inst,
            &oc,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("pin-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(inst.config_root.as_path().join("opencode.json")).unwrap(),
            "{\n  \"provider\": {\n    \"pin-prov\": {\n      \"npm\": \"@ai-sdk/openai-compatible\",\n      \"name\": \"Universal\",\n      \"options\": {\n        \"baseURL\": \"https://api.example.com/v1\",\n        \"apiKey\": \"{env:UNIVERSAL_API_KEY}\"\n      }\n    }\n  },\n  \"model\": \"pin-prov/model-a\"\n}\n"
        );

        let inst = instance_in(&dir, "opencode", "pin-rewrite");
        let config = inst.config_root.as_path().join("opencode.json");
        std::fs::write(
            &config,
            r#"{
  "$schema": "https://opencode.ai/config.json",
  "zebra": 1,
  "provider": {
    "openrouter": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "OpenRouter",
      "options": {"baseURL": "https://openrouter.ai/api/v1"},
      "models": {"anthropic/claude-sonnet-4": {"name": "Claude Sonnet 4"}}
    }
  }
}
"#,
        )
        .unwrap();
        commit_provider_change(
            &inst,
            &oc,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("rw-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"zebra\": 1,\n  \"provider\": {\n    \"openrouter\": {\n      \"npm\": \"@ai-sdk/openai-compatible\",\n      \"name\": \"OpenRouter\",\n      \"options\": {\n        \"baseURL\": \"https://openrouter.ai/api/v1\"\n      },\n      \"models\": {\n        \"anthropic/claude-sonnet-4\": {\n          \"name\": \"Claude Sonnet 4\"\n        }\n      }\n    },\n    \"rw-prov\": {\n      \"npm\": \"@ai-sdk/openai-compatible\",\n      \"name\": \"Universal\",\n      \"options\": {\n        \"baseURL\": \"https://api.example.com/v1\",\n        \"apiKey\": \"{env:UNIVERSAL_API_KEY}\"\n      }\n    }\n  },\n  \"model\": \"rw-prov/model-a\"\n}\n",
            "foreign keys and a foreign provider entry survive; the new entry is appended"
        );

        let inst = instance_in(&dir, "opencode", "pin-escape");
        let config = inst.config_root.as_path().join("opencode.json");
        let mut provider = universal_provider("esc-prov");
        provider.display_name = "she said \"hi\" \\tab \u{e9}nd".to_owned();
        commit_provider_change(
            &inst,
            &oc,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "{\n  \"provider\": {\n    \"esc-prov\": {\n      \"npm\": \"@ai-sdk/openai-compatible\",\n      \"name\": \"she said \\\"hi\\\" \\\\tab \u{e9}nd\",\n      \"options\": {\n        \"baseURL\": \"https://api.example.com/v1\",\n        \"apiKey\": \"{env:UNIVERSAL_API_KEY}\"\n      }\n    }\n  },\n  \"model\": \"esc-prov/model-a\"\n}\n",
            "the free-text name keeps JSON escaping; non-ASCII stays raw"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The entry a render leaves for `provider` once the engine applies it.
    fn entry_of(render: &ProviderRender, provider: &ProviderDefinition) -> Value {
        let mut value = Value::Object(serde_json::Map::new());
        let path = std::path::Path::new("(render)");
        for op in &render.operations {
            superai_config::executor::apply_to_value(path, &mut value, op).expect("render applies");
        }
        value["provider"][provider.id.as_str()].clone()
    }

    /// `npm` follows the provider's protocol; an anthropic one is pointed at the
    /// versioned root its package sends `messages` from.
    #[test]
    fn opencode_npm_and_endpoint_follow_the_protocol() {
        let dir = tmp_dir("opencode-npm");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "pkg");
        for (protocol, npm, base_url) in [
            (
                Protocol::OpenAiChat,
                "@ai-sdk/openai-compatible",
                "https://api.example.com/v1",
            ),
            (
                Protocol::OpenAiResponses,
                "@ai-sdk/openai",
                "https://api.example.com/v1",
            ),
            (
                Protocol::Anthropic,
                "@ai-sdk/anthropic",
                "https://api.example.com/anthropic/v1",
            ),
        ] {
            let mut provider = universal_provider("pkg-prov");
            provider.protocol = protocol;
            let RenderOutcome::Supported(render) =
                render_provider_into_adapter(&provider, None, &oc, &instance)
            else {
                panic!("{protocol} did not render")
            };
            let entry = entry_of(&render, &provider);
            assert_eq!(entry["npm"], npm, "{protocol}");
            assert_eq!(entry["options"]["baseURL"], base_url, "{protocol}");
            assert_eq!(entry["name"], "Universal", "{protocol}");
            assert_eq!(
                entry["options"]["apiKey"], "{env:UNIVERSAL_API_KEY}",
                "{protocol}"
            );
            assert!(
                entry.get("apiKey").is_none(),
                "{protocol}: apiKey belongs inside options, got {entry}"
            );
        }
        for protocol in [Protocol::Gemini, Protocol::Other] {
            let mut provider = universal_provider("pkg-prov");
            provider.protocol = protocol;
            let RenderOutcome::Unsupported(reason) =
                render_provider_into_adapter(&provider, None, &oc, &instance)
            else {
                panic!("{protocol} has no documented package to load")
            };
            assert_eq!(reason.protocol, protocol);
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The anthropic package sends `messages` from the root Claude Code appends
    /// `/v1/messages` to, so its base carries that `/v1` once; with a query or fragment, none.
    #[test]
    fn the_anthropic_package_takes_the_versioned_root_as_its_base() {
        let dir = tmp_dir("opencode-anthropic-root");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "root");
        for (endpoint, expected) in [
            (
                "https://api.example.com/anthropic",
                "https://api.example.com/anthropic/v1",
            ),
            (
                "https://api.example.com/anthropic/",
                "https://api.example.com/anthropic/v1",
            ),
            (
                "https://api.example.com/anthropic/v1",
                "https://api.example.com/anthropic/v1",
            ),
            ("https://api.anthropic.com", "https://api.anthropic.com/v1"),
        ] {
            let mut provider = universal_provider("root-prov");
            provider.protocol = Protocol::Anthropic;
            provider.endpoints[0].base_url = endpoint.to_owned();
            let RenderOutcome::Supported(render) =
                render_provider_into_adapter(&provider, None, &oc, &instance)
            else {
                panic!("{endpoint} did not render")
            };
            assert_eq!(
                entry_of(&render, &provider)["options"]["baseURL"],
                expected,
                "{endpoint}"
            );
        }

        let mut queried = universal_provider("root-prov");
        queried.protocol = Protocol::Anthropic;
        queried.endpoints[0].base_url = "https://gw.example.com/anthropic?v=4".to_owned();
        let RenderOutcome::Unsupported(reason) =
            render_provider_into_adapter(&queried, None, &oc, &instance)
        else {
            panic!("a query before the version rendered")
        };
        assert!(
            reason.reason.contains("query or a fragment"),
            "{}",
            reason.reason
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn opencode_entry_without_a_usable_env_var_name_carries_no_api_key() {
        let dir = tmp_dir("opencode-no-key");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "no-key");
        let mut nameless = universal_provider("nameless-prov");
        nameless.auth.env_var_names.clear();
        // A name that closes the `{env:...}` brace would let the harness
        // substitute a second expression, here a file read.
        let mut break_out = universal_provider("breakout-prov");
        break_out.auth.env_var_names = vec!["KEY}{file:/etc/hostname".to_owned()];
        for provider in [&nameless, &break_out] {
            let outcome = commit_provider_change(
                &instance,
                &oc,
                &ProviderChange::AddOrUpdate { provider },
                &ProviderChangeOptions::default(),
            )
            .unwrap();
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|w| w.contains("no usable auth env var name")),
                "{}: {:?}",
                provider.id,
                outcome.warnings
            );
            let config: Value = serde_json::from_str(
                &std::fs::read_to_string(instance.config_root.as_path().join("opencode.json"))
                    .unwrap(),
            )
            .unwrap();
            let entry = &config["provider"][provider.id.as_str()];
            assert_eq!(entry["options"]["baseURL"], "https://api.example.com/v1");
            assert!(
                entry["options"].get("apiKey").is_none() && entry.get("apiKey").is_none(),
                "{}: {entry}",
                provider.id
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The `OpenCode`-family adapters: the one the docs describe, and the two
    /// forks that render the same entry.
    fn provider_map_adapters() -> Vec<Box<dyn Adapter>> {
        vec![
            Box::new(crate::adapters::opencode::OpenCodeAdapter::new().unwrap()),
            Box::new(crate::adapters::kilocode_cli::KilocodeCliAdapter::new().unwrap()),
            Box::new(crate::adapters::mimo::MimoAdapter::new().unwrap()),
        ]
    }

    /// A text the harness would substitute. It carries a marker, so a refusal
    /// that echoes the text can be told from one that names only the field.
    const SUBSTITUTED: &str = "{file:/etc/hostname-sentinel}";

    /// `provider` with `part` holding `SUBSTITUTED`.
    fn with_substituted(mut provider: ProviderDefinition, part: &str) -> ProviderDefinition {
        match part {
            "display name" => provider.display_name = SUBSTITUTED.to_owned(),
            "base URL" => {
                provider.base_url = format!("https://api.example.com/v1?k={SUBSTITUTED}");
            }
            "anthropic endpoint" => {
                provider.protocol = Protocol::Anthropic;
                provider.endpoints[0].base_url = SUBSTITUTED.to_owned();
            }
            "default model" => {
                provider.model_list[0].id = SUBSTITUTED.to_owned();
                provider.defaults.default_model = Some(SUBSTITUTED.to_owned());
            }
            "model id" => {
                let mut second = provider.model_list[0].clone();
                second.id = SUBSTITUTED.to_owned();
                provider.model_list.push(second);
            }
            "model display name" => {
                provider.model_list[0].display_name = Some(SUBSTITUTED.to_owned());
            }
            "value of header `X-Title`" => {
                provider
                    .required_headers
                    .insert("X-Title".to_owned(), SUBSTITUTED.to_owned());
            }
            "header name" => {
                provider
                    .required_headers
                    .insert(SUBSTITUTED.to_owned(), "on".to_owned());
            }
            other => panic!("no provider part {other}"),
        }
        provider
    }

    /// Preview and commit of `change` both refuse under `operation`, naming `part`
    /// and no text of it, and the instance root keeps the entries it had.
    fn assert_refused_everywhere(
        instance: &Instance,
        adapter: &dyn Adapter,
        change: &ProviderChange<'_>,
        operation: &str,
        part: &str,
    ) {
        let before = entries_under(instance);
        let preview = preview_provider_change(instance, adapter, change);
        assert!(
            !preview.supported && preview.edits.is_empty(),
            "{part}: {preview:?}"
        );
        let reason = preview.unsupported_reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains(part) && !reason.contains("sentinel"),
            "{part}: {preview:?}"
        );
        let outcome =
            commit_provider_change(instance, adapter, change, &ProviderChangeOptions::default());
        assert!(
            matches!(
                outcome,
                Err(CoreError::UnsupportedOperation {
                    operation: ref written,
                    reason: ref stated,
                    ..
                }) if written.as_str() == operation && stated.as_str() == reason
            ),
            "{part}: not refused as the preview said: {outcome:?}"
        );
        assert_eq!(
            entries_under(instance),
            before,
            "{part}: something was written"
        );
    }

    /// One part of an entry with substituted text in it, and the part the
    /// refusal names: the anthropic package sends from the provider's base URL.
    const SUBSTITUTED_PARTS: [(&str, &str); 6] = [
        ("display name", "display name"),
        ("base URL", "base URL"),
        ("anthropic endpoint", "base URL"),
        ("default model", "default model"),
        ("value of header `X-Title`", "value of header `X-Title`"),
        ("header name", "header name"),
    ];

    /// The render refuses the entry, naming `part` and no text of it, and so
    /// does every change that would write it.
    fn assert_entry_refused(adapter: &dyn Adapter, instance: &Instance, shape: &str, part: &str) {
        let provider = with_substituted(universal_provider("sub-prov"), shape);
        let RenderOutcome::Unsupported(refusal) =
            render_provider_into_adapter(&provider, None, adapter, instance)
        else {
            panic!("{}: {part} rendered", adapter.id())
        };
        assert_eq!(refusal.harness, adapter.id().as_str());
        assert_eq!(refusal.protocol, provider.protocol);
        assert!(
            refusal.reason.contains(part)
                && refusal.reason.contains("`{env:...}` or `{file:...}`")
                && !refusal.reason.contains("sentinel"),
            "{}: {part}: {}",
            adapter.id(),
            refusal.reason
        );
        assert_refused_everywhere(
            instance,
            adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            "add_or_update_provider",
            part,
        );
    }

    /// No part of a provider entry may carry `{env:NAME}` or `{file:path}`
    /// (opencode.md §1); render, preview and commit refuse, naming only the part.
    #[test]
    fn a_provider_entry_refuses_text_the_harness_would_substitute() {
        let dir = tmp_dir("map-substituted");
        for adapter in provider_map_adapters() {
            for (shape, part) in SUBSTITUTED_PARTS {
                let instance = instance_in(&dir, adapter.id().as_str(), "substituted");
                assert_entry_refused(adapter.as_ref(), &instance, shape, part);
            }
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A brace the harness gives no meaning is none of the render's business,
    /// while an opening left unclosed and another case are still refused.
    #[test]
    fn only_what_the_harness_substitutes_is_refused() {
        let dir = tmp_dir("map-substituted-shapes");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "shapes");
        for name in [
            "{env:",
            "{FILE:/etc/hostname-sentinel}",
            "a {Env:HOME-sentinel} name",
        ] {
            let mut provider = universal_provider("sub-prov");
            provider.display_name = name.to_owned();
            let RenderOutcome::Unsupported(refusal) =
                render_provider_into_adapter(&provider, None, &oc, &instance)
            else {
                panic!("{name:?} rendered")
            };
            assert!(
                refusal.reason.contains("display name") && !refusal.reason.contains("sentinel"),
                "{name:?}: {}",
                refusal.reason
            );
        }

        let mut braced = universal_provider("sub-prov");
        braced.display_name = "{draft} model".to_owned();
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(&braced, None, &oc, &instance)
        else {
            panic!("a plain brace was refused")
        };
        assert_eq!(entry_of(&render, &braced)["name"], "{draft} model");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `model` and `models` take free text too: a model switched to or listed,
    /// and a default handed on by a removal, are refused; the file does not move.
    #[test]
    fn a_model_switch_a_model_list_and_a_handed_on_default_refuse_substituted_text() {
        let dir = tmp_dir("map-substituted-model");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let an_instance = |name: &str| instance_in(&dir, "opencode", name);

        let instance = an_instance("switch");
        let provider = with_substituted(universal_provider("sub-prov"), "model id");
        commit_add(&instance, &oc, &provider);
        let config = instance.config_root.as_path().join("opencode.json");
        let before = std::fs::read_to_string(&config).unwrap();
        assert_refused_everywhere(
            &instance,
            &oc,
            &ProviderChange::SwitchDefaultModel {
                provider: &provider,
                model: SUBSTITUTED,
            },
            "switch_default_model",
            "model id",
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);

        for (shape, part) in [
            ("model id", "model id"),
            ("model display name", "model display name"),
        ] {
            let instance = an_instance("list");
            commit_add(&instance, &oc, &listed_provider("list-prov"));
            let config = instance.config_root.as_path().join("opencode.json");
            let before = std::fs::read_to_string(&config).unwrap();
            let substituted = with_substituted(listed_provider("list-prov"), shape);
            assert_refused_everywhere(
                &instance,
                &oc,
                &ProviderChange::SyncModelList {
                    provider: &substituted,
                },
                "sync_model_list",
                part,
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), before, "{part}");
        }

        let instance = an_instance("hand-on");
        commit_add(&instance, &oc, &universal_provider("old-prov"));
        let config = instance.config_root.as_path().join("opencode.json");
        let before = std::fs::read_to_string(&config).unwrap();
        let removed = ProviderId::new("old-prov").unwrap();
        let next = with_substituted(universal_provider("sub-prov"), "default model");
        assert_refused_everywhere(
            &instance,
            &oc,
            &ProviderChange::RemoveProvider {
                provider_id: &removed,
                reassign_to: Some(&next),
            },
            "remove_provider",
            "default model",
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `universal_provider("hdr-prov")` with one required and one optional
    /// static header; the fixture is a valid definition.
    fn provider_with_headers() -> ProviderDefinition {
        let mut provider = universal_provider("hdr-prov");
        provider
            .required_headers
            .insert("X-Title".to_owned(), "superai".to_owned());
        provider.optional_headers.insert(
            "HTTP-Referer".to_owned(),
            "https://yourapp.example".to_owned(),
        );
        provider.validate().expect("a valid definition");
        provider
    }

    /// A provider's static headers ride a provider-map entry as `options.headers`
    /// (opencode.md §1, §3), required ones first, in every harness that takes it.
    #[test]
    fn opencode_entry_carries_the_static_headers_of_its_provider() {
        let dir = tmp_dir("opencode-headers");
        let provider = provider_with_headers();
        let headers = serde_json::json!({
            "X-Title": "superai",
            "HTTP-Referer": "https://yourapp.example"
        });

        for adapter in provider_map_adapters() {
            let instance = instance_in(&dir, adapter.id().as_str(), "fresh");
            let outcome = commit_add(&instance, adapter.as_ref(), &provider);
            let after = load_surface_value(&outcome.path, DocumentKind::Jsonc)
                .unwrap()
                .unwrap();
            assert_eq!(
                after["provider"]["hdr-prov"]["options"]["headers"],
                headers,
                "{}",
                adapter.id()
            );
        }

        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "pinned");
        let outcome = commit_add(&instance, &oc, &provider);
        let config = instance.config_root.as_path().join("opencode.json");
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "{\n  \"provider\": {\n    \"hdr-prov\": {\n      \"npm\": \"@ai-sdk/openai-compatible\",\n      \"name\": \"Universal\",\n      \"options\": {\n        \"baseURL\": \"https://api.example.com/v1\",\n        \"apiKey\": \"{env:UNIVERSAL_API_KEY}\",\n        \"headers\": {\n          \"X-Title\": \"superai\",\n          \"HTTP-Referer\": \"https://yourapp.example\"\n        }\n      }\n    }\n  },\n  \"model\": \"hdr-prov/model-a\"\n}\n"
        );
        assert_eq!(
            outcome.applied,
            [
                "provider.hdr-prov.npm: (absent) -> @ai-sdk/openai-compatible",
                "provider.hdr-prov.name: (absent) -> Universal",
                "provider.hdr-prov: keeps (none)",
                "provider.hdr-prov.options.baseURL: (absent) -> https://api.example.com/v1",
                "provider.hdr-prov.options.apiKey: (absent) -> [REDACTED len=23]",
                "provider.hdr-prov.options: keeps (none)",
                "provider.hdr-prov.options.headers.X-Title: (absent) -> superai",
                "provider.hdr-prov.options.headers.HTTP-Referer: (absent) -> https://yourapp.example",
                "provider.hdr-prov.options.headers: keeps (none)",
                "model: (absent) -> hdr-prov/model-a",
            ]
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The provider's headers merge into the user's `options.headers`, winning
    /// where both declare one; `options` keeps the rest; a rerun rewrites nothing.
    #[test]
    fn opencode_headers_merge_beside_the_users_own() {
        let dir = tmp_dir("opencode-headers-merge");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let provider = provider_with_headers();
        let instance = instance_in(&dir, "opencode", "merge");
        let config = instance.config_root.as_path().join("opencode.json");
        std::fs::write(
            &config,
            r#"{
  "provider": {
    "hdr-prov": {
      "options": {
        "baseURL": "https://old.example.com/v1",
        "headers": {"X-Trace": "on", "X-Title": "Mine"},
        "timeout": 60000
      }
    }
  }
}
"#,
        )
        .unwrap();

        let outcome = commit_add(&instance, &oc, &provider);
        for line in [
            "provider.hdr-prov.options.headers: keeps X-Trace",
            "provider.hdr-prov.options.headers.X-Title: Mine -> superai",
            "provider.hdr-prov.options: keeps timeout",
        ] {
            assert!(
                outcome.applied.iter().any(|written| written == line),
                "{line}: {:?}",
                outcome.applied
            );
        }
        let first = std::fs::read_to_string(&config).unwrap();
        let after: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(
            after["provider"]["hdr-prov"]["options"],
            serde_json::json!({
                "baseURL": "https://api.example.com/v1",
                "headers": {
                    "HTTP-Referer": "https://yourapp.example",
                    "X-Trace": "on",
                    "X-Title": "superai"
                },
                "timeout": 60000,
                "apiKey": "{env:UNIVERSAL_API_KEY}"
            })
        );
        commit_add(&instance, &oc, &provider);
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            first,
            "a second commit rewrites nothing"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The write path checks each header itself, so a definition that never
    /// went through `validate` puts no refused header into an entry.
    #[test]
    fn a_refused_header_stops_a_provider_map_change() {
        let dir = tmp_dir("opencode-header-guard");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "guard");
        for (name, value) in [
            ("X-Custom", "sk-guardvalue-abcdefghijklmnopqrst"),
            ("X.Title", "guardvalue-dotted-9f3a"),
            ("Authorization", "guardvalue-named-9f3a"),
            ("X-Title", "${ENV:guardvalue}"),
        ] {
            let mut provider = universal_provider("guard-prov");
            provider
                .required_headers
                .insert(name.to_owned(), value.to_owned());
            let RenderOutcome::Unsupported(refusal) =
                render_provider_into_adapter(&provider, None, &oc, &instance)
            else {
                panic!("{name:?} with {value:?} rendered")
            };
            assert!(
                !format!("{refusal:?}").contains("guardvalue"),
                "{name:?}: {refusal:?}"
            );
            assert_refused_everywhere(
                &instance,
                &oc,
                &ProviderChange::AddOrUpdate {
                    provider: &provider,
                },
                "add_or_update_provider",
                "header",
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Every file a declared resolver of `adapter` names under the wrapper's
    /// own environment.
    fn files_the_wrapper_points_at(
        adapter: &dyn Adapter,
        env: &[(String, String)],
    ) -> Vec<PathBuf> {
        adapter
            .config_surfaces()
            .iter()
            .filter_map(|surface| surface.path_resolver.linux.as_deref())
            .map(|hint| {
                env.iter().fold(hint.to_owned(), |hint, (name, value)| {
                    hint.replace(&format!("${name}"), value)
                })
            })
            .map(PathBuf::from)
            .collect()
    }

    /// A provider change lands where the wrapper points the harness: a declared
    /// resolver under the wrapper's environment names the file, the MCP dest too.
    #[test]
    fn a_provider_change_lands_where_the_wrapper_points_the_harness() {
        let dir = tmp_dir("where-the-harness-reads");
        let provider = universal_provider("placed-prov");
        for adapter in provider_map_adapters() {
            let instance = instance_in(&dir, adapter.id().as_str(), "placed");
            let env = adapter
                .plan_wrapper(&instance)
                .expect("the harness plans a wrapper")
                .env_vars;
            let written = commit_add(&instance, adapter.as_ref(), &provider).path;
            assert!(written.is_file(), "{}", adapter.id());
            let pointed = files_the_wrapper_points_at(adapter.as_ref(), &env);
            assert!(
                pointed.contains(&written),
                "{}: the change wrote {}; under {env:?} the resolvers name {pointed:?}",
                adapter.id(),
                written.display()
            );
            let decl = adapter.mcp_decl().expect("the family declares an MCP dest");
            assert_eq!(
                instance.config_root.as_path().join(&decl.dest_file),
                written,
                "{}",
                adapter.id()
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The `OpenCode` forks share the entry shape, each in a user-scope file
    /// (kilocode-cli.md §2): Kilo CLI resolves `{env:VAR}` in no project file.
    #[test]
    fn opencode_forks_render_the_same_entry_in_a_user_scope_file() {
        let dir = tmp_dir("opencode-forks");
        let adapters = provider_map_adapters();
        let provider = universal_provider("fork-prov");
        let mut entries = Vec::new();
        for adapter in &adapters {
            let instance = instance_in(&dir, adapter.id().as_str(), "fork");
            let RenderOutcome::Supported(render) =
                render_provider_into_adapter(&provider, None, adapter.as_ref(), &instance)
            else {
                panic!("{} did not render", adapter.id())
            };
            let surface = adapter
                .config_surfaces()
                .into_iter()
                .find(|s| s.id == render.surface_id)
                .expect("rendered surface is declared");
            assert_eq!(
                surface.scope,
                crate::adapter::ConfigScope::User,
                "{} must not take the entry in a project file",
                adapter.id()
            );
            entries.push(entry_of(&render, &provider));
        }
        assert!(
            entries.windows(2).all(|pair| pair[0] == pair[1]),
            "forks diverged: {entries:?}"
        );
        assert_eq!(entries[0]["npm"], "@ai-sdk/openai-compatible");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// continue-dev, copilot-cli and junie-cli own a `provider` selector that
    /// is not a provider map, and kilo-code names its file by a label. None
    /// declares a shape, so each refuses the entry.
    #[test]
    fn harnesses_without_a_declared_shape_refuse_provider_changes() {
        let dir = tmp_dir("no-shape");
        let adapters: Vec<Box<dyn Adapter>> = vec![
            Box::new(crate::adapters::continue_dev::ContinueDevAdapter::new().unwrap()),
            Box::new(crate::adapters::copilot_cli::CopilotCliAdapter::new().unwrap()),
            Box::new(crate::adapters::junie::JunieAdapter::new().unwrap()),
            Box::new(crate::adapters::kilo::KiloAdapter::new().unwrap()),
        ];
        let provider = universal_provider("shapeless-prov");
        for adapter in &adapters {
            let instance = instance_in(&dir, adapter.id().as_str(), "refuse");
            let RenderOutcome::Unsupported(reason) =
                render_provider_into_adapter(&provider, None, adapter.as_ref(), &instance)
            else {
                panic!("{} rendered without a declared shape", adapter.id())
            };
            assert!(
                reason.reason.contains("declares no provider shape"),
                "{}: {}",
                adapter.id(),
                reason.reason
            );
            let preview = preview_provider_change(
                &instance,
                adapter.as_ref(),
                &ProviderChange::AddOrUpdate {
                    provider: &provider,
                },
            );
            assert!(!preview.supported, "{}", adapter.id());
            assert_eq!(preview.surface_id, "(none)", "{}", adapter.id());
            assert!(preview.edits.is_empty(), "{}", adapter.id());
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A table-strategy harness, a file of its own with an entry `glm`, two ids
    /// the engine does not reproduce verbatim, and whether it takes a model list.
    struct AlienIdCase {
        adapter: Box<dyn Adapter>,
        seed: &'static str,
        // One names a key inside `glm` once the selector is split; one trims to `glm`.
        ids: [&'static str; 2],
        lists_models: bool,
    }

    fn alien_id_cases() -> [AlienIdCase; 4] {
        [
            AlienIdCase {
                adapter: Box::new(crate::adapters::codex_cli::CodexCliAdapter::new().unwrap()),
                seed: "[model_providers.glm]\nname = \"GLM\"\nbase_url = \"https://api.example.com/v1\"\nhttp_headers = { \"X-Trace\" = \"on\" }\n",
                ids: ["glm.http_headers", " glm"],
                lists_models: false,
            },
            AlienIdCase {
                adapter: Box::new(crate::adapters::kimi_code::KimiCodeAdapter::new().unwrap()),
                seed: "[providers.glm]\nbase_url = \"https://api.example.com/v1\"\n",
                ids: ["glm.base_url", "glm\u{a0}"],
                lists_models: false,
            },
            AlienIdCase {
                adapter: Box::new(crate::adapters::hermes::HermesAdapter::new().unwrap()),
                seed: "providers:\n  glm:\n    base_url: https://api.example.com/v1\n",
                ids: ["glm.base_url", "\u{3000}glm"],
                lists_models: false,
            },
            AlienIdCase {
                adapter: Box::new(crate::adapters::opencode::OpenCodeAdapter::new().unwrap()),
                seed: r#"{"provider": {"glm": {"npm": "@ai-sdk/openai-compatible", "options": {"baseURL": "https://api.example.com/v1"}}}}"#,
                ids: ["glm.options", " glm"],
                lists_models: true,
            },
        ]
    }

    /// Render under `provider` is refused with the entry-name reason, the preview
    /// is unsupported, and the file at `target` still reads `seed`.
    fn assert_no_render(
        instance: &Instance,
        adapter: &dyn Adapter,
        provider: &ProviderDefinition,
        target: &std::path::Path,
        seed: &str,
    ) {
        let RenderOutcome::Unsupported(reason) =
            render_provider_into_adapter(provider, None, adapter, instance)
        else {
            panic!(
                "{}: rendered under {:?}",
                adapter.id(),
                provider.id.as_str()
            )
        };
        assert!(
            reason.reason.contains("cannot be an entry name"),
            "{}: {}",
            adapter.id(),
            reason.reason
        );
        let preview =
            preview_provider_change(instance, adapter, &ProviderChange::AddOrUpdate { provider });
        assert!(
            !preview.supported && preview.edits.is_empty(),
            "{}: {preview:?}",
            adapter.id()
        );
        assert_eq!(std::fs::read_to_string(target).unwrap(), seed);
    }

    /// `change` is refused before any operation, by the preview and by the
    /// commit, and the file at `target` still reads `seed`.
    fn assert_no_change(
        instance: &Instance,
        adapter: &dyn Adapter,
        change: &ProviderChange<'_>,
        target: &std::path::Path,
        seed: &str,
    ) {
        let preview = preview_provider_change(instance, adapter, change);
        assert!(
            preview.edits.is_empty()
                && preview
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("cannot be an entry name")),
            "{change:?}: {preview:?}"
        );
        assert!(
            matches!(
                commit_provider_change(instance, adapter, change, &ProviderChangeOptions::default()),
                Err(CoreError::Validation { field, .. }) if field == "provider"
            ),
            "{change:?} committed"
        );
        assert_eq!(
            std::fs::read_to_string(target).unwrap(),
            seed,
            "{change:?}: `glm` and its keys stay"
        );
    }

    /// The engine splits a selector on dots and trims each part, so an id it does
    /// not reproduce as one part is refused by every table strategy: nothing renders.
    #[test]
    fn an_id_the_engine_would_not_reproduce_renders_on_no_table_strategy() {
        let dir = tmp_dir("alien-id-render");
        for case in alien_id_cases() {
            let adapter = case.adapter.as_ref();
            let instance = instance_in(&dir, adapter.id().as_str(), "alien");
            for id in case.ids {
                let provider = universal_provider(id);
                let target = preview_provider_change(
                    &instance,
                    adapter,
                    &ProviderChange::AddOrUpdate {
                        provider: &provider,
                    },
                )
                .path;
                std::fs::write(&target, case.seed).unwrap();
                assert_no_render(&instance, adapter, &provider, &target, case.seed);
            }
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A removal under `provider`'s id, and a model list where the harness takes
    /// one, is refused before any operation; the file at `target` still reads `seed`.
    fn assert_removes_nothing(
        instance: &Instance,
        adapter: &dyn Adapter,
        provider: &ProviderDefinition,
        lists_models: bool,
        target: &std::path::Path,
        seed: &str,
    ) {
        assert_no_change(
            instance,
            adapter,
            &ProviderChange::RemoveProvider {
                provider_id: &provider.id,
                reassign_to: None,
            },
            target,
            seed,
        );
        if lists_models {
            assert_no_change(
                instance,
                adapter,
                &ProviderChange::SyncModelList { provider },
                target,
                seed,
            );
        }
    }

    /// A removal or a model list under such an id is refused before any operation
    /// is built, so the entry the id would have reached stays as it was.
    #[test]
    fn an_id_the_engine_would_not_reproduce_removes_nothing() {
        let dir = tmp_dir("alien-id-removal");
        for case in alien_id_cases() {
            let adapter = case.adapter.as_ref();
            let instance = instance_in(&dir, adapter.id().as_str(), "alien");
            for id in case.ids {
                let provider = universal_provider(id);
                let target = preview_provider_change(
                    &instance,
                    adapter,
                    &ProviderChange::AddOrUpdate {
                        provider: &provider,
                    },
                )
                .path;
                std::fs::write(&target, case.seed).unwrap();
                assert_removes_nothing(
                    &instance,
                    adapter,
                    &provider,
                    case.lists_models,
                    &target,
                    case.seed,
                );
            }
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An id the engine reproduces as one part lands in an entry of its own, where
    /// the applied lines say it does.
    #[test]
    fn an_id_the_engine_reproduces_names_an_entry_of_its_own() {
        let dir = tmp_dir("own-entry-id");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let seed = r#"{"provider": {"glm": {"npm": "@ai-sdk/openai-compatible"}}}"#;
        for id in ["my-gateway", "my_gateway", "a b", "prov-δelta", "glm2"] {
            let instance = instance_in(&dir, "opencode", "own");
            let config = instance.config_root.as_path().join("opencode.json");
            std::fs::write(&config, seed).unwrap();
            let outcome = commit_add(&instance, &oc, &universal_provider(id));
            let after: Value =
                serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
            assert_eq!(
                after["provider"][id]["npm"], "@ai-sdk/openai-compatible",
                "{id:?}: {after}"
            );
            assert_eq!(
                after["provider"]["glm"],
                serde_json::json!({"npm": "@ai-sdk/openai-compatible"})
            );
            assert_eq!(
                after["provider"].as_object().unwrap().len(),
                2,
                "{id:?}: {after}"
            );
            assert!(
                outcome.applied.iter().any(|line| line
                    == &format!("provider.{id}.npm: (absent) -> @ai-sdk/openai-compatible")),
                "{id:?}: {:?}",
                outcome.applied
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn inspect_detects_an_opencode_entry_through_its_options_base_url() {
        let dir = tmp_dir("inspect-opencode");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "inspect");
        std::fs::write(
            instance.config_root.as_path().join("opencode.jsonc"),
            "{\n  // user comment\n  \"provider\": {\n    \"anthropic\": {\n      \"options\": { \"baseURL\": \"https://api.anthropic.com\" }\n    }\n  }\n}\n",
        )
        .unwrap();
        let providers = crate::provider::bundled_providers().unwrap();
        let report = inspect_effective_provider(&instance, &oc, providers).unwrap();
        assert_eq!(
            report.detected_provider.expect("detected").id.as_deref(),
            Some("anthropic")
        );
        assert_eq!(report.winning_layer.as_deref(), Some("opencode.jsonc"));
        assert_eq!(report.compatibility, CompatVerdict::Compatible);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An entry already on disk can hold a literal key. The leaf's name
    /// hides it from the preview and the applied edits whatever its shape,
    /// and the preview names the leaf it hid.
    #[test]
    fn preview_and_commit_hide_a_key_nested_in_an_existing_entry() {
        let dir = tmp_dir("nested-key");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "nested");
        let sentinel = "not-shaped-like-a-key-sentinel-12345";
        std::fs::write(
            instance.config_root.as_path().join("opencode.json"),
            format!(r#"{{"provider": {{"pin-prov": {{"options": {{"apiKey": "{sentinel}"}}}}}}}}"#),
        )
        .unwrap();
        let provider = universal_provider("pin-prov");
        let preview = preview_provider_change(
            &instance,
            &oc,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(preview.supported);
        assert!(
            preview
                .edits
                .iter()
                .any(|e| e.starts_with("provider.pin-prov.options.apiKey: [REDACTED")),
            "{:?}",
            preview.edits
        );
        assert_eq!(
            preview.redacted_fields,
            ["provider.pin-prov.options.apiKey"]
        );
        assert!(
            !format!("{preview:?}").contains(sentinel),
            "preview leaked the key: {preview:?}"
        );
        let outcome = commit_provider_change(
            &instance,
            &oc,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert!(
            !format!("{outcome:?}").contains(sentinel),
            "outcome leaked the key: {outcome:?}"
        );

        // zcode keeps its key in a single `options` object that removal clears.
        let zc = crate::adapters::zcode::ZcodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "zcode", "nested");
        std::fs::write(
            instance.config_root.as_path().join("config.json"),
            format!(r#"{{"provider": "z-prov", "options": {{"apiKey": "{sentinel}"}}}}"#),
        )
        .unwrap();
        let preview = preview_provider_change(
            &instance,
            &zc,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("z-prov").unwrap(),
                reassign_to: None,
            },
        );
        assert!(preview.supported);
        assert!(
            preview
                .edits
                .iter()
                .any(|e| e == "options: [REDACTED] -> (removed)"),
            "{:?}",
            preview.edits
        );
        assert_eq!(preview.redacted_fields, ["options"]);
        assert!(
            !format!("{preview:?}").contains(sentinel),
            "removal preview leaked the key: {preview:?}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A key can ride inside the endpoint already on disk; the preview hides
    /// it and names the leaf.
    #[test]
    fn preview_hides_a_key_carried_in_an_existing_base_url_query() {
        let dir = tmp_dir("url-query-key");
        let adapter = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "url-query");
        std::fs::write(
            instance.config_root.as_path().join("config.toml"),
            "[model_providers.glm]\nbase_url = \"https://gw.example.com/v1?api_key=querysentinel98765&v=4\"\n",
        )
        .unwrap();
        let provider = universal_provider("glm");
        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(preview.supported);
        assert!(
            !format!("{preview:?}").contains("querysentinel98765"),
            "preview leaked the key: {preview:?}"
        );
        assert!(
            preview.edits.iter().any(|line| line
                == "model_providers.glm.base_url: https://gw.example.com/v1?api_key=[REDACTED]&v=4 -> https://api.example.com/v1"),
            "{:?}",
            preview.edits
        );
        assert_eq!(preview.redacted_fields, ["model_providers.glm.base_url"]);
        drop(std::fs::remove_dir_all(&dir));
    }

    fn commit_add(
        instance: &Instance,
        adapter: &dyn Adapter,
        provider: &ProviderDefinition,
    ) -> ProviderChangeOutcome {
        commit_provider_change(
            instance,
            adapter,
            &ProviderChange::AddOrUpdate { provider },
            &ProviderChangeOptions::default(),
        )
        .expect("provider change commits")
    }

    /// A re-render merges into an entry superai owns: the keys the user put
    /// inside it and their comments stay, and a second commit writes the
    /// same bytes.
    #[test]
    fn rerender_merges_into_an_owned_codex_entry_and_is_stable() {
        let dir = tmp_dir("rerender-codex");
        let adapter = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "rerender");
        let config = instance.config_root.as_path().join("config.toml");
        std::fs::write(
            &config,
            r#"# top comment
model = "gpt-4o"

[model_providers.glm]
# retry budget, tuned by hand
request_max_retries = 7
# endpoint an earlier render wrote
base_url = "https://old.example.com/api"
name = "Old name"
http_headers = { "X-Trace" = "on" }
"#,
        )
        .unwrap();
        let provider = universal_provider("glm");

        let outcome = commit_add(&instance, &adapter, &provider);
        assert!(
            outcome
                .applied
                .iter()
                .any(|line| line == "model_providers.glm: keeps request_max_retries, http_headers"),
            "{:?}",
            outcome.applied
        );
        let first = std::fs::read_to_string(&config).unwrap();
        assert_eq!(
            first,
            r#"# top comment
model = "model-a"
model_catalog_json = "superai-models.json"
model_provider = "glm"

[model_providers.glm]
# retry budget, tuned by hand
request_max_retries = 7
# endpoint an earlier render wrote
base_url = "https://api.example.com/v1"
name = "Universal"
http_headers = { "X-Trace" = "on" }
env_key = "UNIVERSAL_API_KEY"
wire_api = "chat"
"#,
            "modelled keys change in place, the rest of the entry stays where it was"
        );
        assert!(
            superai_config::backup::list_backups(&config).is_ok_and(|backups| !backups.is_empty()),
            "a re-render backs up the file it rewrites"
        );

        commit_add(&instance, &adapter, &provider);
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            first,
            "a second commit rewrites nothing"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A provider's static headers ride a Codex entry as its `http_headers`
    /// table (codex-cli.md §1); a provider that declares none gets neither.
    #[test]
    fn codex_entry_carries_the_static_headers_of_its_provider() {
        let dir = tmp_dir("codex-headers");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let mut provider = universal_provider("hdr-prov");
        provider.required_headers.insert(
            "HTTP-Referer".to_owned(),
            "https://yourapp.example".to_owned(),
        );
        provider
            .optional_headers
            .insert("X-Title".to_owned(), "Codex".to_owned());

        let instance = instance_in(&dir, "codex-cli", "fresh");
        let outcome = commit_add(&instance, &cx, &provider);
        let config = instance.config_root.as_path().join("config.toml");
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "model_catalog_json = \"superai-models.json\"\nmodel_provider = \"hdr-prov\"\nmodel = \"model-a\"\n\n[model_providers]\n\n[model_providers.hdr-prov]\nname = \"Universal\"\nbase_url = \"https://api.example.com/v1\"\nenv_key = \"UNIVERSAL_API_KEY\"\nwire_api = \"chat\"\n\n[model_providers.hdr-prov.http_headers]\nHTTP-Referer = \"https://yourapp.example\"\nX-Title = \"Codex\"\n"
        );
        let after = load_surface_value(&config, DocumentKind::Toml)
            .unwrap()
            .expect("the file still parses");
        assert_eq!(
            after["model_providers"]["hdr-prov"],
            serde_json::json!({
                "name": "Universal",
                "base_url": "https://api.example.com/v1",
                "env_key": "UNIVERSAL_API_KEY",
                "wire_api": "chat",
                "http_headers": {
                    "HTTP-Referer": "https://yourapp.example",
                    "X-Title": "Codex",
                },
            })
        );
        assert!(
            outcome
                .applied
                .iter()
                .any(|line| line
                    == "model_providers.hdr-prov.http_headers.X-Title: (absent) -> Codex"),
            "{:?}",
            outcome.applied
        );

        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        assert_eq!(outcome.extra_paths, vec![catalog_path.clone()]);
        let catalog: Value =
            serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        assert_eq!(catalog["models"][0]["slug"], "model-a");
        assert_eq!(catalog["models"][0]["display_name"], "model-a");
        assert_eq!(
            catalog["models"][0]["input_modalities"],
            serde_json::json!(["text"])
        );
        assert!(catalog["models"][0].get("context_window").is_none());
        assert_eq!(
            catalog["models"][0]["base_instructions"]
                .as_str()
                .unwrap()
                .len(),
            CODEX_BASE_INSTRUCTIONS.len()
        );

        let plain = universal_provider("plain-prov");
        let instance = instance_in(&dir, "codex-cli", "plain");
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(&plain, None, &cx, &instance)
        else {
            panic!("codex did not render")
        };
        let selectors: Vec<String> = render
            .operations
            .iter()
            .filter_map(|op| match op.selector() {
                Selector::Key(key) => Some(key.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            selectors,
            [
                "model_providers.plain-prov",
                "model_catalog_json",
                "model_provider",
                "model"
            ]
        );
        assert_eq!(
            render.extra_files.len(),
            1,
            "the pointer rides with its catalog file"
        );
        assert_eq!(
            render.extra_files[0].relative_path,
            CODEX_MODEL_CATALOG_FILE
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A header the user wrote into `http_headers` outlives a render in each
    /// TOML spelling that holds it, the inline table of codex-cli.md included.
    #[test]
    fn codex_headers_merge_beside_the_users_own() {
        let dir = tmp_dir("codex-headers-merge");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let mut provider = universal_provider("hdr-prov");
        provider
            .required_headers
            .insert("X-Title".to_owned(), "Codex".to_owned());
        let expected = serde_json::json!({"X-Trace": "on", "X-Title": "Codex"});
        for (name, seed, kept, old) in [
            (
                "sub-table",
                "[model_providers.hdr-prov]\nname = \"Old\"\nrequest_max_retries = 7\n\n[model_providers.hdr-prov.http_headers]\n# mine\n\"X-Trace\" = \"on\"\n",
                "[model_providers.hdr-prov.http_headers]\n# mine\n\"X-Trace\" = \"on\"\nX-Title = \"Codex\"\n",
                "(absent)",
            ),
            (
                "dotted",
                "[model_providers.hdr-prov]\nname = \"Old\"\nrequest_max_retries = 7\nhttp_headers.\"X-Trace\" = \"on\"\n",
                "http_headers.\"X-Trace\" = \"on\"\nhttp_headers.X-Title = \"Codex\"\n",
                "(absent)",
            ),
            (
                "inline",
                "[model_providers.hdr-prov]\nname = \"Old\"\nrequest_max_retries = 7\nhttp_headers = { \"X-Trace\" = \"on\" }\n",
                "http_headers = { \"X-Trace\" = \"on\" , X-Title = \"Codex\" }\n",
                "(absent)",
            ),
            (
                "inline, same header",
                "[model_providers.hdr-prov]\nname = \"Old\"\nrequest_max_retries = 7\nhttp_headers = { \"X-Trace\" = \"on\", \"X-Title\" = \"Mine\" }\n",
                "http_headers = { \"X-Trace\" = \"on\", \"X-Title\" = \"Codex\" }\n",
                "Mine",
            ),
        ] {
            let instance = instance_in(&dir, "codex-cli", name);
            let config = instance.config_root.as_path().join("config.toml");
            std::fs::write(&config, seed).unwrap();
            let change = ProviderChange::AddOrUpdate {
                provider: &provider,
            };
            let preview = preview_provider_change(&instance, &cx, &change);
            assert!(preview.supported, "{name}: {preview:?}");
            let written = format!("model_providers.hdr-prov.http_headers.X-Title: {old} -> Codex");
            assert!(
                preview.edits.iter().any(|line| line == &written),
                "{name}: {:?}",
                preview.edits
            );
            assert!(
                preview
                    .edits
                    .iter()
                    .any(|line| line == "model_providers.hdr-prov.http_headers: keeps X-Trace"),
                "{name}: {:?}",
                preview.edits
            );
            // `http_headers` is written into, so the entry does not keep it.
            assert!(
                preview
                    .edits
                    .iter()
                    .any(|line| line == "model_providers.hdr-prov: keeps request_max_retries"),
                "{name}: {:?}",
                preview.edits
            );
            assert!(
                preview.redacted_fields.is_empty(),
                "{name}: a header literal is no secret, {:?}",
                preview.redacted_fields
            );
            commit_add(&instance, &cx, &provider);
            let first = std::fs::read_to_string(&config).unwrap();
            assert!(first.contains(kept), "{name}: {first}");
            let after = load_surface_value(&config, DocumentKind::Toml)
                .unwrap()
                .expect("the file still parses");
            assert_eq!(
                value_at(&after, "model_providers.hdr-prov.http_headers"),
                Some(&expected),
                "{name}"
            );
            commit_add(&instance, &cx, &provider);
            assert_eq!(
                std::fs::read_to_string(&config).unwrap(),
                first,
                "{name}: a second commit rewrites nothing"
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An entry written as an inline table cannot take the entry merge. The
    /// commit refuses and writes nothing, and the preview says so beforehand.
    #[test]
    fn preview_reports_a_write_the_toml_writer_refuses() {
        let dir = tmp_dir("toml-refusal");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "inline-entry");
        let config = instance.config_root.as_path().join("config.toml");
        let original =
            "[model_providers]\nhdr-prov = { name = \"Old\", request_max_retries = 7 }\n";
        std::fs::write(&config, original).unwrap();
        let mut with_header = universal_provider("hdr-prov");
        with_header
            .required_headers
            .insert("X-Title".to_owned(), "Codex".to_owned());
        for provider in [&with_header, &universal_provider("hdr-prov")] {
            let change = ProviderChange::AddOrUpdate { provider };
            let preview = preview_provider_change(&instance, &cx, &change);
            assert!(!preview.supported, "{preview:?}");
            assert!(preview.edits.is_empty(), "{preview:?}");
            let reason = preview.unsupported_reason.clone().unwrap_or_default();
            assert!(reason.contains("crosses a non-table value"), "{reason}");

            let err =
                commit_provider_change(&instance, &cx, &change, &ProviderChangeOptions::default())
                    .unwrap_err();
            assert!(
                err.to_string().contains(&reason),
                "commit says {err}, preview said {reason}"
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
            assert_eq!(entries_under(&instance), ["config.toml"]);
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The write path checks each header itself, so a definition that never
    /// went through `validate` puts no refused header into an entry.
    #[test]
    fn a_refused_header_stops_the_render_the_preview_and_the_commit() {
        let dir = tmp_dir("codex-header-guard");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "guard");
        for (name, value) in [
            ("X-Custom", "sk-guardvalue-abcdefghijklmnopqrst"),
            ("X.Title", "guardvalue-dotted-9f3a"),
            ("Authorization", "guardvalue-named-9f3a"),
            ("X-Title", "${ENV:guardvalue}"),
        ] {
            let mut provider = universal_provider("guard-prov");
            provider
                .required_headers
                .insert(name.to_owned(), value.to_owned());
            let RenderOutcome::Unsupported(reason) =
                render_provider_into_adapter(&provider, None, &cx, &instance)
            else {
                panic!("{name:?} with {value:?} rendered")
            };
            assert_eq!(reason.harness, "codex-cli");
            assert!(
                !format!("{reason:?}").contains("guardvalue"),
                "{name:?}: {reason:?}"
            );

            let change = ProviderChange::AddOrUpdate {
                provider: &provider,
            };
            let preview = preview_provider_change(&instance, &cx, &change);
            assert!(
                !preview.supported && preview.edits.is_empty(),
                "{name:?}: {preview:?}"
            );
            if let Ok(outcome) =
                commit_provider_change(&instance, &cx, &change, &ProviderChangeOptions::default())
            {
                panic!("{name:?} was committed: {:?}", outcome.applied);
            }
            assert!(
                entries_under(&instance).is_empty(),
                "{name:?}: something was written"
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A secret-shaped value the user left under a header the provider
    /// rewrites stays out of the preview and the applied edits.
    #[test]
    fn preview_hides_a_secret_left_under_a_provider_header() {
        let dir = tmp_dir("header-secret");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "stale");
        let sentinel = "sk-staleheadersecret-abcdefghijklmnop";
        std::fs::write(
            instance.config_root.as_path().join("config.toml"),
            format!(
                "[model_providers.hdr-prov]\n\n[model_providers.hdr-prov.http_headers]\n\"X-Title\" = \"{sentinel}\"\n"
            ),
        )
        .unwrap();
        let mut provider = universal_provider("hdr-prov");
        provider
            .required_headers
            .insert("X-Title".to_owned(), "Codex".to_owned());

        let preview = preview_provider_change(
            &instance,
            &cx,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(
            !format!("{preview:?}").contains(sentinel),
            "preview leaked the key: {preview:?}"
        );
        let leaf = "model_providers.hdr-prov.http_headers.X-Title";
        assert!(
            preview
                .edits
                .iter()
                .any(|line| line.starts_with(&format!("{leaf}: [REDACTED"))
                    && line.ends_with("-> Codex")),
            "{:?}",
            preview.edits
        );
        assert_eq!(preview.redacted_fields, [leaf]);

        let outcome = commit_add(&instance, &cx, &provider);
        assert!(
            !format!("{outcome:?}").contains(sentinel),
            "outcome leaked the key: {outcome:?}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// trae-agent owns a `model_providers` table of another shape and declares
    /// no provider shape, so static headers stay out of its entry.
    #[test]
    fn trae_agent_entry_takes_no_http_headers() {
        let dir = tmp_dir("trae-headers");
        let trae = crate::adapters::trae_agent::TraeAgentAdapter::new().unwrap();
        let instance = instance_in(&dir, "trae-agent", "headers");
        let mut provider = universal_provider("hdr-prov");
        provider
            .required_headers
            .insert("X-Title".to_owned(), "Codex".to_owned());
        commit_add(&instance, &trae, &provider);
        let after = load_surface_value(
            instance
                .config_root
                .as_path()
                .join("trae_config.yaml")
                .as_path(),
            DocumentKind::Yaml,
        )
        .unwrap()
        .expect("the file still parses");
        assert_eq!(
            after["model_providers"]["hdr-prov"],
            serde_json::json!({
                "name": "Universal",
                "base_url": "https://api.example.com/v1",
                "env_key": "UNIVERSAL_API_KEY",
                "wire_api": "chat",
            })
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Codex speaks responses alone, so a provider serving it, by itself or through a variant,
    /// goes on that wire and endpoint; a chat-only provider and trae-agent keep the chat wire.
    #[test]
    fn codex_takes_the_responses_wire_from_the_endpoint_that_serves_it() {
        let dir = tmp_dir("codex-responses-wire");
        let codex = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "wire");
        let entry = |render: &ProviderRender, entry: &str| -> Value {
            let mut value = Value::Object(serde_json::Map::new());
            let path = std::path::Path::new("(render)");
            for op in &render.operations {
                superai_config::executor::apply_to_value(path, &mut value, op)
                    .expect("render applies");
            }
            value_at(&value, entry).cloned().expect("the entry")
        };
        let rendered =
            |adapter: &dyn Adapter, instance: &Instance, provider: &ProviderDefinition| {
                match render_provider_into_adapter(provider, None, adapter, instance) {
                    RenderOutcome::Supported(render) => render,
                    RenderOutcome::Unsupported(reason) => panic!(
                        "{} refused `{}`: {}",
                        adapter.id(),
                        provider.id,
                        reason.reason
                    ),
                }
            };

        // An imported gateway: chat by default, responses through a variant on another base.
        let mut gateway = universal_provider("gw-prov");
        gateway.endpoints.push(crate::provider::EndpointVariant {
            name: "responses".to_owned(),
            base_url: "https://api.example.com/openai/v1".to_owned(),
            protocols: vec![Protocol::OpenAiResponses],
        });
        let render = rendered(&codex, &instance, &gateway);
        assert_eq!(
            entry(&render, "model_providers.gw-prov"),
            serde_json::json!({
                "name": "Universal",
                "base_url": "https://api.example.com/openai/v1",
                "env_key": "UNIVERSAL_API_KEY",
                "wire_api": "responses",
            })
        );

        let render = rendered(&codex, &instance, &universal_provider("chat-prov"));
        assert_eq!(
            entry(&render, "model_providers.chat-prov"),
            serde_json::json!({
                "name": "Universal",
                "base_url": "https://api.example.com/v1",
                "env_key": "UNIVERSAL_API_KEY",
                "wire_api": "chat",
            })
        );

        let trae = crate::adapters::trae_agent::TraeAgentAdapter::new().unwrap();
        let render = rendered(&trae, &instance_in(&dir, "trae-agent", "wire"), &gateway);
        assert_eq!(
            entry(&render, "model_providers.gw-prov"),
            serde_json::json!({
                "name": "Universal",
                "base_url": "https://api.example.com/v1",
                "env_key": "UNIVERSAL_API_KEY",
                "wire_api": "chat",
            })
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The other table strategies merge the same way: a foreign key inside
    /// a `providers` entry, or inside zcode's `options`, outlives a re-render.
    #[test]
    fn rerender_keeps_a_foreign_key_in_every_table_strategy() {
        struct Case {
            adapter: Box<dyn Adapter>,
            kind: DocumentKind,
            seed: &'static str,
            entry: &'static str,
            endpoint: &'static str,
            foreign: &'static str,
        }
        let yaml_seed =
            "providers:\n  pin-prov:\n    base_url: https://old.example.com/v1\n    retries: 3\n";
        let cases = [
            Case {
                adapter: Box::new(crate::adapters::hermes::HermesAdapter::new().unwrap()),
                kind: DocumentKind::Yaml,
                seed: yaml_seed,
                entry: "providers.pin-prov",
                endpoint: "base_url",
                foreign: "retries",
            },
            Case {
                adapter: Box::new(crate::adapters::kimi_code::KimiCodeAdapter::new().unwrap()),
                kind: DocumentKind::Toml,
                seed: "[providers.pin-prov]\nbase_url = \"https://old.example.com/v1\"\n# user note\nretries = 3\n",
                entry: "providers.pin-prov",
                endpoint: "base_url",
                foreign: "retries",
            },
            Case {
                adapter: Box::new(crate::adapters::zcode::ZcodeAdapter::new().unwrap()),
                kind: DocumentKind::Json,
                seed: r#"{"provider": "old", "options": {"baseUrl": "https://old.example.com/v1", "temperature": 0.2}}"#,
                entry: "options",
                endpoint: "baseUrl",
                foreign: "temperature",
            },
        ];
        let dir = tmp_dir("rerender-tables");
        let provider = universal_provider("pin-prov");
        for Case {
            adapter,
            kind,
            seed,
            entry,
            endpoint,
            foreign,
        } in cases
        {
            let instance = instance_in(&dir, adapter.id().as_str(), "rerender");
            let config = preview_provider_change(
                &instance,
                adapter.as_ref(),
                &ProviderChange::AddOrUpdate {
                    provider: &provider,
                },
            )
            .path;
            std::fs::write(&config, seed).unwrap();

            let outcome = commit_add(&instance, adapter.as_ref(), &provider);
            assert!(
                outcome
                    .applied
                    .iter()
                    .any(|line| *line == format!("{entry}: keeps {foreign}")),
                "{}: {:?}",
                adapter.id(),
                outcome.applied
            );
            let after = load_surface_value(&config, kind)
                .unwrap()
                .expect("the file still parses");
            assert_eq!(
                value_at(&after, &format!("{entry}.{endpoint}")),
                Some(&Value::String("https://api.example.com/v1".to_owned())),
                "{}: the modelled key must update",
                adapter.id()
            );
            assert!(
                value_at(&after, &format!("{entry}.{foreign}")).is_some(),
                "{}: the foreign key must stay",
                adapter.id()
            );

            let first = std::fs::read_to_string(&config).unwrap();
            commit_add(&instance, adapter.as_ref(), &provider);
            assert_eq!(
                std::fs::read_to_string(&config).unwrap(),
                first,
                "{}: a second commit rewrites nothing",
                adapter.id()
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The same merge through an `OpenCode` entry: a sibling of `options`
    /// and a key inside it both outlive a re-render.
    #[test]
    fn rerender_merges_into_an_owned_opencode_entry_and_is_stable() {
        let dir = tmp_dir("rerender-opencode");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "rerender");
        let config = instance.config_root.as_path().join("opencode.json");
        std::fs::write(
            &config,
            r#"{
  "provider": {
    "pin-prov": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Old name",
      "blacklist": ["model-a"],
      "options": {
        "baseURL": "https://old.example.com/v1",
        "headers": {"X-Trace": "on"}
      }
    }
  }
}
"#,
        )
        .unwrap();
        let provider = universal_provider("pin-prov");

        let outcome = commit_add(&instance, &adapter, &provider);
        assert!(
            outcome
                .applied
                .iter()
                .any(|line| line == "provider.pin-prov: keeps blacklist"),
            "{:?}",
            outcome.applied
        );
        assert!(
            outcome
                .applied
                .iter()
                .any(|line| line == "provider.pin-prov.options: keeps headers"),
            "{:?}",
            outcome.applied
        );
        let first = std::fs::read_to_string(&config).unwrap();
        assert_eq!(
            first,
            r#"{
  "provider": {
    "pin-prov": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Universal",
      "blacklist": [
        "model-a"
      ],
      "options": {
        "baseURL": "https://api.example.com/v1",
        "headers": {
          "X-Trace": "on"
        },
        "apiKey": "{env:UNIVERSAL_API_KEY}"
      }
    }
  },
  "model": "pin-prov/model-a"
}
"#
        );

        commit_add(&instance, &adapter, &provider);
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            first,
            "a second commit rewrites nothing"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A merge never removes: a key an earlier render wrote and a later one
    /// does not stays in the entry, and the preview lists it under keeps.
    #[test]
    fn a_key_an_earlier_render_wrote_stays_when_a_later_one_omits_it() {
        let dir = tmp_dir("stale-key");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "stale");
        let config = instance.config_root.as_path().join("opencode.json");
        commit_add(&instance, &adapter, &universal_provider("stale-prov"));

        let mut nameless = universal_provider("stale-prov");
        nameless.auth.env_var_names.clear();
        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &nameless,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert!(
            preview
                .edits
                .iter()
                .any(|line| line == "provider.stale-prov.options: keeps apiKey"),
            "{:?}",
            preview.edits
        );
        commit_add(&instance, &adapter, &nameless);

        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let options = &config["provider"]["stale-prov"]["options"];
        assert_eq!(options["apiKey"], "{env:UNIVERSAL_API_KEY}");
        assert_eq!(options["baseURL"], "https://api.example.com/v1");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `universal_provider` with a second model, and `roles` assigned under
    /// `defaults.model_roles`; the fixture is a valid definition.
    fn provider_with_roles(id: &str, roles: &[(&str, &str)]) -> ProviderDefinition {
        let mut provider = universal_provider(id);
        let mut second = provider.model_list[0].clone();
        second.id = "model-b".to_owned();
        provider.model_list.push(second);
        provider.defaults.model_roles = roles
            .iter()
            .map(|(role, model)| crate::provider::ModelRoleAssign {
                role: (*role).to_owned(),
                model: (*model).to_owned(),
            })
            .collect();
        provider
            .validate()
            .expect("the fixture is a valid definition");
        provider
    }

    /// The `env` block of a Claude Code `settings.json`, empty when the file
    /// or the block is missing.
    fn env_block(settings: &std::path::Path) -> serde_json::Map<String, Value> {
        load_surface_value(settings, DocumentKind::Jsonc)
            .unwrap()
            .unwrap_or(Value::Object(serde_json::Map::new()))
            .get("env")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    /// Every role the adapter declares is written to its own variable as the model
    /// assigned to it and no other is; the deprecated `ANTHROPIC_SMALL_FAST_MODEL` is written too.
    #[test]
    fn claude_code_roles_land_in_env() {
        let dir = tmp_dir("claude-roles");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "roles");
        let provider = provider_with_roles(
            "tier-prov",
            &[
                ("opus", "model-a"),
                ("sonnet", "model-b"),
                ("haiku", "model-b"),
                ("fable", "model-a"),
                ("subagent", "model-b"),
                ("reviewer", "model-a"),
            ],
        );
        commit_add(&instance, &adapter, &provider);
        let env = env_block(&instance.config_root.as_path().join("settings.json"));
        assert_eq!(
            Value::Object(env),
            serde_json::json!({
                "ANTHROPIC_BASE_URL": "https://api.example.com/anthropic",
                "ANTHROPIC_DEFAULT_OPUS_MODEL": "model-a",
                "ANTHROPIC_DEFAULT_SONNET_MODEL": "model-b",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL": "model-b",
                "ANTHROPIC_SMALL_FAST_MODEL": "model-b",
                "ANTHROPIC_DEFAULT_FABLE_MODEL": "model-a",
                "CLAUDE_CODE_SUBAGENT_MODEL": "model-b",
            }),
            "one variable per declared role, the deprecated haiku one included, and nothing else"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The deprecated `ANTHROPIC_SMALL_FAST_MODEL` follows the `haiku` role: with
    /// no haiku model named the user's value stays; with one, it takes the model `haiku` does.
    #[test]
    fn the_deprecated_haiku_variable_follows_the_haiku_role() {
        let dir = tmp_dir("claude-small-fast");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "small-fast");
        let settings = instance.config_root.as_path().join("settings.json");
        std::fs::write(
            &settings,
            r#"{"env": {"ANTHROPIC_SMALL_FAST_MODEL": "user-small"}}"#,
        )
        .unwrap();

        commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("opus", "model-a")]),
        );
        let env = env_block(&settings);
        assert_eq!(
            env.get("ANTHROPIC_SMALL_FAST_MODEL"),
            Some(&Value::String("user-small".to_owned())),
            "a provider that names no haiku model leaves the value alone"
        );
        assert!(env.get("ANTHROPIC_DEFAULT_HAIKU_MODEL").is_none());

        commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("haiku", "model-b")]),
        );
        let env = env_block(&settings);
        for variable in [
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
        ] {
            assert_eq!(
                env.get(variable),
                Some(&Value::String("model-b".to_owned())),
                "{variable} takes the haiku model"
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A role the provider leaves out is not written: the value the user or
    /// an earlier render put there stays, until a provider names the role.
    #[test]
    fn a_role_left_out_leaves_the_value_on_disk_alone() {
        let dir = tmp_dir("claude-roles-left-out");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "left-out");
        let settings = instance.config_root.as_path().join("settings.json");
        std::fs::write(
            &settings,
            r#"{"env": {"CLAUDE_CODE_SUBAGENT_MODEL": "user-pick"}}"#,
        )
        .unwrap();
        let env_string = |variable: &str| {
            env_block(&settings)
                .get(variable)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        };

        commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("opus", "model-a"), ("haiku", "model-b")]),
        );
        assert_eq!(
            env_string("ANTHROPIC_DEFAULT_OPUS_MODEL").as_deref(),
            Some("model-a")
        );
        assert_eq!(
            env_string("ANTHROPIC_DEFAULT_HAIKU_MODEL").as_deref(),
            Some("model-b")
        );
        assert_eq!(
            env_string("CLAUDE_CODE_SUBAGENT_MODEL").as_deref(),
            Some("user-pick"),
            "a role the provider leaves out does not touch the user's value"
        );

        commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("opus", "model-b")]),
        );
        assert_eq!(
            env_string("ANTHROPIC_DEFAULT_OPUS_MODEL").as_deref(),
            Some("model-b")
        );
        assert_eq!(
            env_string("ANTHROPIC_DEFAULT_HAIKU_MODEL").as_deref(),
            Some("model-b"),
            "a role removed from the provider leaves the earlier value in place"
        );
        assert_eq!(
            env_string("CLAUDE_CODE_SUBAGENT_MODEL").as_deref(),
            Some("user-pick")
        );

        commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("subagent", "model-a")]),
        );
        assert_eq!(
            env_string("CLAUDE_CODE_SUBAGENT_MODEL").as_deref(),
            Some("model-a"),
            "the user's value gives way once the provider sets the role"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The preview names the variable each role is written to, with the
    /// value it replaces, and names none for a role left out.
    #[test]
    fn preview_names_each_role_variable() {
        let dir = tmp_dir("claude-roles-preview");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "preview");
        let settings = instance.config_root.as_path().join("settings.json");
        let seed = r#"{"env": {"CLAUDE_CODE_SUBAGENT_MODEL": "user-pick"}}"#;
        std::fs::write(&settings, seed).unwrap();
        let provider =
            provider_with_roles("tier-prov", &[("opus", "model-a"), ("subagent", "model-b")]);
        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        for line in [
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL: (absent) -> model-a",
            "env.CLAUDE_CODE_SUBAGENT_MODEL: user-pick -> model-b",
        ] {
            assert!(
                preview.edits.iter().any(|edit| edit == line),
                "{line} missing: {:?}",
                preview.edits
            );
        }
        assert!(
            !preview.edits.iter().any(|edit| edit.contains("HAIKU")),
            "a role left out gets no line: {:?}",
            preview.edits
        );
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            seed,
            "a preview writes nothing"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A role is matched to the harness's declaration without regard to case.
    #[test]
    fn a_role_spelled_in_any_case_is_written_to_its_variable() {
        let dir = tmp_dir("claude-roles-case");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "case");
        let provider = provider_with_roles(
            "tier-prov",
            &[("Haiku", "model-b"), ("SUBAGENT", "model-a")],
        );
        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        for line in [
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL: (absent) -> model-b",
            "env.CLAUDE_CODE_SUBAGENT_MODEL: (absent) -> model-a",
        ] {
            assert!(
                preview.edits.iter().any(|edit| edit == line),
                "{line} missing: {:?}",
                preview.edits
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A pin a change leaves in place is listed with its value; a removal takes the
    /// model slots the removed provider wrote and keeps the pin of the user's.
    #[test]
    fn a_role_pin_left_in_place_is_listed_with_its_value() {
        let dir = tmp_dir("claude-roles-kept");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "kept");
        std::fs::write(
            instance.config_root.as_path().join("settings.json"),
            r#"{"env": {"CLAUDE_CODE_SUBAGENT_MODEL": "user-pick"}}"#,
        )
        .unwrap();
        let has = |lines: &[String], line: &str| {
            assert!(
                lines.iter().any(|found| found == line),
                "{line} missing: {lines:?}"
            );
        };

        let outcome = commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("opus", "model-a"), ("haiku", "model-b")]),
        );
        has(
            &outcome.applied,
            "env.CLAUDE_CODE_SUBAGENT_MODEL: keeps user-pick",
        );

        let outcome = commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("opus", "model-b")]),
        );
        has(
            &outcome.applied,
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL: keeps model-b",
        );
        has(
            &outcome.applied,
            "env.ANTHROPIC_SMALL_FAST_MODEL: keeps model-b",
        );
        has(
            &outcome.applied,
            "env.CLAUDE_CODE_SUBAGENT_MODEL: keeps user-pick",
        );
        assert!(
            !outcome.applied.iter().any(|line| line.contains("SONNET")),
            "an unset role gets no line: {:?}",
            outcome.applied
        );

        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SwitchDefaultModel {
                provider: &provider_with_roles("tier-prov", &[("opus", "model-b")]),
                model: "model-b",
            },
        );
        has(
            &preview.edits,
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL: keeps model-b",
        );
        has(
            &preview.edits,
            "env.CLAUDE_CODE_SUBAGENT_MODEL: keeps user-pick",
        );

        // The surface carries no provider identity, so the removal takes the
        // slots the write record names the provider as having written, and none other.
        let removed = ProviderId::new("tier-prov").unwrap();
        let removal = ProviderChange::RemoveProvider {
            provider_id: &removed,
            reassign_to: None,
        };
        let preview = preview_provider_change(&instance, &adapter, &removal);
        assert!(preview.supported, "{preview:?}");
        let expected = [
            "env.ANTHROPIC_BASE_URL: https://api.example.com/anthropic -> (removed)",
            "model: model-a -> (removed)",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL: model-b -> (removed)",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL: model-b -> (removed)",
            "env.ANTHROPIC_SMALL_FAST_MODEL: model-b -> (removed)",
            "env.CLAUDE_CODE_SUBAGENT_MODEL: keeps user-pick",
        ];
        assert_eq!(preview.edits, expected);
        let settings = instance.config_root.as_path().join("settings.json");
        assert_eq!(
            env_block(&settings)["CLAUDE_CODE_SUBAGENT_MODEL"],
            "user-pick",
            "a preview writes nothing"
        );

        let outcome = commit_provider_change(
            &instance,
            &adapter,
            &removal,
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(outcome.applied, expected);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            after,
            serde_json::json!({"env": {"CLAUDE_CODE_SUBAGENT_MODEL": "user-pick"}}),
            "nothing of the provider is left, and the user's pin stays"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Each pin's removal carries the pin as it was read: in a file where the
    /// user changed that pin since, the engine refuses and prints neither value.
    #[test]
    fn a_pin_changed_since_the_removal_was_planned_refuses_the_write() {
        let dir = tmp_dir("claude-roles-stale-removal");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "stale-removal");
        commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("opus", "model-a")]),
        );
        let settings = instance.config_root.as_path().join("settings.json");
        let as_read = load_surface_value(&settings, DocumentKind::Jsonc)
            .unwrap()
            .unwrap();
        let plan = plan_change_with_removed_models(
            &instance,
            &adapter,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("tier-prov").unwrap(),
                reassign_to: None,
            },
            &adapter.config_surfaces(),
            &[],
        )
        .unwrap();
        let pin = plan
            .ops
            .iter()
            .find(|op| matches!(op.selector(), Selector::Key(key) if key == "env.ANTHROPIC_DEFAULT_OPUS_MODEL"))
            .expect("the pin has its removal");

        let mut unchanged = as_read.clone();
        superai_config::executor::apply_to_value(&settings, &mut unchanged, pin).unwrap();
        assert!(
            unchanged["env"]
                .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
                .is_none(),
            "the file as planned takes the removal"
        );

        let mut retuned = as_read;
        retuned["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"] = "user-retune-7f3a".into();
        let err =
            superai_config::executor::apply_to_value(&settings, &mut retuned, pin).unwrap_err();
        assert!(
            matches!(err, ConfigError::OperationConflict { .. }),
            "{err:?}"
        );
        let shown = err.to_string();
        assert!(
            !shown.contains("user-retune-7f3a") && !shown.contains("model-a"),
            "the refusal tells values: {shown}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A removal takes the endpoint only where the write record names the removed
    /// provider as its writer: a later provider's endpoint and default stay, the earlier pin goes.
    #[test]
    fn a_removal_leaves_the_endpoint_a_later_provider_wrote() {
        let dir = tmp_dir("claude-endpoint-kept");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "endpoint-kept");
        let settings = instance.config_root.as_path().join("settings.json");
        commit_add(
            &instance,
            &adapter,
            &provider_with_roles("first-prov", &[("haiku", "model-a")]),
        );
        let mut later = provider_with_roles("second-prov", &[]);
        later.endpoints[0].base_url = "https://second.example.com/anthropic".to_owned();
        commit_add(&instance, &adapter, &later);

        let removal = ProviderChange::RemoveProvider {
            provider_id: &ProviderId::new("first-prov").unwrap(),
            reassign_to: None,
        };
        let preview = preview_provider_change(&instance, &adapter, &removal);
        assert!(preview.supported, "{preview:?}");
        let edits = [
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL: model-a -> (removed)",
            "env.ANTHROPIC_SMALL_FAST_MODEL: model-a -> (removed)",
        ];
        assert_eq!(preview.edits, edits, "{preview:?}");

        let outcome = commit_provider_change(
            &instance,
            &adapter,
            &removal,
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(outcome.applied, edits);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            after,
            serde_json::json!({
                "env": {"ANTHROPIC_BASE_URL": "https://second.example.com/anthropic"},
                "model": "model-a",
            }),
            "the later provider's endpoint and default stay"
        );
        let record = record_of(&instance);
        let recorded: Vec<(&str, &str)> = record["writes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|write| {
                (
                    write["provider"].as_str().unwrap(),
                    write["selector"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            recorded,
            [
                ("second-prov", "env.ANTHROPIC_BASE_URL"),
                ("second-prov", "model"),
            ]
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// With nothing recorded as the removed provider's, a removal on an env-key
    /// surface is refused at preview and commit alike; hand-written values stay.
    #[test]
    fn a_removal_without_a_record_takes_nothing_the_user_wrote() {
        let dir = tmp_dir("claude-removal-unrecorded");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "removal-unrecorded");
        let settings = instance.config_root.as_path().join("settings.json");
        let seed = r#"{
  "env": {
    "ANTHROPIC_BASE_URL": "https://hand.example.com",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "user-pick"
  },
  "model": "sonnet"
}"#;
        std::fs::write(&settings, seed).unwrap();
        let removal = ProviderChange::RemoveProvider {
            provider_id: &ProviderId::new("any-prov").unwrap(),
            reassign_to: None,
        };

        let preview = preview_provider_change(&instance, &adapter, &removal);
        assert!(!preview.supported, "{preview:?}");
        assert!(preview.edits.is_empty(), "{preview:?}");
        let reason = preview.unsupported_reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("any-prov") && reason.contains("settings.json"),
            "{reason}"
        );
        match commit_provider_change(
            &instance,
            &adapter,
            &removal,
            &ProviderChangeOptions::default(),
        ) {
            Err(CoreError::UnsupportedOperation {
                operation,
                reason: commit_reason,
                ..
            }) => {
                assert_eq!(operation, "remove_provider");
                assert_eq!(commit_reason, reason);
            }
            Err(other) => panic!("expected UnsupportedOperation, got {other:?}"),
            Ok(outcome) => panic!(
                "a removal with nothing to take commits: {:?}",
                outcome.applied
            ),
        }
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), seed);
        assert_eq!(entries_under(&instance), ["settings.json"]);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The write record, not the JSON type, decides ownership: a recorded endpoint
    /// goes whatever its value is, with the diff line redacted by type policy.
    #[test]
    fn a_removal_takes_a_recorded_endpoint_of_any_json_type() {
        let cases: [(Value, &str, bool); 5] = [
            (serde_json::json!(123), "123", false),
            (serde_json::json!(true), "true", false),
            (Value::Null, "null", false),
            (serde_json::json!({"x": 1}), "[REDACTED]", true),
            (serde_json::json!(["x"]), "[REDACTED]", true),
        ];
        for (index, (endpoint, shown, redacted)) in cases.iter().enumerate() {
            let dir = tmp_dir(&format!("claude-removal-nonstring-{index}"));
            let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
            let instance = instance_in(&dir, "claude-code", &format!("nonstring-{index}"));
            let settings = instance.config_root.as_path().join("settings.json");
            commit_add(
                &instance,
                &adapter,
                &provider_with_roles("tier-prov", &[("haiku", "model-a")]),
            );
            let mut current: Value =
                serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
            current["env"]["ANTHROPIC_BASE_URL"] = endpoint.clone();
            current["env"]["MY_HAND_KEY"] = Value::String("keep-me".to_owned());
            std::fs::write(&settings, serde_json::to_string(&current).unwrap()).unwrap();

            let removal = ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("tier-prov").unwrap(),
                reassign_to: None,
            };
            let preview = preview_provider_change(&instance, &adapter, &removal);
            assert!(preview.supported, "case {index}: {preview:?}");
            let line = format!("env.ANTHROPIC_BASE_URL: {shown} -> (removed)");
            assert!(preview.edits.contains(&line), "case {index}: {preview:?}");
            assert_eq!(
                preview
                    .redacted_fields
                    .contains(&"env.ANTHROPIC_BASE_URL".to_owned()),
                *redacted,
                "case {index}: {preview:?}"
            );
            let outcome = commit_provider_change(
                &instance,
                &adapter,
                &removal,
                &ProviderChangeOptions::default(),
            )
            .unwrap();
            assert!(outcome.applied.contains(&line), "case {index}");
            let after: Value =
                serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
            assert!(
                after["env"].get("ANTHROPIC_BASE_URL").is_none(),
                "case {index}: {after}"
            );
            assert_eq!(after["env"]["MY_HAND_KEY"], "keep-me", "case {index}");
            let record = record_of(&instance);
            let still_recorded = record["writes"].as_array().unwrap().iter().any(|write| {
                write["provider"] == "tier-prov" && write["selector"] == "env.ANTHROPIC_BASE_URL"
            });
            assert!(!still_recorded, "case {index}: {record}");
            drop(std::fs::remove_dir_all(&dir));
        }
    }

    /// A hand-written non-string endpoint with no record is not the removed
    /// provider's to take, whatever its type.
    #[test]
    fn a_removal_without_a_record_keeps_a_non_string_endpoint() {
        let dir = tmp_dir("claude-removal-nonstring-unrecorded");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "nonstring-unrecorded");
        let settings = instance.config_root.as_path().join("settings.json");
        let seed = r#"{"env": {"ANTHROPIC_BASE_URL": 123, "MY_HAND_KEY": "keep-me"}}"#;
        std::fs::write(&settings, seed).unwrap();
        let removal = ProviderChange::RemoveProvider {
            provider_id: &ProviderId::new("any-prov").unwrap(),
            reassign_to: None,
        };
        let preview = preview_provider_change(&instance, &adapter, &removal);
        assert!(!preview.supported, "{preview:?}");
        commit_provider_change(
            &instance,
            &adapter,
            &removal,
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), seed);
        assert_eq!(entries_under(&instance), ["settings.json"]);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A pin a render wrote is reported under the role the adapter declares,
    /// next to the `model` slot.
    #[test]
    fn inspect_reports_the_role_pins_a_render_wrote() {
        let dir = tmp_dir("claude-roles-inspect");
        let adapter = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "claude-code", "roles-inspect");
        commit_add(
            &instance,
            &adapter,
            &provider_with_roles("tier-prov", &[("opus", "model-a"), ("subagent", "model-b")]),
        );
        let report = inspect_effective_provider(&instance, &adapter, &[]).unwrap();
        let mut slots: Vec<(&str, &str, &str)> = report
            .model_roles
            .iter()
            .map(|slot| {
                (
                    slot.role.as_str(),
                    slot.selector.as_str(),
                    slot.value.as_str(),
                )
            })
            .collect();
        slots.sort_unstable();
        assert_eq!(
            slots,
            [
                ("model", "model", "model-a"),
                ("opus", "env.ANTHROPIC_DEFAULT_OPUS_MODEL", "model-a"),
                ("subagent", "env.CLAUDE_CODE_SUBAGENT_MODEL", "model-b"),
            ]
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An entry that cannot take a merge, because it is not an object or is
    /// a TOML inline table, makes the commit refuse rather than replace it;
    /// nothing is written.
    #[test]
    fn commit_refuses_to_merge_into_an_entry_that_is_not_an_object() {
        let dir = tmp_dir("merge-non-object");
        let provider = universal_provider("pin-prov");

        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "not-object");
        let config = instance.config_root.as_path().join("opencode.json");
        let original = br#"{"provider": {"pin-prov": "not an entry"}}"#;
        std::fs::write(&config, original).unwrap();
        let err = commit_provider_change(
            &instance,
            &oc,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("merge target is not an object"),
            "got: {err}"
        );
        assert_eq!(std::fs::read(&config).unwrap(), original.to_vec());

        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "not-object");
        let config = instance.config_root.as_path().join("config.toml");
        let original = b"[model_providers]\nglm = { name = \"GLM\", request_max_retries = 7 }\n";
        std::fs::write(&config, original).unwrap();
        let err = commit_provider_change(
            &instance,
            &cx,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("glm"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("crosses a non-table value"),
            "got: {err}"
        );
        assert_eq!(std::fs::read(&config).unwrap(), original.to_vec());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `universal_provider` with three models: one named, with limits and a
    /// dot in its id; one unnamed and without limits; and one retired.
    fn listed_provider(id: &str) -> ProviderDefinition {
        let mut provider = universal_provider(id);
        let mut named = provider.model_list[0].clone();
        named.id = "glm-4.5".to_owned();
        named.display_name = Some("GLM-4.5".to_owned());
        named.limits.context_tokens = Some(128_000);
        named.limits.output_tokens = Some(4_096);
        let plain = crate::provider::ModelInfo {
            id: "glm-4".to_owned(),
            display_name: None,
            status: crate::provider::ModelStatus::Active,
            alias: None,
            health_eligible: true,
            limits: crate::provider::ModelLimits::default(),
            input_modalities: vec![],
            output_modalities: vec![],
            supports_tools: false,
            supports_reasoning: false,
        };
        let mut retired = named.clone();
        retired.id = "glm-3".to_owned();
        retired.display_name = Some("GLM-3".to_owned());
        retired.status = crate::provider::ModelStatus::Retired;
        provider.model_list = vec![named, plain, retired];
        provider.defaults.default_model = Some("glm-4.5".to_owned());
        provider
            .validate()
            .expect("the fixture is a valid definition");
        provider
    }

    fn commit_sync(
        instance: &Instance,
        adapter: &dyn Adapter,
        provider: &ProviderDefinition,
    ) -> Result<ProviderChangeOutcome> {
        commit_provider_change(
            instance,
            adapter,
            &ProviderChange::SyncModelList { provider },
            &ProviderChangeOptions::default(),
        )
    }

    /// An entry whose `models` lists one of the provider's models under
    /// keys of the user's own, beside a model of the user's.
    const SEEDED_MODELS: &str = r#"{
  "provider": {
    "list-prov": {
      "npm": "@ai-sdk/openai-compatible",
      "models": {
        "glm-4.5": {
          "name": "Old name",
          "limit": {"context": 1000, "input": 9000},
          "options": {"reasoningEffort": "high"},
          "variants": {"fast": {"disabled": true}}
        },
        "my-model": {"name": "Mine", "limit": {"context": 4096}}
      }
    }
  }
}
"#;

    /// What a sync reports over [`SEEDED_MODELS`], in order.
    const SEEDED_LINES: [&str; 7] = [
        "provider.list-prov.models.glm-4.5.name: Old name -> GLM-4.5",
        "provider.list-prov.models.glm-4.5.limit.context: 1000 -> 128000",
        "provider.list-prov.models.glm-4.5.limit.output: (absent) -> 4096",
        "provider.list-prov.models.glm-4.5: keeps options, variants",
        "provider.list-prov.models.glm-4.name: (absent) -> glm-4",
        "provider.list-prov.models.glm-4: keeps (none)",
        "provider.list-prov.models: keeps my-model",
    ];

    /// Every model the provider has not retired lands under its own id with
    /// a `name` and the limits it declares, nothing else; an id with a dot
    /// stays one key, and a second sync writes the same bytes.
    #[test]
    fn a_model_list_sync_lists_each_live_model_under_its_own_id() {
        let dir = tmp_dir("model-list");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "list");
        let config = instance.config_root.as_path().join("opencode.json");
        let provider = listed_provider("list-prov");
        commit_add(&instance, &adapter, &provider);

        let outcome = commit_sync(&instance, &adapter, &provider).unwrap();
        assert_eq!(
            outcome.applied,
            [
                "provider.list-prov.models.glm-4.5.name: (absent) -> GLM-4.5",
                "provider.list-prov.models.glm-4.5.limit.context: (absent) -> 128000",
                "provider.list-prov.models.glm-4.5.limit.output: (absent) -> 4096",
                "provider.list-prov.models.glm-4.5: keeps (none)",
                "provider.list-prov.models.glm-4.name: (absent) -> glm-4",
                "provider.list-prov.models.glm-4: keeps (none)",
                "provider.list-prov.models: keeps (none)",
            ]
        );
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let entry = &after["provider"]["list-prov"];
        assert_eq!(
            entry["models"],
            serde_json::json!({
                "glm-4.5": {"name": "GLM-4.5", "limit": {"context": 128_000, "output": 4096}},
                "glm-4": {"name": "glm-4"}
            })
        );
        assert_eq!(entry["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(entry["name"], "Universal");
        assert_eq!(entry["options"]["apiKey"], "{env:UNIVERSAL_API_KEY}");

        let first = std::fs::read_to_string(&config).unwrap();
        commit_sync(&instance, &adapter, &provider).unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            first,
            "a second sync writes the same bytes"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A sync merges onto what is there: the model the user listed and the
    /// keys the user put on a listed one outlive it, while the name and the
    /// two limits follow the provider.
    #[test]
    fn a_model_list_sync_keeps_a_user_model_and_the_users_keys() {
        let dir = tmp_dir("model-list-keeps");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "keeps");
        let config = instance.config_root.as_path().join("opencode.json");
        std::fs::write(&config, SEEDED_MODELS).unwrap();
        let provider = listed_provider("list-prov");

        let outcome = commit_sync(&instance, &adapter, &provider).unwrap();
        assert_eq!(outcome.applied, SEEDED_LINES);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let models = &after["provider"]["list-prov"]["models"];
        assert_eq!(
            models["glm-4.5"],
            serde_json::json!({
                "name": "GLM-4.5",
                "limit": {"context": 128_000, "input": 9000, "output": 4096},
                "options": {"reasoningEffort": "high"},
                "variants": {"fast": {"disabled": true}}
            })
        );
        assert_eq!(
            models["my-model"],
            serde_json::json!({"name": "Mine", "limit": {"context": 4096}})
        );
        assert_eq!(models["glm-4"], serde_json::json!({"name": "glm-4"}));
        assert_eq!(models.as_object().unwrap().len(), 3, "{models}");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A sync writes the modalities a model declares, onto what the user put
    /// under the key, and leaves the key alone on a model that declares none.
    #[test]
    fn a_model_list_sync_writes_the_modalities_a_model_declares() {
        let dir = tmp_dir("model-list-modalities");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "modalities");
        let config = instance.config_root.as_path().join("opencode.json");
        let seeded = SEEDED_MODELS
            .replace(
                "\"options\": {\"reasoningEffort\": \"high\"},",
                "\"modalities\": {\"input\": [\"text\"]},\n          \"options\": {\"reasoningEffort\": \"high\"},",
            )
            .replace(
                "\"my-model\": {\"name\": \"Mine\", \"limit\": {\"context\": 4096}}",
                "\"my-model\": {\"name\": \"Mine\", \"limit\": {\"context\": 4096}},\n        \"glm-4\": {\"name\": \"Old\", \"modalities\": {\"input\": [\"text\"]}}",
            );
        std::fs::write(&config, &seeded).unwrap();
        let mut provider = listed_provider("list-prov");
        provider.model_list[0].input_modalities = vec![Modality::Text, Modality::Image];
        provider.model_list[0].output_modalities = vec![Modality::Text];
        let lines = [
            "provider.list-prov.models.glm-4.5.name: Old name -> GLM-4.5",
            "provider.list-prov.models.glm-4.5.limit.context: 1000 -> 128000",
            "provider.list-prov.models.glm-4.5.limit.output: (absent) -> 4096",
            "provider.list-prov.models.glm-4.5.modalities.input: [\"text\"] -> [\"text\",\"image\"]",
            "provider.list-prov.models.glm-4.5.modalities.output: (absent) -> [\"text\"]",
            "provider.list-prov.models.glm-4.5: keeps options, variants",
            "provider.list-prov.models.glm-4.name: Old -> glm-4",
            "provider.list-prov.models.glm-4: keeps modalities",
            "provider.list-prov.models: keeps my-model",
        ];

        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.edits, lines);
        assert_eq!(preview.redacted_fields, Vec::<String>::new());

        let outcome = commit_sync(&instance, &adapter, &provider).unwrap();
        assert_eq!(outcome.applied, lines);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let models = &after["provider"]["list-prov"]["models"];
        assert_eq!(
            models["glm-4.5"]["modalities"],
            serde_json::json!({"input": ["text", "image"], "output": ["text"]})
        );
        assert_eq!(
            models["glm-4"],
            serde_json::json!({"name": "glm-4", "modalities": {"input": ["text"]}})
        );

        let first = std::fs::read_to_string(&config).unwrap();
        commit_sync(&instance, &adapter, &provider).unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            first,
            "a second sync writes the same bytes"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A `modalities` on disk that is not an object is refused before any
    /// byte moves.
    #[test]
    fn a_model_list_sync_refuses_modalities_that_are_not_an_object() {
        let dir = tmp_dir("model-list-modalities-shape");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "modalities-shape");
        let config = instance.config_root.as_path().join("opencode.json");
        let seeded = SEEDED_MODELS.replace(
            "\"options\": {\"reasoningEffort\": \"high\"},",
            "\"modalities\": \"text\",\n          \"options\": {\"reasoningEffort\": \"high\"},",
        );
        std::fs::write(&config, &seeded).unwrap();
        let mut provider = listed_provider("list-prov");
        provider.model_list[0].output_modalities = vec![Modality::Text];
        let root = config.parent().unwrap();
        let entries = std::fs::read_dir(root).unwrap().count();

        let err = commit_sync(&instance, &adapter, &provider).unwrap_err();
        let err = format!("{err}");
        assert!(
            err.contains("`provider.list-prov.models.glm-4.5.modalities`")
                && err.contains("is not an object"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            seeded,
            "nothing was written"
        );
        assert_eq!(
            std::fs::read_dir(root).unwrap().count(),
            entries,
            "a refused sync leaves no backup behind"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A model that declares one list leaves the other as the user wrote it,
    /// and the preview has no line for that one.
    #[test]
    fn a_model_list_sync_leaves_the_list_a_model_declares_not() {
        let dir = tmp_dir("model-list-modalities-one");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "modalities-one");
        let config = instance.config_root.as_path().join("opencode.json");
        let seeded = r#"{"provider": {"list-prov": {"models": {"glm-4.5": {
          "name": "Old",
          "modalities": {"input": ["text"], "output": ["text"]}
        }}}}}"#;
        std::fs::write(&config, seeded).unwrap();
        let mut provider = listed_provider("list-prov");
        provider.model_list.truncate(1);
        provider.model_list[0].input_modalities = vec![Modality::Text, Modality::Image];
        let lines = [
            "provider.list-prov.models.glm-4.5.name: Old -> GLM-4.5",
            "provider.list-prov.models.glm-4.5.limit.context: (absent) -> 128000",
            "provider.list-prov.models.glm-4.5.limit.output: (absent) -> 4096",
            "provider.list-prov.models.glm-4.5.modalities.input: [\"text\"] -> [\"text\",\"image\"]",
            "provider.list-prov.models.glm-4.5: keeps (none)",
            "provider.list-prov.models: keeps (none)",
        ];

        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.edits, lines);

        let outcome = commit_sync(&instance, &adapter, &provider).unwrap();
        assert_eq!(outcome.applied, lines);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after["provider"]["list-prov"]["models"]["glm-4.5"]["modalities"],
            serde_json::json!({"input": ["text", "image"], "output": ["text"]})
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A sync unions the declared words with the user's own: a hand-added
    /// `pdf` or custom word on a declared leaf survives, once.
    #[test]
    fn a_model_list_sync_keeps_a_users_modality_words() {
        let dir = tmp_dir("model-list-modalities-keep");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "modalities-keep");
        let config = instance.config_root.as_path().join("opencode.json");
        let seeded = r#"{"provider": {"list-prov": {"models": {"glm-4.5": {
          "name": "Old",
          "modalities": {"input": ["text", "pdf", "custom-word", "pdf"]}
        }}}}}"#;
        std::fs::write(&config, seeded).unwrap();
        let mut provider = listed_provider("list-prov");
        provider.model_list.truncate(1);
        provider.model_list[0].input_modalities = vec![Modality::Text, Modality::Image];
        provider.model_list[0].output_modalities = vec![Modality::Text];

        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert!(
            preview.edits.iter().any(|line| line
                == "provider.list-prov.models.glm-4.5.modalities.input: [\"text\",\"pdf\",\"custom-word\",\"pdf\"] -> [\"text\",\"image\",\"pdf\",\"custom-word\"]"),
            "{:?}",
            preview.edits
        );

        commit_sync(&instance, &adapter, &provider).unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after["provider"]["list-prov"]["models"]["glm-4.5"]["modalities"],
            serde_json::json!({"input": ["text", "image", "pdf", "custom-word"], "output": ["text"]})
        );

        let first = std::fs::read_to_string(&config).unwrap();
        commit_sync(&instance, &adapter, &provider).unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), first);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A model that declares `pdf` syncs the word onto the leaf.
    #[test]
    fn a_model_list_sync_writes_a_declared_pdf_modality() {
        let dir = tmp_dir("model-list-modalities-pdf");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "modalities-pdf");
        let config = instance.config_root.as_path().join("opencode.json");
        let seeded = r#"{"provider": {"list-prov": {"models": {"glm-4.5": {
          "name": "Old",
          "modalities": {"input": ["text"]}
        }}}}}"#;
        std::fs::write(&config, seeded).unwrap();
        let mut provider = listed_provider("list-prov");
        provider.model_list.truncate(1);
        provider.model_list[0].input_modalities = vec![Modality::Text, Modality::Pdf];

        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert!(
            preview.edits.iter().any(|line| line
                == "provider.list-prov.models.glm-4.5.modalities.input: [\"text\"] -> [\"text\",\"pdf\"]"),
            "{:?}",
            preview.edits
        );
        commit_sync(&instance, &adapter, &provider).unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after["provider"]["list-prov"]["models"]["glm-4.5"]["modalities"]["input"],
            serde_json::json!(["text", "pdf"])
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A modality value on disk goes by the redaction policy: one that is not
    /// a list is shown as it is, and a list holding a word the policy hides
    /// takes the whole line into hiding.
    #[test]
    fn a_model_list_preview_shows_a_modality_value_by_the_policy() {
        let dir = tmp_dir("model-list-modalities-policy");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "modalities-policy");
        let config = instance.config_root.as_path().join("opencode.json");
        let seeded = r#"{"provider": {"list-prov": {"models": {"glm-4.5": {
          "name": "Old",
          "modalities": {"input": "text", "output": ["text", "sk-abc"]}
        }}}}}"#;
        std::fs::write(&config, seeded).unwrap();
        let mut provider = listed_provider("list-prov");
        provider.model_list.truncate(1);
        provider.model_list[0].input_modalities = vec![Modality::Text];
        provider.model_list[0].output_modalities = vec![Modality::Text, Modality::Image];

        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert_eq!(
            preview.edits,
            [
                "provider.list-prov.models.glm-4.5.name: Old -> GLM-4.5",
                "provider.list-prov.models.glm-4.5.limit.context: (absent) -> 128000",
                "provider.list-prov.models.glm-4.5.limit.output: (absent) -> 4096",
                "provider.list-prov.models.glm-4.5.modalities.input: text -> [\"text\"]",
                "provider.list-prov.models.glm-4.5.modalities.output: [REDACTED] -> [REDACTED]",
                "provider.list-prov.models.glm-4.5: keeps (none)",
                "provider.list-prov.models: keeps (none)",
            ]
        );
        assert_eq!(
            preview.redacted_fields,
            ["provider.list-prov.models.glm-4.5.modalities.output"]
        );

        commit_sync(&instance, &adapter, &provider).unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        // The preview hides the line, but the union keeps the user's word in the file.
        assert_eq!(
            after["provider"]["list-prov"]["models"]["glm-4.5"]["modalities"],
            serde_json::json!({"input": ["text"], "output": ["text", "image", "sk-abc"]})
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Under a provider id that names a secret, the two lists are hidden like
    /// every other field of that entry, list or no list on disk.
    #[test]
    fn a_model_list_preview_hides_the_modalities_under_a_provider_id_naming_a_secret() {
        let dir = tmp_dir("model-list-modalities-secret");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "modalities-secret");
        let config = instance.config_root.as_path().join("opencode.json");
        std::fs::write(&config, r#"{"provider": {"auth-prov": {"models": {}}}}"#).unwrap();
        let mut provider = listed_provider("auth-prov");
        provider.model_list.truncate(1);
        provider.model_list[0].input_modalities = vec![Modality::Text];
        provider.model_list[0].output_modalities = vec![Modality::Text];

        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        let lists: Vec<&str> = preview
            .edits
            .iter()
            .map(String::as_str)
            .filter(|line| line.contains(".modalities."))
            .collect();
        assert_eq!(
            lists,
            [
                "provider.auth-prov.models.glm-4.5.modalities.input: (absent) -> [REDACTED]",
                "provider.auth-prov.models.glm-4.5.modalities.output: (absent) -> [REDACTED]",
            ]
        );
        assert_eq!(
            preview.redacted_fields,
            [
                "provider.auth-prov.models.glm-4.5.name",
                "provider.auth-prov.models.glm-4.5.limit.context",
                "provider.auth-prov.models.glm-4.5.limit.output",
                "provider.auth-prov.models.glm-4.5.modalities.input",
                "provider.auth-prov.models.glm-4.5.modalities.output",
            ]
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The preview writes nothing: it lists each leaf the sync would write
    /// and what it would leave alone, and no value is hidden.
    #[test]
    fn a_model_list_preview_is_read_only_and_lists_leaves() {
        let dir = tmp_dir("model-list-preview");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "preview");
        let config = instance.config_root.as_path().join("opencode.json");
        std::fs::write(&config, SEEDED_MODELS).unwrap();
        let provider = listed_provider("list-prov");

        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.surface_id, "opencode.json");
        assert_eq!(preview.redacted_fields, Vec::<String>::new());
        assert_eq!(
            preview.edits.iter().map(String::as_str).collect::<Vec<_>>(),
            SEEDED_LINES
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), SEEDED_MODELS);
        assert_eq!(entries_under(&instance), ["opencode.json"]);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The entry is what the models go under, so a provider with none on
    /// the surface is refused: the preview warns, the commit fails, and no
    /// byte moves.
    #[test]
    fn a_model_list_sync_refuses_a_provider_with_no_entry_on_the_surface() {
        let dir = tmp_dir("model-list-absent");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let provider = listed_provider("list-prov");

        let instance = instance_in(&dir, "opencode", "absent");
        let config = instance.config_root.as_path().join("opencode.json");
        let original = br#"{"provider": {"other": {"npm": "@ai-sdk/openai-compatible"}}}"#;
        std::fs::write(&config, original).unwrap();
        let preview = preview_provider_change(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(preview.edits.is_empty(), "{preview:?}");
        assert!(
            preview.warnings.iter().any(|warning| warning.contains(
                "`provider.list-prov` is absent from `opencode.json`; apply the provider first"
            )),
            "{preview:?}"
        );
        match commit_sync(&instance, &adapter, &provider) {
            Err(CoreError::Validation { field, reason }) => {
                assert_eq!(field, "provider");
                assert!(reason.contains("apply the provider first"), "{reason}");
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert_eq!(std::fs::read(&config).unwrap(), original.to_vec());

        // With no file at all, none is created.
        let bare = instance_in(&dir, "opencode", "bare");
        assert!(
            matches!(
                commit_sync(&bare, &adapter, &provider),
                Err(CoreError::Validation { field, .. }) if field == "provider"
            ),
            "no entry, so nothing to list under"
        );
        assert_eq!(entries_under(&bare), Vec::<String>::new());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `OpenCode` and `MiMo Code` document the `models` map and take the
    /// list in their entry. Codex CLI takes it in its catalog file instead,
    /// and Kilo CLI, which documents no `models` map, refuses.
    #[test]
    fn a_model_list_goes_only_where_the_harness_documents_a_models_map() {
        let dir = tmp_dir("model-list-harnesses");
        let provider = listed_provider("list-prov");
        let documented: Vec<Box<dyn Adapter>> = vec![
            Box::new(crate::adapters::opencode::OpenCodeAdapter::new().unwrap()),
            Box::new(crate::adapters::mimo::MimoAdapter::new().unwrap()),
        ];
        for adapter in &documented {
            let instance = instance_in(&dir, adapter.id().as_str(), "listed");
            commit_add(&instance, adapter.as_ref(), &provider);
            let path = commit_sync(&instance, adapter.as_ref(), &provider)
                .unwrap()
                .path;
            let after = load_surface_value(&path, DocumentKind::Jsonc)
                .unwrap()
                .unwrap();
            assert_eq!(
                after["provider"]["list-prov"]["models"]["glm-4.5"]["limit"]["context"],
                128_000,
                "{}",
                adapter.id()
            );
        }

        let codex = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "listed");
        let entry = commit_add(&instance, &codex, &provider).path;
        let before = std::fs::read(&entry).unwrap();
        let synced = commit_sync(&instance, &codex, &provider).unwrap();
        assert_eq!(
            std::fs::read(&entry).unwrap(),
            before,
            "a codex sync leaves its entry alone"
        );
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        assert_eq!(synced.extra_paths, vec![catalog_path.clone()]);
        let catalog: Value =
            serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, ["glm-4.5", "glm-4"]);

        let refusing: [(Box<dyn Adapter>, &str); 1] = [(
            Box::new(crate::adapters::kilocode_cli::KilocodeCliAdapter::new().unwrap()),
            "documents no `models` map",
        )];
        for (adapter, expected) in refusing {
            let instance = instance_in(&dir, adapter.id().as_str(), "listed");
            let entry = commit_add(&instance, adapter.as_ref(), &provider).path;
            let before = std::fs::read(&entry).unwrap();
            let preview = preview_provider_change(
                &instance,
                adapter.as_ref(),
                &ProviderChange::SyncModelList {
                    provider: &provider,
                },
            );
            assert!(!preview.supported, "{}: {preview:?}", adapter.id());
            assert!(
                preview
                    .unsupported_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains(expected)),
                "{}: {preview:?}",
                adapter.id()
            );
            match commit_sync(&instance, adapter.as_ref(), &provider) {
                Err(CoreError::UnsupportedOperation { operation, .. }) => {
                    assert_eq!(operation, "sync_model_list");
                }
                other => panic!("{}: expected the refusal, got {other:?}", adapter.id()),
            }
            assert_eq!(std::fs::read(&entry).unwrap(), before, "{}", adapter.id());
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A `models` map, a model entry or a `limit` that is not an object
    /// cannot take the merge; the commit refuses instead of replacing it.
    #[test]
    fn a_model_list_sync_refuses_to_replace_what_is_not_an_object() {
        let dir = tmp_dir("model-list-not-object");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "not-object");
        let config = instance.config_root.as_path().join("opencode.json");
        let provider = listed_provider("list-prov");
        let cases = [
            (
                r#"{"provider": {"list-prov": "not an entry"}}"#,
                "`provider.list-prov` on `opencode.json`",
            ),
            (
                r#"{"provider": {"list-prov": {"models": ["glm-4.5"]}}}"#,
                "`provider.list-prov.models` on `opencode.json`",
            ),
            (
                r#"{"provider": {"list-prov": {"models": {"glm-4.5": "custom"}}}}"#,
                "`provider.list-prov.models.glm-4.5` on `opencode.json`",
            ),
            (
                r#"{"provider": {"list-prov": {"models": {"glm-4.5": {"limit": 5}}}}}"#,
                "`provider.list-prov.models.glm-4.5.limit` on `opencode.json`",
            ),
        ];
        for (seed, named) in cases {
            std::fs::write(&config, seed).unwrap();
            let err = commit_sync(&instance, &adapter, &provider).unwrap_err();
            assert!(
                err.to_string().contains(named) && err.to_string().contains("is not an object"),
                "{named}: {err}"
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), seed);
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A definition built in code skips the loader's checks, so the sync
    /// keeps them itself: a model id that is blank or holds a control
    /// character is refused, and a zero limit is left out.
    #[test]
    fn a_model_list_sync_holds_a_definition_built_in_code_to_the_loader_rules() {
        let dir = tmp_dir("model-list-loader-rules");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "rules");
        let config = instance.config_root.as_path().join("opencode.json");
        let seed = SEEDED_MODELS;
        std::fs::write(&config, seed).unwrap();

        for id in ["", "  ", "glm\n-4.5"] {
            let mut provider = listed_provider("list-prov");
            provider.model_list[1].id = id.to_owned();
            match commit_sync(&instance, &adapter, &provider) {
                Err(CoreError::Validation { field, reason }) => {
                    assert_eq!(field, "model_list.id");
                    assert!(
                        reason.contains("blank or holds a control character"),
                        "{reason}"
                    );
                }
                other => panic!("{id:?}: expected the refusal, got {other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&config).unwrap(), seed);
        }

        let mut provider = listed_provider("list-prov");
        provider.model_list[0].limits.output_tokens = Some(0);
        let outcome = commit_sync(&instance, &adapter, &provider).unwrap();
        assert!(
            !outcome
                .applied
                .iter()
                .any(|line| line.contains("limit.output")),
            "{:?}",
            outcome.applied
        );
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after["provider"]["list-prov"]["models"]["glm-4.5"]["limit"],
            serde_json::json!({"context": 128_000, "input": 9000})
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The op carries the entry as it was read, and the engine checks it
    /// before it writes: an entry that changed since makes the write refuse,
    /// the refusal carries no value from the file, and the document stands.
    #[test]
    fn a_model_list_planned_against_an_earlier_read_writes_nothing() {
        let dir = tmp_dir("model-list-stale");
        let adapter = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "stale");
        let config = instance.config_root.as_path().join("opencode.json");
        let sentinel = "not-shaped-like-a-key-sentinel-12345";
        std::fs::write(
            &config,
            serde_json::json!({
                "provider": {"list-prov": {"models": {"mine": {
                    "options": {"headers": {"X-Trace": sentinel}}
                }}}}
            })
            .to_string(),
        )
        .unwrap();
        let provider = listed_provider("list-prov");
        let surfaces = adapter.config_surfaces();
        let plan = plan_change_with_removed_models(
            &instance,
            &adapter,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
            &surfaces,
            &[],
        )
        .unwrap();
        assert_eq!(plan.ops.len(), 1, "one merge carries the whole list");
        let as_read = load_surface_value(&config, DocumentKind::Jsonc)
            .unwrap()
            .unwrap();

        let mut value = as_read.clone();
        superai_config::executor::apply_to_value(&config, &mut value, &plan.ops[0]).unwrap();
        assert_eq!(
            value["provider"]["list-prov"]["models"]["glm-4.5"]["name"],
            "GLM-4.5"
        );
        assert_eq!(
            value["provider"]["list-prov"]["models"]["mine"]["options"]["headers"]["X-Trace"],
            sentinel,
            "the user's keys ride along untouched"
        );

        // Each way the entry may have changed since the read.
        let mut added = as_read.clone();
        added["provider"]["list-prov"]["models"]["added"] =
            serde_json::json!({"name": "Added since"});
        let mut removed = as_read.clone();
        removed["provider"]
            .as_object_mut()
            .unwrap()
            .remove("list-prov");
        let mut retuned = as_read;
        retuned["provider"]["list-prov"]["npm"] = serde_json::json!("@ai-sdk/openai");
        for mut value in [added, removed, retuned] {
            let before = value.clone();
            let err = superai_config::executor::apply_to_value(&config, &mut value, &plan.ops[0])
                .unwrap_err();
            assert!(
                matches!(err, ConfigError::OperationConflict { .. }),
                "{err:?}"
            );
            let shown = err.to_string();
            assert!(
                !shown.contains(sentinel) && !shown.contains("Added since"),
                "the refusal tells values: {shown}"
            );
            assert_eq!(value, before);
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    const MAP_NAME: &str = "Provider map";
    const MAP_DOC: &str = "docs/harness-configs/opencode.md";
    const MAP_VERIFIED: &str = "2026-08-25";

    /// A provider-map harness whose one surface is a `kind` document, for
    /// the formats no `OpenCode` fork reads today.
    #[derive(Debug)]
    struct ProviderMapOf(DocumentKind);

    impl Adapter for ProviderMapOf {
        fn id(&self) -> HarnessId {
            HarnessId::from_validated_const("provider-map")
        }
        fn display_name(&self) -> &str {
            MAP_NAME
        }
        fn product_status(&self) -> crate::adapter::ProductStatus {
            crate::adapter::ProductStatus::Active
        }
        fn supported_platforms(&self) -> Vec<crate::adapter::Platform> {
            Vec::new()
        }
        fn adapter_revision(&self) -> &str {
            crate::adapter::ADAPTER_REVISION
        }
        fn research_doc_link(&self) -> &str {
            MAP_DOC
        }
        fn last_verified_date(&self) -> &str {
            MAP_VERIFIED
        }
        fn detection(&self) -> crate::adapter::DetectionResult {
            crate::adapter::DetectionResult::absent(Vec::new())
        }
        fn config_surfaces(&self) -> Vec<ConfigSurface> {
            let mut surface = ConfigSurface::new(
                "map.cfg",
                crate::adapter::PathResolver::fallback_only("map.cfg"),
                self.0,
                crate::adapter::ConfigScope::User,
                crate::adapter::SurfaceOwnership::UserEditable,
            );
            surface.owned_selectors = vec!["provider".to_owned(), "model".to_owned()];
            vec![surface]
        }
        fn supported_operations(&self) -> Vec<(String, crate::state::AdapterSupport)> {
            crate::adapters::all_operations_full()
        }
        fn plan_mirror_exclusions(&self) -> Vec<String> {
            Vec::new()
        }
        fn plan_wrapper(&self, _instance: &Instance) -> Result<crate::adapter::WrapperPlan> {
            Ok(crate::adapter::WrapperPlan::new("test"))
        }
        fn scan_candidates(&self) -> Vec<String> {
            Vec::new()
        }
        fn validate_instance(&self, _instance: &Instance) -> Result<()> {
            Ok(())
        }
        fn provider_shape(&self) -> Option<ProviderShape> {
            Some(ProviderShape::OpenCodeProviderMap)
        }
        fn documents_provider_models(&self) -> bool {
            true
        }
    }

    /// A yaml provider map takes the list; a toml one is refused before
    /// anything is built, since its writer would split a model id on the dot.
    #[test]
    fn a_model_list_is_written_to_yaml_and_refused_on_toml() {
        let dir = tmp_dir("model-list-formats");
        let provider = listed_provider("list-prov");
        let seeds = [
            (
                DocumentKind::Yaml,
                "provider:\n  list-prov:\n    npm: \"@ai-sdk/openai-compatible\"\n",
            ),
            (
                DocumentKind::Toml,
                "[provider.list-prov]\nnpm = \"@ai-sdk/openai-compatible\"\n",
            ),
        ];
        for (kind, seed) in seeds {
            let adapter = ProviderMapOf(kind);
            let instance = instance_in(&dir, "provider-map", "format");
            let config = instance.config_root.as_path().join("map.cfg");
            std::fs::write(&config, seed).unwrap();
            let outcome = commit_sync(&instance, &adapter, &provider);
            if kind == DocumentKind::Toml {
                let preview = preview_provider_change(
                    &instance,
                    &adapter,
                    &ProviderChange::SyncModelList {
                        provider: &provider,
                    },
                );
                assert!(!preview.supported, "{preview:?}");
                assert!(
                    preview
                        .unsupported_reason
                        .as_deref()
                        .is_some_and(|reason| reason.contains("toml")),
                    "{preview:?}"
                );
                assert!(matches!(
                    outcome,
                    Err(CoreError::UnsupportedOperation {
                        operation,
                        ..
                    }) if operation == "sync_model_list"
                ));
                assert_eq!(std::fs::read_to_string(&config).unwrap(), seed);
                continue;
            }
            outcome.unwrap();
            let after = load_surface_value(&config, kind).unwrap().unwrap();
            assert_eq!(
                after["provider"]["list-prov"]["models"]["glm-4.5"],
                serde_json::json!({
                    "name": "GLM-4.5",
                    "limit": {"context": 128_000, "output": 4096}
                })
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A strict-Json surface with no file yet, or a blank one, takes the
    /// provider into a fresh document, as a JSONC or YAML surface does.
    #[test]
    fn a_json_surface_without_a_document_takes_the_provider_into_a_fresh_one() {
        let dir = tmp_dir("json-fresh");
        let zc = crate::adapters::zcode::ZcodeAdapter::new().unwrap();
        let provider = universal_provider("pin-prov");
        for (name, seed) in [("absent", None), ("blank", Some("\n  \n"))] {
            let instance = instance_in(&dir, "zcode", name);
            if let Some(seed) = seed {
                std::fs::write(instance.config_root.as_path().join("config.json"), seed).unwrap();
            }
            let outcome = commit_add(&instance, &zc, &provider);
            let after = load_surface_value(&outcome.path, DocumentKind::Json)
                .unwrap()
                .unwrap();
            assert_eq!(after["provider"], "pin-prov", "{name}");
            assert_eq!(
                after["options"]["baseUrl"], "https://api.example.com/v1",
                "{name}"
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    fn zed() -> crate::adapters::zed_acp::ZedAcpAdapter {
        crate::adapters::zed_acp::ZedAcpAdapter::new().unwrap()
    }

    /// `listed_provider` under an id Zed derives its key variable from; the
    /// provider declares that variable.
    fn zed_provider(id: &str) -> ProviderDefinition {
        let mut provider = listed_provider(id);
        provider.auth.env_var_names = vec![format!(
            "{}_API_KEY",
            id.to_ascii_uppercase().replace('-', "_")
        )];
        provider
    }

    /// Where the Zed that superai's wrapper launches reads an instance's
    /// settings: the wrapper's `XDG_CONFIG_HOME`, then `zed/settings.json`.
    fn zed_settings(instance: &Instance) -> PathBuf {
        let xdg = zed()
            .plan_wrapper(instance)
            .unwrap()
            .env_vars
            .into_iter()
            .find(|(name, _)| name == "XDG_CONFIG_HOME")
            .map_or_else(PathBuf::new, |(_, value)| PathBuf::from(value));
        xdg.join("zed").join("settings.json")
    }

    /// `seed` as the user left it in that settings file, which the wrapper's
    /// Zed may not have created yet; the file is returned.
    fn seed_zed(instance: &Instance, seed: &str) -> PathBuf {
        let config = zed_settings(instance);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, seed).unwrap();
        config
    }

    /// The warnings a render of `provider` for Zed carries.
    fn zed_render_warnings(instance: &Instance, provider: &ProviderDefinition) -> Vec<String> {
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(provider, None, &zed(), instance)
        else {
            panic!("zed must render the provider")
        };
        render.warnings
    }

    /// The first `available_models` item a commit wrote for `provider`, if any.
    fn zed_first_item(instance: &Instance, provider: &ProviderDefinition) -> Option<Value> {
        let outcome = commit_add(instance, &zed(), provider);
        let doc = load_surface_value(&outcome.path, DocumentKind::Json).ok()??;
        doc["language_models"]["openai_compatible"][provider.id.as_str()]["available_models"]
            .as_array()
            .and_then(|items| items.first())
            .cloned()
    }

    /// Zed puts `<id>_API_KEY` in upper snake case (its `api_compatible.rs`),
    /// so a digit beside a letter starts a word; a capital is not traced.
    #[test]
    fn zed_key_variable_is_the_id_in_upper_snake_case() {
        for (id, expected) in [
            ("minimax", "MINIMAX_API_KEY"),
            ("my-gateway", "MY_GATEWAY_API_KEY"),
            ("my_gateway", "MY_GATEWAY_API_KEY"),
            ("glm4", "GLM_4_API_KEY"),
            ("deepseek-v3", "DEEPSEEK_V_3_API_KEY"),
            ("provider-2", "PROVIDER_2_API_KEY"),
        ] {
            assert_eq!(zed_api_key_var(id).as_deref(), Some(expected), "{id}");
        }
        for id in [
            "myGateway",
            "MiniMax",
            "my.gateway",
            "prov-δelta",
            "my gateway",
        ] {
            assert_eq!(zed_api_key_var(id), None, "{id}");
        }
    }

    /// A Zed `settings.json` as a user left it: their own model first, an effort
    /// and capabilities of their own on one of the provider's, a provider beside it.
    const SEEDED_ZED: &str = r#"{
  "unmodelledKey": "preserve-me",
  "language_models": {
    "openai": {"available_models": [{"name": "gpt-5.2", "max_tokens": 272000}]},
    "openai_compatible": {
      "my-gateway": {"api_url": "https://other.example.com/v1"},
      "list-prov": {
        "api_url": "https://old.example.com/v1",
        "custom_headers": {"X-Trace": "on"},
        "available_models": [
          {"name": "my-model", "display_name": "Mine", "max_tokens": 4096},
          {"name": "glm-4.5", "display_name": "Old name", "max_tokens": 1000, "reasoning_effort": "low", "capabilities": {"interleaved_reasoning": true, "max_tokens_parameter": true, "tools": false}}
        ]
      }
    }
  }
}
"#;

    /// What a render reports over [`SEEDED_ZED`], in order. An item is named
    /// by its model and by the keys written into it; no value from the file.
    const ZED_SEEDED_LINES: [&str; 8] = [
        "language_models.openai_compatible.list-prov.api_url: https://old.example.com/v1 -> https://api.example.com/v1",
        "language_models.openai_compatible.list-prov: keeps custom_headers",
        "agent.default_model.provider: (absent) -> list-prov",
        "agent.default_model.model: (absent) -> glm-4.5",
        "agent.default_model: keeps (none)",
        "language_models.openai_compatible.list-prov.available_models[name=glm-4.5]: (present) -> name, display_name, max_tokens, max_output_tokens, capabilities",
        "language_models.openai_compatible.list-prov.available_models[name=glm-4.5]: keeps reasoning_effort, capabilities.interleaved_reasoning, capabilities.max_tokens_parameter",
        "language_models.openai_compatible.list-prov.available_models: keeps my-model",
    ];

    /// Zed takes `max_tokens` as the context window, so a model without one
    /// is left out and named in a warning; a retired model is not offered.
    #[test]
    fn zed_lists_each_model_that_declares_a_context_window() {
        let dir = tmp_dir("zed-window");
        let zed = zed();
        let provider = zed_provider("list-prov");

        let instance = instance_in(&dir, "zed-acp", "window");
        let outcome = commit_add(&instance, &zed, &provider);
        // A fresh instance has no `zed/` yet; the entry goes where the wrapped Zed reads.
        assert_eq!(outcome.path, zed_settings(&instance));
        assert!(
            !instance
                .config_root
                .as_path()
                .join("settings.json")
                .exists(),
            "nothing lands at the root of the instance"
        );
        assert_eq!(
            load_surface_value(&outcome.path, DocumentKind::Json)
                .unwrap()
                .unwrap(),
            serde_json::json!({
                "language_models": {"openai_compatible": {"list-prov": {
                    "api_url": "https://api.example.com/v1",
                    "available_models": [
                        {"name": "glm-4.5", "display_name": "GLM-4.5", "max_tokens": 128_000, "max_output_tokens": 4_096, "capabilities": {"tools": false, "images": false, "parallel_tool_calls": false, "prompt_cache_key": false, "chat_completions": true}}
                    ]
                }}},
                "agent": {"default_model": {"provider": "list-prov", "model": "glm-4.5"}}
            }),
            "the endpoint, one item per listed model, and the default model"
        );
        assert_eq!(
            outcome.applied,
            [
                "language_models.openai_compatible.list-prov.api_url: (absent) -> https://api.example.com/v1",
                "language_models.openai_compatible.list-prov: keeps (none)",
                "agent.default_model.provider: (absent) -> list-prov",
                "agent.default_model.model: (absent) -> glm-4.5",
                "agent.default_model: keeps (none)",
                "language_models.openai_compatible.list-prov.available_models[name=glm-4.5]: (absent) -> name, display_name, max_tokens, max_output_tokens, capabilities",
                "language_models.openai_compatible.list-prov.available_models[name=glm-4.5]: keeps (none)",
                "language_models.openai_compatible.list-prov.available_models: keeps (none)",
            ]
        );
        let skipped = "model `glm-4` of provider `list-prov` declares no context window; zed requires one, so it is left out of `available_models`";
        assert!(
            outcome.warnings.iter().any(|warning| warning == skipped),
            "{:?}",
            outcome.warnings
        );

        // With no model that has a window, no `available_models` array is written.
        let mut windowless = zed_provider("list-prov");
        windowless.model_list[0].limits.context_tokens = Some(0);
        let instance = instance_in(&dir, "zed-acp", "windowless");
        let outcome = commit_add(&instance, &zed, &windowless);
        assert_eq!(
            load_surface_value(&outcome.path, DocumentKind::Json)
                .unwrap()
                .unwrap(),
            serde_json::json!({
                "language_models": {"openai_compatible": {"list-prov": {
                    "api_url": "https://api.example.com/v1"
                }}},
                "agent": {"default_model": {"provider": "list-prov", "model": "glm-4.5"}}
            })
        );
        for model in ["glm-4.5", "glm-4"] {
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(&format!(
                        "model `{model}` of provider `list-prov` declares no context window"
                    ))),
                "{model}: {:?}",
                outcome.warnings
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `max_tokens` is the declared context window; without one, input
    /// plus output stands in, and output is written on its own either way.
    #[test]
    fn zed_window_holds_prompt_and_reply() {
        let dir = tmp_dir("zed-window-table");
        let cases: [(
            Option<u64>,
            Option<u64>,
            Option<u64>,
            Option<u64>,
            Option<u64>,
        ); 8] = [
            // (input, context, output, max_tokens, max_output_tokens)
            (
                Some(272_000),
                Some(400_000),
                Some(128_000),
                Some(400_000),
                Some(128_000),
            ),
            (
                None,
                Some(204_800),
                Some(131_072),
                Some(204_800),
                Some(131_072),
            ),
            (None, Some(204_800), None, Some(204_800), None),
            (
                Some(500_000),
                Some(400_000),
                Some(128_000),
                Some(400_000),
                Some(128_000),
            ),
            (None, Some(1_000), Some(0), Some(1_000), None),
            (
                Some(10_000),
                Some(0),
                Some(1_000),
                Some(11_000),
                Some(1_000),
            ),
            (Some(10_000), None, None, Some(10_000), None),
            (None, None, Some(1_000), None, None),
        ];
        for (index, (input, context, output, max_tokens, max_output)) in cases.iter().enumerate() {
            let mut provider = zed_provider("list-prov");
            provider.model_list.truncate(1);
            provider.model_list[0].limits = crate::provider::ModelLimits {
                input_tokens: *input,
                context_tokens: *context,
                output_tokens: *output,
            };
            let instance = instance_in(&dir, "zed-acp", &format!("window-{index}"));
            let item = zed_first_item(&instance, &provider);
            if let Some(max) = max_tokens {
                let item = item.unwrap_or_else(|| panic!("case {index} must list a model"));
                assert_eq!(item["max_tokens"], *max, "case {index}");
                match max_output {
                    Some(out) => assert_eq!(item["max_output_tokens"], *out, "case {index}"),
                    None => assert!(
                        item.get("max_output_tokens").is_none(),
                        "case {index}: {item}"
                    ),
                }
            } else {
                assert!(item.is_none(), "case {index}: {item:?}");
                let warnings = zed_render_warnings(&instance, &provider);
                assert!(
                    warnings
                        .iter()
                        .any(|warning| warning.contains("declares no context window")),
                    "case {index}: {warnings:?}"
                );
            }
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An input plus output fallback past `u64::MAX` lists no model and
    /// wraps nothing; a declared context is used as it stands.
    #[test]
    fn zed_window_overflow_skips_the_model() {
        let dir = tmp_dir("zed-window-overflow");
        let mut provider = zed_provider("list-prov");
        provider.model_list.truncate(1);
        provider.model_list[0].limits.context_tokens = None;
        provider.model_list[0].limits.input_tokens = Some(u64::MAX);
        provider.model_list[0].limits.output_tokens = Some(1);
        let instance = instance_in(&dir, "zed-acp", "overflow");
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(&provider, None, &zed(), &instance)
        else {
            panic!("an overflowing window must still render the endpoint")
        };
        assert!(
            render
                .warnings
                .iter()
                .any(|warning| warning.contains("overflows")),
            "{:?}",
            render.warnings
        );
        assert!(zed_first_item(&instance, &provider).is_none());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The written capabilities follow the model data: tools and images
    /// follow the model, the rest are the constants Zed defaults to.
    #[test]
    fn zed_capabilities_follow_the_model_data() {
        let dir = tmp_dir("zed-capabilities");
        let mut provider = zed_provider("list-prov");
        provider.model_list.truncate(1);
        provider.model_list[0].input_modalities = vec![Modality::Text, Modality::Image];
        provider.model_list[0].supports_tools = true;
        let instance = instance_in(&dir, "zed-acp", "capable");
        let item = zed_first_item(&instance, &provider).expect("the model is listed");
        assert_eq!(
            item["capabilities"],
            serde_json::json!({
                "tools": true,
                "images": true,
                "parallel_tool_calls": false,
                "prompt_cache_key": false,
                "chat_completions": true,
            })
        );

        let provider = zed_provider("list-prov");
        let instance = instance_in(&dir, "zed-acp", "plain");
        let item = zed_first_item(&instance, &provider).expect("the model is listed");
        assert_eq!(
            item["capabilities"],
            serde_json::json!({
                "tools": false,
                "images": false,
                "parallel_tool_calls": false,
                "prompt_cache_key": false,
                "chat_completions": true,
            })
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The render merges onto the entry and onto the item: the user's model and keys
    /// outlive it, the endpoint, name and window follow the provider, in the file Zed reads.
    #[test]
    fn zed_render_keeps_the_users_models_and_their_keys() {
        let dir = tmp_dir("zed-keeps");
        let zed = zed();
        let instance = instance_in(&dir, "zed-acp", "keeps");
        let config = seed_zed(&instance, SEEDED_ZED);
        let provider = zed_provider("list-prov");

        let preview = preview_provider_change(
            &instance,
            &zed,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.path, config);
        assert_eq!(preview.surface_id, "zed/settings.json");
        assert_eq!(preview.redacted_fields, Vec::<String>::new());
        assert_eq!(
            preview.edits.iter().map(String::as_str).collect::<Vec<_>>(),
            ZED_SEEDED_LINES
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            SEEDED_ZED,
            "a preview writes nothing"
        );

        let outcome = commit_add(&instance, &zed, &provider);
        assert_eq!(outcome.applied, ZED_SEEDED_LINES);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after["language_models"]["openai_compatible"]["list-prov"],
            serde_json::json!({
                "api_url": "https://api.example.com/v1",
                "custom_headers": {"X-Trace": "on"},
                "available_models": [
                    {"name": "my-model", "display_name": "Mine", "max_tokens": 4096},
                    {"name": "glm-4.5", "display_name": "GLM-4.5", "max_tokens": 128_000, "max_output_tokens": 4_096, "reasoning_effort": "low", "capabilities": {"interleaved_reasoning": true, "max_tokens_parameter": true, "tools": false, "images": false, "parallel_tool_calls": false, "prompt_cache_key": false, "chat_completions": true}}
                ]
            })
        );
        assert_eq!(
            after["agent"]["default_model"],
            serde_json::json!({"provider": "list-prov", "model": "glm-4.5"})
        );
        let seeded: Value = serde_json::from_str(SEEDED_ZED).unwrap();
        for untouched in [
            "unmodelledKey",
            "language_models.openai",
            "language_models.openai_compatible.my-gateway",
        ] {
            assert_eq!(
                value_at(&after, untouched),
                value_at(&seeded, untouched),
                "{untouched}"
            );
        }
        assert!(
            superai_config::backup::list_backups(&config).is_ok_and(|backups| !backups.is_empty())
        );

        let first = std::fs::read_to_string(&config).unwrap();
        commit_add(&instance, &zed, &provider);
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            first,
            "a second commit rewrites nothing"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Each item op carries its item as it was read, so the engine refuses one that
    /// was retuned, dropped or added since; the refusal prints nothing from the file.
    #[test]
    fn a_zed_item_planned_against_an_earlier_read_writes_nothing() {
        let dir = tmp_dir("zed-stale");
        let zed = zed();
        let instance = instance_in(&dir, "zed-acp", "stale");
        let config = zed_settings(&instance);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let sentinel = "not-shaped-like-a-key-sentinel-12345";
        let array = "language_models.openai_compatible.list-prov.available_models";
        let document = |models: Value| {
            serde_json::json!({"language_models": {"openai_compatible": {"list-prov": {
                "available_models": models
            }}}})
        };
        let with_item = |effort: &str| {
            document(serde_json::json!([
                {"name": "glm-4.5", "max_tokens": 1000, "reasoning_effort": effort, "api_key": sentinel}
            ]))
        };
        let item_op_of = |plan: &ChangePlan| {
            plan.ops
                .iter()
                .find(|op| matches!(op.kind, EditOperation::AppendIdentityItem { .. }))
                .cloned()
                .expect("one item op per listed model")
        };
        let plan = || {
            plan_change_with_removed_models(
                &instance,
                &zed,
                &ProviderChange::AddOrUpdate {
                    provider: &zed_provider("list-prov"),
                },
                &zed.config_surfaces(),
                &[],
            )
            .unwrap()
        };

        std::fs::write(&config, with_item("low").to_string()).unwrap();
        let item_op = item_op_of(&plan());
        let mut value = with_item("low");
        superai_config::executor::apply_to_value(&config, &mut value, &item_op).unwrap();
        let item = &value_at(&value, array).unwrap()[0];
        assert_eq!(item["max_tokens"], 128_000);
        assert_eq!(item["reasoning_effort"], "low");
        assert_eq!(item["api_key"], sentinel, "an unwritten key rides along");

        for mut value in [with_item("high"), document(serde_json::json!([]))] {
            let before = value.clone();
            let err = superai_config::executor::apply_to_value(&config, &mut value, &item_op)
                .unwrap_err();
            assert!(
                matches!(err, ConfigError::OperationConflict { .. }),
                "{err:?}"
            );
            assert!(
                !err.to_string().contains(sentinel) && !err.to_string().contains("low"),
                "the refusal tells values: {err}"
            );
            assert_eq!(value, before);
        }

        std::fs::write(&config, document(serde_json::json!([])).to_string()).unwrap();
        let item_op = item_op_of(&plan());
        let mut added =
            document(serde_json::json!([{"name": "glm-4.5", "reasoning_effort": "high"}]));
        let before = added.clone();
        let err =
            superai_config::executor::apply_to_value(&config, &mut added, &item_op).unwrap_err();
        assert!(
            matches!(err, ConfigError::OperationConflict { .. }),
            "an item the user added since the read is not replaced: {err:?}"
        );
        assert_eq!(added, before);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Zed reads `<ID>_API_KEY` and nothing else, so a provider declaring
    /// another variable gets no entry: nothing renders, previews or commits.
    #[test]
    fn zed_refuses_a_provider_whose_key_variable_is_not_derived_from_its_id() {
        let dir = tmp_dir("zed-key-variable");
        let zed = zed();
        let instance = instance_in(&dir, "zed-acp", "key");
        let provider = universal_provider("pin-prov");
        let RenderOutcome::Unsupported(reason) =
            render_provider_into_adapter(&provider, None, &zed, &instance)
        else {
            panic!("rendered for a variable Zed does not read")
        };
        assert_eq!(reason.harness, "zed-acp");
        assert!(
            reason.reason.contains("`PIN_PROV_API_KEY`")
                && reason.reason.contains("`UNIVERSAL_API_KEY`"),
            "{}",
            reason.reason
        );
        let change = ProviderChange::AddOrUpdate {
            provider: &provider,
        };
        let preview = preview_provider_change(&instance, &zed, &change);
        assert!(
            !preview.supported && preview.edits.is_empty(),
            "{preview:?}"
        );
        assert_eq!(
            preview.unsupported_reason.as_deref(),
            Some(reason.reason.as_str())
        );
        assert!(matches!(
            commit_provider_change(&instance, &zed, &change, &ProviderChangeOptions::default()),
            Err(CoreError::UnsupportedOperation {
                operation,
                ..
            }) if operation == "add_or_update_provider"
        ));
        assert_eq!(entries_under(&instance), Vec::<String>::new());

        // A capital in the id splits words in Zed's derivation, so none is guessed.
        let provider = zed_provider("myGateway");
        let RenderOutcome::Unsupported(reason) =
            render_provider_into_adapter(&provider, None, &zed, &instance)
        else {
            panic!("rendered under a variable superai cannot derive")
        };
        assert!(reason.reason.contains("lowercase"), "{}", reason.reason);

        // A provider that declares no variable gets its entry, and a warning
        // naming the one Zed reads.
        let mut nameless = zed_provider("list-prov");
        nameless.auth.env_var_names.clear();
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(&nameless, None, &zed, &instance)
        else {
            panic!("a provider without a declared variable did not render")
        };
        assert!(
            render.warnings.iter().any(|warning| warning
                == "provider `list-prov` declares no auth env var; zed reads `LIST_PROV_API_KEY`"),
            "{:?}",
            render.warnings
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Only an `openai_chat` provider has a place under `openai_compatible`.
    #[test]
    fn zed_refuses_providers_that_are_not_openai_chat() {
        let dir = tmp_dir("zed-protocol");
        let zed = zed();
        let instance = instance_in(&dir, "zed-acp", "protocol");
        for protocol in [
            Protocol::Anthropic,
            Protocol::OpenAiResponses,
            Protocol::Gemini,
            Protocol::Other,
        ] {
            let mut provider = zed_provider("list-prov");
            provider.protocol = protocol;
            let RenderOutcome::Unsupported(reason) =
                render_provider_into_adapter(&provider, None, &zed, &instance)
            else {
                panic!("{protocol} rendered")
            };
            assert_eq!(reason.protocol, protocol);
            assert!(
                reason.reason.contains("chat completions"),
                "{}",
                reason.reason
            );
            let change = ProviderChange::AddOrUpdate {
                provider: &provider,
            };
            let preview = preview_provider_change(&instance, &zed, &change);
            assert!(
                !preview.supported && preview.edits.is_empty(),
                "{protocol}: {preview:?}"
            );
            assert!(
                commit_provider_change(&instance, &zed, &change, &ProviderChangeOptions::default())
                    .is_err(),
                "{protocol} committed"
            );
        }
        assert_eq!(entries_under(&instance), Vec::<String>::new());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removal takes the provider's own entry and leaves its neighbours; the
    /// OpenCode-style model list sync is refused for this shape.
    #[test]
    fn zed_removal_takes_the_entry_and_leaves_its_neighbours() {
        let dir = tmp_dir("zed-removal");
        let zed = zed();
        let instance = instance_in(&dir, "zed-acp", "removal");
        let config = seed_zed(&instance, SEEDED_ZED);

        // An id the render would refuse names no entry superai can address:
        // with a dot it would reach a key inside another provider's entry.
        let dotted = ProviderId::new("list-prov.api_url").unwrap();
        let change = ProviderChange::RemoveProvider {
            provider_id: &dotted,
            reassign_to: None,
        };
        let preview = preview_provider_change(&instance, &zed, &change);
        assert!(
            preview.edits.is_empty()
                && preview
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("cannot be a zed entry")),
            "{preview:?}"
        );
        match commit_provider_change(&instance, &zed, &change, &ProviderChangeOptions::default()) {
            Err(CoreError::Validation { field, .. }) => assert_eq!(field, "provider"),
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            SEEDED_ZED,
            "the leaf inside the other entry stays"
        );

        let removed = ProviderId::new("list-prov").unwrap();
        let removal = ProviderChange::RemoveProvider {
            provider_id: &removed,
            reassign_to: None,
        };
        let preview = preview_provider_change(&instance, &zed, &removal);
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.path, config);
        assert_eq!(
            preview.edits,
            ["language_models.openai_compatible.list-prov: (removed)"]
        );
        assert_eq!(preview.redacted_fields, Vec::<String>::new());
        let outcome =
            commit_provider_change(&instance, &zed, &removal, &ProviderChangeOptions::default())
                .unwrap();
        assert_eq!(outcome.applied, preview.edits);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after,
            serde_json::json!({
                "unmodelledKey": "preserve-me",
                "language_models": {
                    "openai": {"available_models": [{"name": "gpt-5.2", "max_tokens": 272_000}]},
                    "openai_compatible": {"my-gateway": {"api_url": "https://other.example.com/v1"}}
                }
            })
        );
        assert!(
            superai_config::backup::list_backups(&config).is_ok_and(|backups| !backups.is_empty())
        );

        let provider = zed_provider("list-prov");
        let preview = preview_provider_change(
            &instance,
            &zed,
            &ProviderChange::SyncModelList {
                provider: &provider,
            },
        );
        assert!(!preview.supported, "{preview:?}");
        assert!(
            preview
                .unsupported_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("another provider shape")),
            "{preview:?}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An `available_models` that is not an array cannot take an item: the
    /// preview names it, the commit fails, and the file stands.
    #[test]
    fn zed_refuses_to_replace_an_available_models_that_is_not_an_array() {
        let dir = tmp_dir("zed-not-array");
        let zed = zed();
        let instance = instance_in(&dir, "zed-acp", "not-array");
        let seed = r#"{"language_models": {"openai_compatible": {"list-prov": {"available_models": "glm-4.5"}}}}"#;
        let config = seed_zed(&instance, seed);
        let change = ProviderChange::AddOrUpdate {
            provider: &zed_provider("list-prov"),
        };
        let preview = preview_provider_change(&instance, &zed, &change);
        assert!(preview.edits.is_empty(), "{preview:?}");
        assert!(
            preview.warnings.iter().any(|warning| warning.contains(
                "`language_models.openai_compatible.list-prov.available_models` on `zed/settings.json` is not an array"
            )),
            "{preview:?}"
        );
        match commit_provider_change(&instance, &zed, &change, &ProviderChangeOptions::default()) {
            Err(CoreError::Validation { field, .. }) => assert_eq!(field, "available_models"),
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&config).unwrap(), seed);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Inspect finds the provider by its endpoint under `openai_compatible`, where
    /// Zed nests it; an entry the catalog lacks is reported under its name.
    #[test]
    fn zed_inspect_sees_the_provider_its_render_wrote() {
        let dir = tmp_dir("zed-inspect");
        let zed = zed();
        let provider = zed_provider("list-prov");
        let providers = std::slice::from_ref(&provider);
        let instance = instance_in(&dir, "zed-acp", "inspect");
        commit_add(&instance, &zed, &provider);
        let report = inspect_effective_provider(&instance, &zed, providers).unwrap();
        assert_eq!(
            report.detected_provider,
            Some(DetectedProvider {
                id: Some("list-prov".to_owned()),
                protocol: Some(Protocol::OpenAiChat),
                endpoint: "https://api.example.com/v1".to_owned(),
            })
        );
        assert_eq!(
            report.model_roles,
            [
                ModelRole {
                    role: "model_provider".to_owned(),
                    selector: "agent.default_model.provider".to_owned(),
                    value: "list-prov".to_owned(),
                    surface: "zed/settings.json".to_owned(),
                },
                ModelRole {
                    role: "model".to_owned(),
                    selector: "agent.default_model.model".to_owned(),
                    value: "glm-4.5".to_owned(),
                    surface: "zed/settings.json".to_owned(),
                },
            ]
        );
        assert_eq!(report.winning_layer.as_deref(), Some("zed/settings.json"));
        assert_eq!(report.compatibility, CompatVerdict::Compatible);

        seed_zed(&instance, SEEDED_ZED);
        let report = inspect_effective_provider(&instance, &zed, providers).unwrap();
        let found = report
            .detected_provider
            .expect("the nested entry is detected");
        assert_eq!(found.id.as_deref(), Some("my-gateway"));
        assert_eq!(found.protocol, None);
        assert_eq!(found.endpoint, "https://other.example.com/v1");
        assert!(report.model_roles.is_empty());
        assert_eq!(report.winning_layer.as_deref(), Some("zed/settings.json"));

        // When `agent.default_model` selects an entry, inspect reports it over
        // an earlier entry in `language_models.openai_compatible`.
        let mut with_default: Value = serde_json::from_str(SEEDED_ZED).unwrap();
        with_default["agent"] =
            serde_json::json!({"default_model": {"provider": "list-prov", "model": "glm-4.5"}});
        seed_zed(&instance, &with_default.to_string());
        let report = inspect_effective_provider(&instance, &zed, providers).unwrap();
        assert_eq!(
            report.detected_provider,
            Some(DetectedProvider {
                id: Some("list-prov".to_owned()),
                protocol: None,
                endpoint: "https://old.example.com/v1".to_owned(),
            })
        );
        assert_eq!(report.model_roles.len(), 2);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Reasoning models get `reasoning_effort: "high"` by default, non-reasoning
    /// models omit the key, and an existing user choice (`low`, `none`) survives re-render.
    #[test]
    fn zed_writes_reasoning_effort_for_reasoning_models_and_keeps_user_choice() {
        let dir = tmp_dir("zed-reasoning");
        let zed = zed();
        let mut provider = zed_provider("list-prov");
        provider.model_list[0].supports_reasoning = true;
        provider.model_list[1].limits.context_tokens = Some(64_000);
        provider.model_list[1].supports_reasoning = false;
        let mut second_reasoning = provider.model_list[0].clone();
        second_reasoning.id = "glm-4.5-air".to_owned();
        second_reasoning.display_name = Some("GLM-4.5 Air".to_owned());
        provider.model_list.push(second_reasoning);

        let instance = instance_in(&dir, "zed-acp", "fresh");
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(&provider, None, &zed, &instance)
        else {
            panic!("expected zed render");
        };
        let rendered_items: Vec<&Value> = render
            .operations
            .iter()
            .filter_map(|op| match &op.kind {
                EditOperation::AppendIdentityItem { value, .. } => Some(value),
                _ => None,
            })
            .collect();
        assert_eq!(rendered_items[0]["reasoning_effort"], "high");
        assert!(rendered_items[1].get("reasoning_effort").is_none());
        assert_eq!(rendered_items[2]["reasoning_effort"], "high");

        let outcome = commit_add(&instance, &zed, &provider);
        let after = load_surface_value(&outcome.path, DocumentKind::Json)
            .unwrap()
            .unwrap();
        let items = after["language_models"]["openai_compatible"]["list-prov"]["available_models"]
            .as_array()
            .unwrap();
        assert_eq!(items[0]["name"], "glm-4.5");
        assert_eq!(items[0]["reasoning_effort"], "high");
        assert_eq!(items[1]["name"], "glm-4");
        assert!(items[1].get("reasoning_effort").is_none());
        assert_eq!(items[2]["name"], "glm-4.5-air");
        assert_eq!(items[2]["reasoning_effort"], "high");

        // User tunes one model to `low`, turns another off with `none`, and clears a third.
        let seeded = instance_in(&dir, "zed-acp", "tuned");
        let config = seed_zed(
            &seeded,
            r#"{
              "language_models": {"openai_compatible": {"list-prov": {
                "api_url": "https://api.example.com/v1",
                "available_models": [
                  {"name": "glm-4.5", "max_tokens": 1000, "reasoning_effort": "low"},
                  {"name": "glm-4.5-air", "max_tokens": 1000, "reasoning_effort": "none"},
                  {"name": "glm-4", "max_tokens": 1000}
                ]
              }}}
            }"#,
        );
        let preview = preview_provider_change(
            &seeded,
            &zed,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(
            preview.edits.iter().any(|line| line
                == "language_models.openai_compatible.list-prov.available_models[name=glm-4.5]: keeps reasoning_effort"),
            "{:?}",
            preview.edits
        );
        commit_add(&seeded, &zed, &provider);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let items = after["language_models"]["openai_compatible"]["list-prov"]["available_models"]
            .as_array()
            .unwrap();
        assert_eq!(items[0]["reasoning_effort"], "low");
        assert_eq!(items[1]["reasoning_effort"], "none");
        assert!(items[2].get("reasoning_effort").is_none());

        // An existing reasoning item with no `reasoning_effort` (or null) gets `high`.
        let missing = instance_in(&dir, "zed-acp", "missing-effort");
        let config = seed_zed(
            &missing,
            r#"{
              "language_models": {"openai_compatible": {"list-prov": {
                "available_models": [
                  {"name": "glm-4.5", "max_tokens": 1000},
                  {"name": "glm-4.5-air", "max_tokens": 1000, "reasoning_effort": null}
                ]
              }}}
            }"#,
        );
        commit_add(&missing, &zed, &provider);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let items = after["language_models"]["openai_compatible"]["list-prov"]["available_models"]
            .as_array()
            .unwrap();
        assert_eq!(items[0]["reasoning_effort"], "high");
        assert_eq!(items[1]["reasoning_effort"], "high");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `agent.default_model` supports switching (with aliases), preserves
    /// `agent.profiles` and foreign keys, and restores on unwire.
    #[test]
    fn zed_default_model_switches_preserves_profiles_and_unwires() {
        let dir = tmp_dir("zed-default-model");
        let zed = zed();
        let mut provider = zed_provider("list-prov");
        provider.model_list[1].alias = Some("fast".to_owned());

        // A provider with no default model leaves `agent` absent.
        let mut no_default = provider.clone();
        no_default.defaults.default_model = None;
        let plain = instance_in(&dir, "zed-acp", "no-default");
        let outcome = commit_add(&plain, &zed, &no_default);
        let after = load_surface_value(&outcome.path, DocumentKind::Json)
            .unwrap()
            .unwrap();
        assert!(after.get("agent").is_none(), "{after}");

        let instance = instance_in(&dir, "zed-acp", "lifecycle");
        let seed = r#"{
          "agent": {
            "default_model": {"provider": "zed.dev", "model": "claude-sonnet-4", "custom": true},
            "profiles": {"ask": {"name": "Ask"}}
          }
        }"#;
        let config = seed_zed(&instance, seed);
        commit_add(&instance, &zed, &provider);
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after["agent"],
            serde_json::json!({
                "default_model": {"provider": "list-prov", "model": "glm-4.5", "custom": true},
                "profiles": {"ask": {"name": "Ask"}}
            })
        );

        let switch = ProviderChange::SwitchDefaultModel {
            provider: &provider,
            model: "fast",
        };
        let preview = preview_provider_change(&instance, &zed, &switch);
        assert!(preview.supported, "{preview:?}");
        assert_eq!(
            preview.edits,
            [
                "agent.default_model.provider: list-prov -> list-prov",
                "agent.default_model.model: glm-4.5 -> glm-4",
                "agent.default_model: keeps custom",
            ]
        );
        commit_provider_change(&instance, &zed, &switch, &ProviderChangeOptions::default())
            .unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(after["agent"]["default_model"]["model"], "glm-4");
        assert_eq!(after["agent"]["default_model"]["custom"], true);
        assert_eq!(after["agent"]["profiles"]["ask"]["name"], "Ask");

        unwire(&instance, &zed, "list-prov").unwrap();
        let restored: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(restored, serde_json::from_str::<Value>(seed).unwrap());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removing a Zed provider guards dangling `agent.default_model`, supports
    /// reassignment, and refuses a non-object `agent.default_model`.
    #[test]
    fn zed_removal_guards_dangling_default_model_and_supports_reassignment() {
        let dir = tmp_dir("zed-dangling-default");
        let zed = zed();
        let provider = zed_provider("list-prov");
        let instance = instance_in(&dir, "zed-acp", "removal");
        let seed = r#"{"agent": {"default_model": {"provider": "zed.dev", "model": "m", "custom": true}}}"#;
        let config = seed_zed(&instance, seed);
        commit_add(&instance, &zed, &provider);

        let removed_id = ProviderId::new("list-prov").unwrap();
        let dangling_err = commit_provider_change(
            &instance,
            &zed,
            &ProviderChange::RemoveProvider {
                provider_id: &removed_id,
                reassign_to: None,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        let msg = dangling_err.to_string();
        assert!(msg.contains("dangling default references"), "{msg}");
        assert!(
            msg.contains("agent.default_model.provider=list-prov"),
            "{msg}"
        );

        // Reassignment without a default model is refused cleanly.
        let mut next = zed_provider("next-prov");
        next.defaults.default_model = None;
        let err = commit_provider_change(
            &instance,
            &zed,
            &ProviderChange::RemoveProvider {
                provider_id: &removed_id,
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(err, CoreError::Validation { field, .. } if field == "reassign_to"));

        next.defaults.default_model = Some("glm-4.5".to_owned());
        commit_provider_change(
            &instance,
            &zed,
            &ProviderChange::RemoveProvider {
                provider_id: &removed_id,
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert!(
            after["language_models"]["openai_compatible"]
                .get("list-prov")
                .is_none()
        );
        assert_eq!(
            after["agent"]["default_model"],
            serde_json::json!({"provider": "next-prov", "model": "glm-4.5", "custom": true})
        );

        let bad = instance_in(&dir, "zed-acp", "bad-default");
        let bad_seed = r#"{"agent": {"default_model": "legacy-string"}}"#;
        let bad_cfg = seed_zed(&bad, bad_seed);
        let add = ProviderChange::AddOrUpdate {
            provider: &provider,
        };
        let preview = preview_provider_change(&bad, &zed, &add);
        assert!(preview.edits.is_empty(), "{preview:?}");
        assert!(
            preview.warnings.iter().any(
                |w| w.contains("`agent.default_model` on `zed/settings.json` is not an object")
            ),
            "{preview:?}"
        );
        assert!(matches!(
            commit_provider_change(&bad, &zed, &add, &ProviderChangeOptions::default()),
            Err(CoreError::Validation { field, .. }) if field == "agent.default_model"
        ));
        assert_eq!(std::fs::read_to_string(&bad_cfg).unwrap(), bad_seed);
        drop(std::fs::remove_dir_all(&dir));
    }

    fn cline() -> crate::adapters::cline::ClineAdapter {
        crate::adapters::cline::ClineAdapter::new().unwrap()
    }

    /// The Cline adapter with the version gate answered: the real one probes
    /// whatever `cline` or `code` is on PATH before any key write. Every other
    /// answer is the adapter's own.
    #[derive(Debug)]
    struct DetectedCline(crate::adapters::cline::ClineAdapter);

    impl Adapter for DetectedCline {
        fn id(&self) -> HarnessId {
            self.0.id()
        }
        fn display_name(&self) -> &str {
            self.0.display_name()
        }
        fn product_status(&self) -> crate::adapter::ProductStatus {
            self.0.product_status()
        }
        fn supported_platforms(&self) -> Vec<crate::adapter::Platform> {
            self.0.supported_platforms()
        }
        fn adapter_revision(&self) -> &str {
            self.0.adapter_revision()
        }
        fn research_doc_link(&self) -> &str {
            self.0.research_doc_link()
        }
        fn last_verified_date(&self) -> &str {
            self.0.last_verified_date()
        }
        fn detection(&self) -> crate::adapter::DetectionResult {
            crate::adapter::DetectionResult::absent(Vec::new())
        }
        fn version_resolution(&self) -> crate::adapter::VersionResolution {
            crate::adapter::VersionResolution::new(
                Some("1.2.3".to_owned()),
                Some(crate::adapters::cline::SCHEMA_VERSION_STR.to_owned()),
                true,
            )
        }
        fn config_surfaces(&self) -> Vec<ConfigSurface> {
            self.0.config_surfaces()
        }
        fn supported_operations(&self) -> Vec<(String, crate::state::AdapterSupport)> {
            self.0.supported_operations()
        }
        fn plan_mirror_exclusions(&self) -> Vec<String> {
            self.0.plan_mirror_exclusions()
        }
        fn plan_wrapper(&self, instance: &Instance) -> Result<crate::adapter::WrapperPlan> {
            self.0.plan_wrapper(instance)
        }
        fn scan_candidates(&self) -> Vec<String> {
            self.0.scan_candidates()
        }
        fn validate_instance(&self, instance: &Instance) -> Result<()> {
            self.0.validate_instance(instance)
        }
        fn surface_schema(&self, surface_id: &str) -> Option<crate::adapter::SurfaceSchema> {
            self.0.surface_schema(surface_id)
        }
        fn capability_declarations(&self) -> Vec<crate::adapter::AdapterCapabilityDecl> {
            self.0.capability_declarations()
        }
        fn supported_skill_modes(&self) -> Vec<crate::adapter::SkillMode> {
            self.0.supported_skill_modes()
        }
        fn mcp_decl(&self) -> Option<crate::adapter::McpAdapterDecl> {
            self.0.mcp_decl()
        }
        fn provider_shape(&self) -> Option<ProviderShape> {
            self.0.provider_shape()
        }
        fn plugin_absence_reason(&self) -> Option<&'static str> {
            self.0.plugin_absence_reason()
        }
        fn usage_absence_reason(&self) -> Option<&'static str> {
            self.0.usage_absence_reason()
        }
    }

    fn detected_cline() -> DetectedCline {
        DetectedCline(cline())
    }

    /// The `settings/` directory of the data directory the wrapper hands Cline
    /// through `CLINE_DATA_DIR`, where Cline reads its settings.
    fn cline_settings(instance: &Instance) -> PathBuf {
        let data_dir = cline()
            .plan_wrapper(instance)
            .unwrap()
            .env_vars
            .into_iter()
            .find(|(name, _)| name == crate::adapters::cline::DATA_DIR_ENV_VAR)
            .map_or_else(PathBuf::new, |(_, value)| PathBuf::from(value));
        data_dir.join("settings")
    }

    fn cline_providers(instance: &Instance) -> PathBuf {
        cline_settings(instance).join("providers.json")
    }

    /// `document` as the instance's providers file, the directory created;
    /// the file is returned.
    fn seed_cline(instance: &Instance, document: &Value) -> PathBuf {
        let providers = cline_providers(instance);
        std::fs::create_dir_all(providers.parent().unwrap()).unwrap();
        std::fs::write(&providers, document.to_string()).unwrap();
        providers
    }

    /// `providers.populated.json` with `key` in the key field: the flat keys,
    /// a key beside them, and keys of the user's.
    fn seeded_cline(key: &str) -> Value {
        let fixture = std::fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/cline/providers.populated.json"),
        )
        .unwrap();
        let mut seeded: Value = serde_json::from_slice(&fixture).unwrap();
        seeded["openAiApiKey"] = Value::String(key.to_owned());
        seeded
    }

    fn read_providers(instance: &Instance) -> Value {
        load_surface_value(&cline_providers(instance), DocumentKind::Json)
            .unwrap()
            .unwrap()
    }

    /// A key with none of the shapes redaction falls back on, so its name
    /// alone has to keep it out of a line.
    const UNSHAPED_KEY: &str = "zq7-user-key-without-a-recognized-shape-319";

    /// The key each of `ops` addresses, in order.
    fn addressed(ops: &[EngineOperation]) -> Vec<&str> {
        ops.iter()
            .filter_map(|op| match op.selector() {
                Selector::Key(key) => Some(key.as_str()),
                _ => None,
            })
            .collect()
    }

    /// What a render reports over [`seeded_cline`], in order.
    const CLINE_SEEDED_LINES: [&str; 3] = [
        "apiProvider: openai-compatible -> openai-compatible",
        "openAiBaseUrl: http://localhost:4000/v1 -> https://api.example.com/v1",
        "openAiModelId: claude-sonnet-4-5 -> model-a",
    ];

    /// The render writes the three flat keys and nothing else: the key beside
    /// them and every key of the user's stay, no line tells the key, and a
    /// second commit writes the same bytes. All of it lands in the file the
    /// wrapped Cline reads.
    #[test]
    fn cline_render_keeps_the_key_and_the_users_keys() {
        let dir = tmp_dir("cline-render");
        let cline = cline();
        let provider = universal_provider("key-prov");
        let instance = instance_in(&dir, "cline", "render");
        let providers = seed_cline(&instance, &seeded_cline(crate::abuse::SENTINEL));
        let seeded = read_providers(&instance);

        // The render addresses the three keys, and names the field the key
        // goes into without writing it.
        let RenderOutcome::Supported(render) =
            render_provider_into_adapter(&provider, None, &cline, &instance)
        else {
            panic!("the provider did not render")
        };
        assert_eq!(render.surface_id, "settings/providers.json");
        assert_eq!(
            addressed(&render.operations),
            ["apiProvider", "openAiBaseUrl", "openAiModelId"]
        );
        assert_eq!(
            render
                .auth_sink
                .map(|sink| (sink.surface_id, sink.selector)),
            Some((
                "settings/providers.json".to_owned(),
                "openAiApiKey".to_owned()
            ))
        );
        assert_eq!(render.auth_env_var, None);
        assert!(render.warnings.is_empty(), "{:?}", render.warnings);

        let preview = preview_provider_change(
            &instance,
            &cline,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.surface_id, "settings/providers.json");
        assert_eq!(preview.path, providers);
        assert_eq!(preview.redacted_fields, Vec::<String>::new());
        assert_eq!(preview.edits, CLINE_SEEDED_LINES);
        crate::abuse::assert_no_sentinel_in_debug(&preview, "the preview");
        assert_eq!(
            std::fs::read_to_string(&providers).unwrap(),
            seeded.to_string(),
            "a preview writes nothing"
        );

        let outcome = commit_add(&instance, &cline, &provider);
        assert_eq!(outcome.path, providers);
        assert_eq!(outcome.applied, CLINE_SEEDED_LINES);
        crate::abuse::assert_no_sentinel_in_debug(&outcome, "the outcome");
        let after = read_providers(&instance);
        for (selector, expected) in [
            ("apiProvider", "openai-compatible"),
            ("openAiBaseUrl", "https://api.example.com/v1"),
            ("openAiModelId", "model-a"),
        ] {
            assert_eq!(after[selector], expected, "{selector}");
        }
        let written = ["apiProvider", "openAiBaseUrl", "openAiModelId"];
        for (key, value) in seeded.as_object().unwrap() {
            if !written.contains(&key.as_str()) {
                assert_eq!(after.get(key), Some(value), "{key} stays as it was");
            }
        }
        assert_eq!(
            after.as_object().unwrap().len(),
            seeded.as_object().unwrap().len(),
            "no key is added or removed"
        );
        assert!(
            superai_config::backup::list_backups(&providers)
                .is_ok_and(|backups| !backups.is_empty())
        );

        let first = std::fs::read_to_string(&providers).unwrap();
        commit_add(&instance, &cline, &provider);
        assert_eq!(
            std::fs::read_to_string(&providers).unwrap(),
            first,
            "a second commit rewrites nothing"
        );

        // A fresh instance has no `settings/` yet; the provider goes where the
        // wrapped Cline reads. At the root only superai's own write record.
        let fresh = instance_in(&dir, "cline", "fresh");
        let outcome = commit_add(&fresh, &cline, &provider);
        assert_eq!(outcome.path, cline_providers(&fresh));
        assert_eq!(
            read_providers(&fresh),
            serde_json::json!({
                "apiProvider": "openai-compatible",
                "openAiBaseUrl": "https://api.example.com/v1",
                "openAiModelId": "model-a",
            })
        );
        assert_eq!(entries_under(&fresh), [".superai", "settings"]);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `settings/global-settings.json` owns the same selectors as
    /// `settings/providers.json` and is never a target: nothing renders for it
    /// alone, and no provider change nor the key commit writes it.
    #[test]
    fn cline_global_settings_is_never_a_target() {
        let dir = tmp_dir("cline-sibling");
        let cline = cline();
        let provider = universal_provider("sibling-prov");
        let instance = instance_in(&dir, "cline", "sibling");
        let sibling = cline_settings(&instance).join("global-settings.json");
        let seeded = seeded_cline(crate::abuse::SENTINEL).to_string();
        std::fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        std::fs::write(&sibling, &seeded).unwrap();

        let surfaces = cline.config_surfaces();
        let alone: Vec<ConfigSurface> = surfaces
            .iter()
            .filter(|surface| surface.id.ends_with("global-settings.json"))
            .cloned()
            .collect();
        assert_eq!(alone.len(), 1);
        assert!(first_renderable_surface(&alone, &cline).is_none());
        assert_eq!(
            first_renderable_surface(&surfaces, &cline).map(|(surface, _)| surface.id.as_str()),
            Some("settings/providers.json")
        );

        commit_add(&instance, &cline, &provider);
        crate::provider::commit_api_key(
            &crate::error::RedactedString::new("sibling-key-0123456789"),
            &provider,
            &detected_cline(),
            &instance,
        )
        .unwrap();
        commit_provider_change(
            &instance,
            &cline,
            &ProviderChange::RemoveProvider {
                provider_id: &provider.id,
                reassign_to: None,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&sibling).unwrap(), seeded);
        // Under `settings/` only the providers file and its backups; at the
        // root only superai's own write record.
        let mut settings: Vec<String> = std::fs::read_dir(cline_settings(&instance))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        settings.sort();
        assert!(
            settings
                .iter()
                .all(|name| name == "global-settings.json" || name.starts_with("providers.json")),
            "{settings:?}"
        );
        assert_eq!(entries_under(&instance), [".superai", "settings"]);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A provider-map render writing `options.apiKey` reports that sink, no generic
    /// missing-sink warning; with no usable env var only its specific warning stays.
    #[test]
    fn provider_map_renders_report_their_api_key_sink() {
        let dir = tmp_dir("provider-map-sink");
        let adapters: Vec<Box<dyn Adapter>> = vec![
            Box::new(crate::adapters::opencode::OpenCodeAdapter::new().unwrap()),
            Box::new(crate::adapters::kilocode_cli::KilocodeCliAdapter::new().unwrap()),
            Box::new(crate::adapters::mimo::MimoAdapter::new().unwrap()),
        ];
        for adapter in &adapters {
            let harness = adapter.id().to_string();
            let instance = instance_in(&dir, &harness, &harness);
            let provider = universal_provider("sink-prov");
            let RenderOutcome::Supported(render) =
                render_provider_into_adapter(&provider, None, adapter.as_ref(), &instance)
            else {
                panic!("{harness} must render the universal provider")
            };
            assert!(
                !render
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("declares no config/env key sink")),
                "{harness}: {:?}",
                render.warnings
            );
            let sink = render.auth_sink.as_ref().expect("the rendered sink");
            assert_eq!(sink.kind, ApiKeySinkKind::ConfigField, "{harness}");
            assert_eq!(sink.surface_id, render.surface_id, "{harness}");
            assert_eq!(
                sink.selector, "provider.sink-prov.options.apiKey",
                "{harness}"
            );
            assert_eq!(
                sink.description, "env reference at `provider.sink-prov.options.apiKey`",
                "{harness}"
            );

            let preview = preview_provider_change(
                &instance,
                adapter.as_ref(),
                &ProviderChange::AddOrUpdate {
                    provider: &provider,
                },
            );
            assert!(preview.supported, "{harness}: {preview:?}");
            assert!(
                preview.edits.iter().any(|line| line
                    == "provider.sink-prov.options.apiKey: (absent) -> [REDACTED len=23]"),
                "{harness}: {:?}",
                preview.edits
            );
            assert!(
                !preview
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("declares no config/env key sink")),
                "{harness}: {:?}",
                preview.warnings
            );

            let mut nameless = universal_provider("sink-prov");
            nameless.auth.env_var_names.clear();
            let RenderOutcome::Supported(render) =
                render_provider_into_adapter(&nameless, None, adapter.as_ref(), &instance)
            else {
                panic!("{harness} must render without an env var")
            };
            assert!(render.auth_sink.is_none(), "{harness}");
            assert!(
                render.warnings.iter().any(|warning| warning
                    == "provider `sink-prov` declares no usable auth env var name; this render writes no `options.apiKey`, so the harness must already hold the key"),
                "{harness}: {:?}",
                render.warnings
            );
            assert!(
                !render
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("declares no config/env key sink")),
                "{harness}: {:?}",
                render.warnings
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The key reaches `openAiApiKey` through the key sink alone: a provider
    /// change leaves what is there, the key commit writes that field and
    /// nothing else, and no preview tells the value.
    #[test]
    fn cline_key_is_written_by_the_key_commit_alone() {
        let dir = tmp_dir("cline-key");
        let cline = cline();
        let provider = universal_provider("key-prov");
        let sentinel = crate::abuse::SENTINEL;
        let instance = instance_in(&dir, "cline", "key");
        let providers = cline_providers(&instance);

        let sink = crate::provider::resolve_api_key_sink(&cline).unwrap();
        assert_eq!(
            (&sink.kind, sink.surface_id.as_str(), sink.selector.as_str()),
            (
                &ApiKeySinkKind::ConfigField,
                "settings/providers.json",
                "openAiApiKey"
            )
        );

        let users_key = "user-key-left-in-place-7f3a";
        std::fs::create_dir_all(providers.parent().unwrap()).unwrap();
        std::fs::write(
            &providers,
            format!(r#"{{"openAiApiKey": "{users_key}", "modelId": "mine"}}"#),
        )
        .unwrap();
        commit_add(&instance, &cline, &provider);
        let after = read_providers(&instance);
        assert_eq!(after["openAiApiKey"], users_key);
        assert_eq!(after["modelId"], "mine");

        let key = crate::error::RedactedString::new(sentinel);
        let placed = crate::provider::preview_api_key_placement(
            &key,
            &provider,
            &detected_cline(),
            &instance,
        )
        .unwrap();
        let written =
            crate::provider::commit_api_key(&key, &provider, &detected_cline(), &instance).unwrap();
        for preview in [&placed, &written] {
            let json = serde_json::to_string(preview).unwrap();
            assert!(!json.contains(sentinel), "{json}");
            crate::abuse::assert_no_sentinel_in_debug(preview, "a key preview");
            assert_eq!(preview.redacted, "[REDACTED]");
            assert_eq!(preview.sink, sink);
        }
        assert_eq!(written.destination, providers.display().to_string());
        let after = read_providers(&instance);
        assert_eq!(after["openAiApiKey"], sentinel);
        assert_eq!(after["openAiBaseUrl"], "https://api.example.com/v1");
        assert_eq!(after["modelId"], "mine");
        assert_eq!(after.as_object().unwrap().len(), 5, "{after}");
        let backups = superai_config::backup::list_backups(&providers).unwrap();
        assert!(!backups.is_empty(), "the key commit backs up the file");
        for backup in &backups {
            let bytes = std::fs::read(&backup.backup_path).unwrap();
            assert!(
                String::from_utf8_lossy(&bytes).contains(users_key),
                "each backup holds the file as it was before the key commit"
            );
            crate::abuse::assert_no_sentinel_bytes(&bytes, "a backup");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&providers).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{mode:o}");
        }

        // An instance with no `settings/` yet gets the file where the wrapped
        // Cline reads it from the key commit alone.
        let fresh = instance_in(&dir, "cline", "fresh-key");
        let fresh_key = "fresh-key-0123456789";
        let written = crate::provider::commit_api_key(
            &crate::error::RedactedString::new(fresh_key),
            &provider,
            &detected_cline(),
            &fresh,
        )
        .unwrap();
        let fresh_providers = cline_providers(&fresh);
        assert_eq!(written.destination, fresh_providers.display().to_string());
        assert_eq!(
            read_providers(&fresh),
            serde_json::json!({"openAiApiKey": fresh_key})
        );

        // A key carried in the endpoint is hidden like one in the key field.
        let mut keyed = provider;
        keyed.base_url = "https://gw.example.com/v1?api_key=query-cline-98765&v=4".to_owned();
        let preview = preview_provider_change(
            &instance,
            &cline,
            &ProviderChange::AddOrUpdate { provider: &keyed },
        );
        assert!(
            preview.edits.iter().any(|line| line
                == "openAiBaseUrl: https://api.example.com/v1 -> https://gw.example.com/v1?api_key=[REDACTED]&v=4"),
            "{:?}",
            preview.edits
        );
        assert_eq!(preview.redacted_fields, ["openAiBaseUrl"]);
        crate::abuse::assert_no_sentinel_in_debug(&preview, "the preview");
        assert!(!format!("{preview:?}").contains("query-cline-98765"));
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removal takes the endpoint and model and nothing else: the key and the selected
    /// provider stay, and the lines say so. With no key, no line claims one stays.
    #[test]
    fn cline_removal_takes_the_endpoint_and_model_and_leaves_the_key() {
        let dir = tmp_dir("cline-removal");
        let cline = cline();
        let provider = universal_provider("key-prov");
        let sentinel = crate::abuse::SENTINEL;
        let instance = instance_in(&dir, "cline", "removal");
        let removal = ProviderChange::RemoveProvider {
            provider_id: &provider.id,
            reassign_to: None,
        };
        let seeded = seeded_cline(crate::abuse::SENTINEL);
        let removed = [
            "openAiBaseUrl: http://localhost:4000/v1 -> (removed)",
            "openAiModelId: claude-sonnet-4-5 -> (removed)",
        ];
        let selected = "apiProvider: keeps openai-compatible";

        let mut keyless = seeded.clone();
        keyless.as_object_mut().unwrap().remove("openAiApiKey");
        seed_cline(&instance, &keyless);
        let preview = preview_provider_change(&instance, &cline, &removal);
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.edits, [removed[0], removed[1], selected]);
        assert_eq!(preview.redacted_fields, Vec::<String>::new());

        let providers = seed_cline(&instance, &seeded);
        let preview = preview_provider_change(&instance, &cline, &removal);
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.path, providers);
        let kept = format!(
            "openAiApiKey: keeps [REDACTED len={}]",
            sentinel.chars().count()
        );
        assert_eq!(
            preview.edits,
            [removed[0], removed[1], kept.as_str(), selected]
        );
        assert_eq!(preview.redacted_fields, ["openAiApiKey"]);
        crate::abuse::assert_no_sentinel_in_debug(&preview, "the removal preview");
        let plan = plan_change_with_removed_models(
            &instance,
            &cline,
            &removal,
            &cline.config_surfaces(),
            &[],
        )
        .unwrap();
        assert_eq!(
            addressed(&plan.ops),
            ["openAiBaseUrl", "openAiModelId"],
            "no operation addresses the key"
        );

        let outcome = commit_provider_change(
            &instance,
            &cline,
            &removal,
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(outcome.applied, preview.edits);
        assert_eq!(outcome.path, providers);
        crate::abuse::assert_no_sentinel_in_debug(&outcome, "the removal outcome");
        let mut expected = seeded;
        let expected_object = expected.as_object_mut().unwrap();
        expected_object.remove("openAiBaseUrl");
        expected_object.remove("openAiModelId");
        assert_eq!(
            read_providers(&instance),
            expected,
            "the provider stays selected, with its key and the user's keys"
        );

        // Nothing of the provider is left, so a second removal refuses and
        // reports no edit a commit could not make.
        let after = std::fs::read_to_string(&providers).unwrap();
        let preview = preview_provider_change(&instance, &cline, &removal);
        assert!(
            preview.edits.is_empty()
                && preview.redacted_fields.is_empty()
                && preview
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("neither `openAiBaseUrl` nor `openAiModelId`")),
            "{preview:?}"
        );
        assert!(matches!(
            commit_provider_change(&instance, &cline, &removal, &ProviderChangeOptions::default()),
            Err(CoreError::Validation { field, .. }) if field == "provider"
        ));
        assert_eq!(std::fs::read_to_string(&providers).unwrap(), after);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A file on another provider, on none, or with nothing left of the
    /// openai-compatible provider's, has nothing to remove: the preview names
    /// what it misses, and nothing is written.
    #[test]
    fn cline_removal_refuses_when_nothing_of_the_provider_is_there() {
        let dir = tmp_dir("cline-removal-refused");
        let cline = cline();
        let provider = universal_provider("key-prov");
        let instance = instance_in(&dir, "cline", "refused");
        let providers = cline_providers(&instance);
        std::fs::create_dir_all(providers.parent().unwrap()).unwrap();
        let removal = ProviderChange::RemoveProvider {
            provider_id: &provider.id,
            reassign_to: None,
        };
        for (seed, missing) in [
            (
                r#"{"apiProvider": "anthropic", "openAiBaseUrl": "https://api.anthropic.com"}"#,
                "is not `openai-compatible`",
            ),
            ("{}", "is not `openai-compatible`"),
            (
                r#"{"apiProvider": "openai-compatible", "openAiApiKey": "left-in-place-7f3a"}"#,
                "neither `openAiBaseUrl` nor `openAiModelId` is on `settings/providers.json`",
            ),
        ] {
            std::fs::write(&providers, seed).unwrap();
            let preview = preview_provider_change(&instance, &cline, &removal);
            assert!(
                preview.edits.is_empty()
                    && preview.redacted_fields.is_empty()
                    && preview
                        .warnings
                        .iter()
                        .any(|warning| warning.contains(missing)),
                "{preview:?}"
            );
            match commit_provider_change(
                &instance,
                &cline,
                &removal,
                &ProviderChangeOptions::default(),
            ) {
                Err(CoreError::Validation { field, reason }) => {
                    assert_eq!(field, "provider");
                    assert!(reason.contains(missing), "{reason}");
                }
                other => panic!("expected the refusal, got {other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&providers).unwrap(), seed);
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A key with none of the shapes redaction falls back on is kept out of
    /// every line by its name alone, in an apply and in a removal.
    #[test]
    fn a_key_of_no_recognized_shape_stays_out_of_every_line() {
        assert!(
            !UNSHAPED_KEY.contains("sk-"),
            "the fixture must not lean on the value-shape backstop"
        );
        let dir = tmp_dir("cline-unshaped-key");
        let cline = cline();
        let provider = universal_provider("key-prov");
        let instance = instance_in(&dir, "cline", "unshaped");
        seed_cline(&instance, &seeded_cline(UNSHAPED_KEY));

        let apply = ProviderChange::AddOrUpdate {
            provider: &provider,
        };
        let removal = ProviderChange::RemoveProvider {
            provider_id: &provider.id,
            reassign_to: None,
        };
        let kept = format!(
            "openAiApiKey: keeps [REDACTED len={}]",
            UNSHAPED_KEY.chars().count()
        );
        for (change, edits) in [(apply, None), (removal, Some(kept.as_str()))] {
            let preview = preview_provider_change(&instance, &cline, &change);
            assert!(preview.supported, "{preview:?}");
            if let Some(kept) = edits {
                assert!(
                    preview.edits.iter().any(|line| line == kept),
                    "{:?}",
                    preview.edits
                );
                assert_eq!(preview.redacted_fields, ["openAiApiKey"]);
            }
            let outcome = commit_provider_change(
                &instance,
                &cline,
                &change,
                &ProviderChangeOptions::default(),
            )
            .unwrap();
            for shown in [format!("{preview:?}"), format!("{outcome:?}")] {
                assert!(
                    !shown.contains(UNSHAPED_KEY),
                    "the key reached a line: {shown}"
                );
            }
        }
        assert_eq!(
            read_providers(&instance)["openAiApiKey"],
            UNSHAPED_KEY,
            "it is the file's, and only the file's"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Each removal carries its key as it was read, so the engine refuses one
    /// applied to a file where that key changed since; the refusal prints no
    /// value from the file.
    #[test]
    fn a_cline_removal_planned_against_an_earlier_read_writes_nothing() {
        let dir = tmp_dir("cline-stale");
        let cline = cline();
        let provider = universal_provider("key-prov");
        let instance = instance_in(&dir, "cline", "stale");
        let seeded = seeded_cline(crate::abuse::SENTINEL);
        let providers = seed_cline(&instance, &seeded);
        let plan = plan_change_with_removed_models(
            &instance,
            &cline,
            &ProviderChange::RemoveProvider {
                provider_id: &provider.id,
                reassign_to: None,
            },
            &cline.config_surfaces(),
            &[],
        )
        .unwrap();
        let [url_removal, model_removal] = plan.ops.as_slice() else {
            panic!("one removal per key: {:?}", plan.ops)
        };

        // The file as the plan read it takes both removals, and keeps the key.
        let mut as_read = seeded.clone();
        for op in &plan.ops {
            superai_config::executor::apply_to_value(&providers, &mut as_read, op).unwrap();
        }
        assert!(as_read.get("openAiBaseUrl").is_none() && as_read.get("openAiModelId").is_none());
        assert_eq!(as_read["openAiApiKey"], crate::abuse::SENTINEL);

        let stale = "https://other.example.com/v1?api_key=stale-cline-98765";
        let mut retuned = seeded.clone();
        retuned["openAiBaseUrl"] = stale.into();
        let mut dropped = seeded.clone();
        dropped.as_object_mut().unwrap().remove("openAiBaseUrl");
        let mut remodelled = seeded;
        remodelled["openAiModelId"] = "glm-4.5".into();
        for (mut changed, op) in [
            (retuned, url_removal),
            (dropped, url_removal),
            (remodelled, model_removal),
        ] {
            let before = changed.clone();
            let err =
                superai_config::executor::apply_to_value(&providers, &mut changed, op).unwrap_err();
            assert!(
                matches!(err, ConfigError::OperationConflict { .. }),
                "{err:?}"
            );
            let shown = err.to_string();
            for value in [
                "stale-cline-98765",
                "localhost:4000",
                "claude-sonnet-4-5",
                "glm-4.5",
                crate::abuse::SENTINEL,
            ] {
                assert!(!shown.contains(value), "the refusal tells {value}: {shown}");
            }
            assert_eq!(changed, before);
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The default model switches through `openAiModelId`, the key an apply
    /// writes it under, and through nothing else; a model list is not this
    /// shape's.
    #[test]
    fn cline_switches_the_default_model_through_open_ai_model_id() {
        let dir = tmp_dir("cline-switch");
        let cline = cline();
        let provider = listed_provider("switch-prov");
        let instance = instance_in(&dir, "cline", "switch");
        commit_add(&instance, &cline, &provider);
        let mut seeded = read_providers(&instance);
        seeded["openAiApiKey"] = UNSHAPED_KEY.into();
        seed_cline(&instance, &seeded);
        let switch = ProviderChange::SwitchDefaultModel {
            provider: &provider,
            model: "glm-4",
        };

        let preview = preview_provider_change(&instance, &cline, &switch);
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.edits, ["openAiModelId: glm-4.5 -> glm-4"]);
        assert_eq!(preview.redacted_fields, Vec::<String>::new());
        let outcome = commit_provider_change(
            &instance,
            &cline,
            &switch,
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(outcome.applied, preview.edits);
        for shown in [format!("{preview:?}"), format!("{outcome:?}")] {
            assert!(
                !shown.contains(UNSHAPED_KEY),
                "the key reached a line: {shown}"
            );
        }
        let mut expected = seeded;
        expected["openAiModelId"] = "glm-4".into();
        assert_eq!(
            read_providers(&instance),
            expected,
            "the provider, the endpoint and the key stay"
        );
        let plan = plan_change_with_removed_models(
            &instance,
            &cline,
            &switch,
            &cline.config_surfaces(),
            &[],
        )
        .unwrap();
        assert_eq!(addressed(&plan.ops), ["openAiModelId"]);

        let list = ProviderChange::SyncModelList {
            provider: &provider,
        };
        let preview = preview_provider_change(&instance, &cline, &list);
        assert!(
            !preview.supported
                && preview
                    .unsupported_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("another provider shape")),
            "{preview:?}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The double answers as the adapter does for everything but the version
    /// gate, so a test that goes through it exercises Cline's own declarations.
    #[test]
    fn detected_cline_answers_as_the_adapter_does() {
        let dir = tmp_dir("cline-double");
        let provider = universal_provider("key-prov");
        let instance = instance_in(&dir, "cline", "double");
        let (real, double) = (cline(), detected_cline());
        assert_eq!(real.provider_shape(), double.provider_shape());
        assert_eq!(real.config_surfaces(), double.config_surfaces());
        assert_eq!(real.supported_operations(), double.supported_operations());
        for surface in real.config_surfaces() {
            assert_eq!(
                real.surface_schema(&surface.id),
                double.surface_schema(&surface.id),
                "{}",
                surface.id
            );
        }
        assert_eq!(
            real.capability_declarations(),
            double.capability_declarations()
        );
        assert_eq!(real.supported_skill_modes(), double.supported_skill_modes());
        assert_eq!(real.mcp_decl(), double.mcp_decl());
        assert_eq!(real.plugin_absence_reason(), double.plugin_absence_reason());
        assert_eq!(real.usage_absence_reason(), double.usage_absence_reason());
        assert_eq!(real.scan_candidates(), double.scan_candidates());
        assert_eq!(
            real.plan_mirror_exclusions(),
            double.plan_mirror_exclusions()
        );
        assert_eq!(
            real.plan_wrapper(&instance).unwrap(),
            double.plan_wrapper(&instance).unwrap()
        );
        assert_eq!(
            render_provider_into_adapter(&provider, None, &real, &instance),
            render_provider_into_adapter(&provider, None, &double, &instance)
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Inspect reads back what the render wrote: the provider by its endpoint,
    /// the model, the key's presence, and a compatible verdict. Under another
    /// `apiProvider` the endpoint and the model are leftovers and name nothing.
    #[test]
    fn cline_inspect_sees_the_provider_its_render_wrote() {
        let dir = tmp_dir("cline-inspect");
        let cline = cline();
        let provider = universal_provider("key-prov");
        let instance = instance_in(&dir, "cline", "inspect");
        commit_add(&instance, &cline, &provider);
        crate::provider::commit_api_key(
            &crate::error::RedactedString::new("inspect-key-0123456789"),
            &provider,
            &detected_cline(),
            &instance,
        )
        .unwrap();
        let providers = std::slice::from_ref(&provider);
        let key = Some(CredentialPresence {
            present: true,
            source: CredentialSourceKind::ConfigEnvField,
            selector: "openAiApiKey".to_owned(),
        });

        let report = inspect_effective_provider(&instance, &cline, providers).unwrap();
        assert_eq!(
            report.detected_provider,
            Some(DetectedProvider {
                id: Some("key-prov".to_owned()),
                protocol: Some(Protocol::OpenAiChat),
                endpoint: "https://api.example.com/v1".to_owned(),
            })
        );
        assert_eq!(
            report.model_roles,
            [ModelRole {
                role: "model".to_owned(),
                selector: "openAiModelId".to_owned(),
                value: "model-a".to_owned(),
                surface: "settings/providers.json".to_owned(),
            }]
        );
        assert_eq!(report.credential, key);
        assert_eq!(
            report.winning_layer.as_deref(),
            Some("settings/providers.json")
        );
        assert_eq!(report.compatibility, CompatVerdict::Compatible);

        let mut other = read_providers(&instance);
        other["apiProvider"] = "anthropic".into();
        seed_cline(&instance, &other);
        let report = inspect_effective_provider(&instance, &cline, providers).unwrap();
        assert_eq!(report.detected_provider, None);
        assert!(report.model_roles.is_empty());
        assert_eq!(report.winning_layer, None);
        assert_eq!(report.compatibility, CompatVerdict::NothingDetected);
        assert_eq!(
            report.credential, key,
            "the key's presence is the field's own"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Only an `openai_chat` provider maps onto `openai-compatible`.
    #[test]
    fn cline_refuses_providers_that_are_not_openai_chat() {
        let dir = tmp_dir("cline-protocol");
        let cline = cline();
        let instance = instance_in(&dir, "cline", "protocol");
        for protocol in [
            Protocol::Anthropic,
            Protocol::OpenAiResponses,
            Protocol::Gemini,
            Protocol::Other,
        ] {
            let mut provider = universal_provider("key-prov");
            provider.protocol = protocol;
            let RenderOutcome::Unsupported(reason) =
                render_provider_into_adapter(&provider, None, &cline, &instance)
            else {
                panic!("{protocol} rendered")
            };
            assert_eq!(reason.protocol, protocol);
            assert!(
                reason.reason.contains("chat completions"),
                "{}",
                reason.reason
            );
            let change = ProviderChange::AddOrUpdate {
                provider: &provider,
            };
            let preview = preview_provider_change(&instance, &cline, &change);
            assert!(
                !preview.supported && preview.edits.is_empty(),
                "{protocol}: {preview:?}"
            );
            assert!(
                commit_provider_change(
                    &instance,
                    &cline,
                    &change,
                    &ProviderChangeOptions::default()
                )
                .is_err(),
                "{protocol} committed"
            );
        }
        assert_eq!(entries_under(&instance), Vec::<String>::new());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A Cline shape whose surface does not own one of the three keys refuses
    /// up front, instead of planning a write the executor would reject.
    #[test]
    fn a_cline_shape_that_lacks_one_of_the_flat_keys_refuses_up_front() {
        let dir = tmp_dir("cline-unowned-key");
        let cline = cline();
        let provider = universal_provider("key-prov");
        let instance = instance_in(&dir, "cline", "unowned");
        for unowned in ["apiProvider", "openAiBaseUrl", "openAiModelId"] {
            let mut surfaces = cline.config_surfaces();
            let surface = surfaces
                .iter_mut()
                .find(|surface| surface.id == "settings/providers.json")
                .unwrap();
            surface
                .owned_selectors
                .retain(|selector| selector != unowned);
            let RenderOutcome::Unsupported(reason) =
                render_provider_with_surfaces(&provider, None, &cline, &instance, &surfaces)
            else {
                panic!("{unowned} unowned, and the provider still rendered")
            };
            assert!(
                reason
                    .reason
                    .contains("declares no provider shape that renders them"),
                "{unowned}: {}",
                reason.reason
            );
        }
        assert_eq!(entries_under(&instance), Vec::<String>::new());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The level the adapter declares for `configure_provider`.
    fn declared_provider_support(adapter: &dyn Adapter) -> Option<crate::state::AdapterSupport> {
        adapter
            .supported_operations()
            .into_iter()
            .find_map(|(name, support)| (name == "configure_provider").then_some(support))
    }

    /// One change of each kind.
    fn provider_changes(provider: &ProviderDefinition) -> [ProviderChange<'_>; 4] {
        [
            ProviderChange::AddOrUpdate { provider },
            ProviderChange::SwitchDefaultModel {
                provider,
                model: "model-a",
            },
            ProviderChange::SyncModelList { provider },
            ProviderChange::RemoveProvider {
                provider_id: &provider.id,
                reassign_to: None,
            },
        ]
    }

    /// `change` previews as unsupported, naming `declared`; the commit
    /// refuses with the typed error and leaves the instance root empty.
    fn assert_refused(
        instance: &Instance,
        adapter: &dyn Adapter,
        change: &ProviderChange<'_>,
        declared: crate::state::AdapterSupport,
    ) {
        let preview = preview_provider_change(instance, adapter, change);
        assert!(!preview.supported, "{preview:?}");
        assert!(preview.edits.is_empty(), "{preview:?}");
        let level = declared.to_string();
        let reason = preview.unsupported_reason.unwrap_or_default();
        assert!(
            reason.contains("configure_provider") && reason.contains(&level),
            "{reason}"
        );
        match commit_provider_change(instance, adapter, change, &ProviderChangeOptions::default()) {
            Err(CoreError::UnsupportedOperation {
                operation, reason, ..
            }) => {
                assert_eq!(operation, "configure_provider");
                assert!(reason.contains(&level), "{reason}");
            }
            Err(other) => panic!("expected UnsupportedOperation, got {other:?}"),
            Ok(outcome) => panic!("the change committed: {:?}", outcome.applied),
        }
        assert_eq!(entries_under(instance), Vec::<String>::new());
    }

    /// crush, deepseek-harness and legacy-kimi-cli own a `providers` table that would take
    /// the entry, and declare `configure_provider` at a level that permits no write.
    #[test]
    fn a_blocked_provider_row_refuses_render_preview_and_commit() {
        let dir = tmp_dir("blocked-provider-row");
        let provider = universal_provider("blocked-prov");
        let adapters: Vec<Box<dyn Adapter>> = vec![
            Box::new(crate::adapters::crush::CrushAdapter::new().unwrap()),
            Box::new(crate::adapters::deepseek::DeepSeekAdapter::new().unwrap()),
            Box::new(crate::adapters::legacy_kimi::LegacyKimiAdapter::new().unwrap()),
        ];
        for adapter in &adapters {
            let declared = declared_provider_support(adapter.as_ref())
                .expect("the adapter declares the provider row");
            assert!(
                !declared.permits_mutation(),
                "{}: this case needs a declaration that blocks the write",
                adapter.id()
            );
            let surfaces = adapter.config_surfaces();
            let (surface, _) = first_renderable_surface(&surfaces, adapter.as_ref())
                .expect("the owned selectors alone pick a surface for the entry");
            let instance = instance_in(&dir, adapter.id().as_str(), adapter.id().as_str());
            let outcome =
                render_provider_into_adapter(&provider, None, adapter.as_ref(), &instance);
            let RenderOutcome::Unsupported(reason) = outcome else {
                panic!("{} rendered an entry", adapter.id())
            };
            assert!(
                reason.reason.contains("configure_provider")
                    && reason.reason.contains(&declared.to_string()),
                "{}",
                reason.reason
            );

            for change in provider_changes(&provider) {
                assert_refused(&instance, adapter.as_ref(), &change, declared);
            }

            // Inspect gives the same verdict whether or not superai can name the provider.
            let seed = match surface.kind {
                DocumentKind::Toml => format!(
                    "[providers.blocked-prov]\nbase_url = \"{}\"\n",
                    provider.base_url
                ),
                _ => serde_json::json!({
                    "providers": {"blocked-prov": {"base_url": provider.base_url}}
                })
                .to_string(),
            };
            std::fs::write(
                crate::paths::join_surface_path(instance.config_root.as_path(), &surface.id),
                seed,
            )
            .unwrap();
            let expected = CompatVerdict::Incompatible {
                reason: format!(
                    "harness declares `configure_provider` as `{declared}`, which permits no provider change"
                ),
            };
            for providers in [vec![provider.clone()], Vec::new()] {
                let report =
                    inspect_effective_provider(&instance, adapter.as_ref(), &providers).unwrap();
                assert_eq!(report.compatibility, expected, "{}", adapter.id());
            }
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Whatever selectors a catalog adapter owns, a `configure_provider` row at a level
    /// that permits no write makes every change preview as unsupported.
    #[test]
    fn every_catalog_adapter_with_a_blocked_provider_row_refuses_each_change() {
        let dir = tmp_dir("catalog-blocked-rows");
        let provider = universal_provider("catalog-prov");
        let mut blocked = 0;
        for adapter in crate::harness_catalog::all_adapters() {
            let Some(declared) = declared_provider_support(adapter.as_ref()) else {
                continue;
            };
            if declared.permits_mutation() {
                continue;
            }
            blocked += 1;
            let instance = instance_in(&dir, adapter.id().as_str(), "row");
            for change in provider_changes(&provider) {
                let preview = preview_provider_change(&instance, adapter.as_ref(), &change);
                assert!(!preview.supported, "{}: {preview:?}", adapter.id());
            }
            let unwire = preview_unwire_provider(&instance, adapter.as_ref(), &provider.id);
            assert!(!unwire.supported, "{}: {unwire:?}", adapter.id());
        }
        assert!(
            blocked >= 3,
            "only {blocked} catalog adapters block the row"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    fn unwire_id(id: &str) -> ProviderId {
        ProviderId::new(id).unwrap()
    }

    fn unwire(
        instance: &Instance,
        adapter: &dyn Adapter,
        id: &str,
    ) -> Result<ProviderChangeOutcome> {
        commit_unwire_provider(
            instance,
            adapter,
            &unwire_id(id),
            &ProviderChangeOptions::default(),
        )
    }

    fn preview_unwire(
        instance: &Instance,
        adapter: &dyn Adapter,
        id: &str,
    ) -> ProviderChangePreview {
        preview_unwire_provider(instance, adapter, &unwire_id(id))
    }

    fn record_of(instance: &Instance) -> Value {
        let text = std::fs::read_to_string(
            instance
                .config_root
                .as_path()
                .join(crate::provider_writes::PROVIDER_WRITES_FILE),
        )
        .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn write_record(instance: &Instance, record: &Value) {
        std::fs::write(
            instance
                .config_root
                .as_path()
                .join(crate::provider_writes::PROVIDER_WRITES_FILE),
            serde_json::to_vec_pretty(record).unwrap(),
        )
        .unwrap();
    }

    fn backup_count(file: &std::path::Path) -> usize {
        superai_config::backup::list_backups(file).unwrap().len()
    }

    #[cfg(unix)]
    fn set_mode(file: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// An unwire into a config other users can read warns about the file by
    /// path and mode. The warning carries no key, and the write changes no mode.
    #[cfg(unix)]
    #[test]
    fn an_unwire_into_a_readable_config_warns_about_the_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tmp_dir("unwire-readable");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let (instance, config) = applied_entry(&dir, "unwire-readable");
        set_mode(&config, 0o644);

        let outcome = unwire(&instance, &oc, "pin-prov").unwrap();

        assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
        let warning = outcome.warnings[0].as_str();
        assert!(
            warning.contains(&config.display().to_string())
                && warning.contains("read")
                && warning.contains("644"),
            "{warning}"
        );
        assert!(!warning.contains(SENTINEL), "{warning}");
        assert_eq!(
            std::fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    /// How many backups of the write record sit beside it: one per write to it.
    fn record_backups(instance: &Instance) -> usize {
        std::fs::read_dir(
            instance
                .config_root
                .as_path()
                .join(crate::provider_writes::PROVIDER_WRITES_FILE)
                .parent()
                .unwrap(),
        )
        .unwrap()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("provider-writes.json.bak.")
        })
        .count()
    }

    /// Why an unwire that would change nothing is refused, after checking it
    /// plans no write and carries no warning of its own.
    fn refusal(preview: &ProviderChangePreview) -> &str {
        assert!(!preview.supported, "{preview:?}");
        assert!(
            preview.edits.is_empty() && preview.backups.is_empty() && preview.warnings.is_empty(),
            "{preview:?}"
        );
        preview.unsupported_reason.as_deref().unwrap()
    }

    const SENTINEL: &str = "not-shaped-like-a-key-sentinel-12345";

    /// An `OpenCode` config as a user left it: a theme, a provider of their own,
    /// and the entry of the provider superai applies, holding a literal key.
    const SEEDED_ENTRY: &str = r#"{
  "$schema": "https://opencode.ai/config.json",
  "theme": "tokyonight",
  "provider": {
    "openrouter": {
      "npm": "@ai-sdk/openai-compatible",
      "options": {"baseURL": "https://openrouter.ai/api/v1"}
    },
    "pin-prov": {
      "npm": "@ai-sdk/openai",
      "name": "My gateway",
      "options": {
        "baseURL": "https://old.example.com/v1",
        "apiKey": "not-shaped-like-a-key-sentinel-12345",
        "headers": {"X-Trace": "on"}
      }
    }
  },
  "model": "pin-prov/user-model"
}
"#;

    /// `SEEDED_ENTRY` as the instance's config, with `pin-prov` applied.
    fn applied_entry(dir: &std::path::Path, name: &str) -> (Instance, PathBuf) {
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(dir, "opencode", name);
        let config = instance.config_root.as_path().join("opencode.json");
        std::fs::write(&config, SEEDED_ENTRY).unwrap();
        commit_add(&instance, &oc, &universal_provider("pin-prov"));
        (instance, config)
    }

    /// The entry selectors a render of `pin-prov` writes, in record order.
    const ENTRY_WRITES: [&str; 4] = [
        "provider.pin-prov.npm",
        "provider.pin-prov.name",
        "provider.pin-prov.options.baseURL",
        "provider.pin-prov.options.apiKey",
    ];

    /// Every selector a render of `pin-prov` writes, the default model last.
    fn every_write() -> Vec<&'static str> {
        let mut every = ENTRY_WRITES.to_vec();
        every.push("model");
        every
    }

    /// The record after a commit names only its own facts (version, instance,
    /// writes naming provider, surface, selector and backup). The first backup's id comes back.
    fn assert_record_shape(instance: &Instance) -> String {
        let record = record_of(instance);
        let text = format!("{record}");
        assert!(!text.contains(SENTINEL), "{text}");
        assert!(
            !text.contains("old.example.com") && !text.contains("My gateway"),
            "a value from the file reached the record: {text}"
        );
        assert_eq!(
            record.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["schema_version", "instance", "writes"]
        );
        let selectors: Vec<&str> = record["writes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|write| write["selector"].as_str().unwrap())
            .collect();
        assert_eq!(selectors, every_write());
        for write in record["writes"].as_array().unwrap() {
            let mut keys: Vec<&str> = write
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "backup",
                    "identity_key",
                    "identity_value",
                    "provider",
                    "selector",
                    "surface",
                ]
            );
        }
        record["writes"][0]["backup"]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// What unwiring `pin-prov` reports over superai's entry, in record order.
    fn unwire_entry_lines(model_now: &str) -> Vec<String> {
        let key = format!(
            "provider.pin-prov.options.apiKey: [REDACTED len={}] -> [REDACTED len={}]",
            "{env:UNIVERSAL_API_KEY}".chars().count(),
            SENTINEL.chars().count()
        );
        let model = format!("model: {model_now} -> pin-prov/user-model");
        [
            "provider.pin-prov.npm: @ai-sdk/openai-compatible -> @ai-sdk/openai",
            "provider.pin-prov.name: Universal -> My gateway",
            "provider.pin-prov.options.baseURL: https://api.example.com/v1 -> https://old.example.com/v1",
            key.as_str(),
            model.as_str(),
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// A commit replaces a literal key; record, outcome and preview name selectors and
    /// lengths only. Unwire puts it back through a transaction and drops the entries.
    #[test]
    fn unwire_puts_a_replaced_key_back_and_no_output_carries_it() {
        let dir = tmp_dir("unwire-key");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let (instance, config) = applied_entry(&dir, "unwire-key");
        let taken = assert_record_shape(&instance);

        // The user edits something else while the provider is applied.
        let mut edited: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        edited["theme"] = Value::String("gruvbox".to_owned());
        std::fs::write(&config, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
        // A private file: the mode audit stays out of this test's way.
        #[cfg(unix)]
        set_mode(&config, 0o600);
        let before = std::fs::read(&config).unwrap();
        let backups_before = backup_count(&config);

        let preview = preview_unwire(&instance, &oc, "pin-prov");
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.warnings, Vec::<String>::new(), "{preview:?}");
        assert_eq!(preview.surface_id, "opencode.json");
        assert_eq!(preview.path, config);
        assert_eq!(
            preview.redacted_fields,
            ["provider.pin-prov.options.apiKey"]
        );
        assert_eq!(preview.edits, unwire_entry_lines("pin-prov/model-a"));
        assert_eq!(preview.backups.len(), 1, "{:?}", preview.backups);
        assert_eq!(preview.backups[0].backup_id.as_str(), taken);
        assert!(
            preview.backups[0]
                .backup_path
                .as_ref()
                .is_some_and(|path| path.as_path().exists())
        );
        assert!(
            !format!("{preview:?}").contains(SENTINEL),
            "preview leaked the key: {preview:?}"
        );
        assert_eq!(
            std::fs::read(&config).unwrap(),
            before,
            "a preview writes nothing"
        );

        let outcome = unwire(&instance, &oc, "pin-prov").unwrap();
        assert!(
            !format!("{outcome:?}").contains(SENTINEL),
            "outcome leaked the key: {outcome:?}"
        );
        assert_eq!(outcome.applied, preview.edits);
        assert_eq!(outcome.warnings, Vec::<String>::new());
        assert_eq!(outcome.backups.len(), 1, "{:?}", outcome.backups);
        assert!(outcome.backups[0].created);
        assert_eq!(
            backup_count(&config),
            backups_before + 1,
            "unwire backs the file up before it writes"
        );
        let after: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        let mut expected: Value = serde_json::from_str(SEEDED_ENTRY).unwrap();
        expected["theme"] = Value::String("gruvbox".to_owned());
        assert_eq!(after, expected);
        assert_eq!(
            record_of(&instance)["writes"],
            serde_json::json!([]),
            "the entries are gone"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A first write that created the file took no backup, so unwire has
    /// nothing to put back: it says which selectors, writes nothing, and the record stays.
    #[test]
    fn a_write_that_created_the_file_leaves_unwire_nothing_to_put_back() {
        let dir = tmp_dir("unwire-created");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "unwire-created");
        commit_add(&instance, &oc, &universal_provider("pin-prov"));
        let config = instance.config_root.as_path().join("opencode.json");
        let file = std::fs::read(&config).unwrap();
        let record = record_of(&instance).to_string();

        let preview = preview_unwire(&instance, &oc, "pin-prov");
        let expected = format!(
            "nothing of provider `pin-prov` was put back on `opencode.json`: {}",
            every_write()
                .iter()
                .map(|selector| format!(
                    "`{selector}`: no backup holds `opencode.json` as it was before superai wrote it; left as it is"
                ))
                .collect::<Vec<_>>()
                .join("; ")
        );
        assert_eq!(refusal(&preview), expected);
        match unwire(&instance, &oc, "pin-prov") {
            Err(CoreError::Validation { field, reason }) => {
                assert_eq!(field, "unwire_provider");
                assert_eq!(reason, expected);
            }
            other => panic!("expected the typed refusal, got {other:?}"),
        }
        assert_eq!(std::fs::read(&config).unwrap(), file);
        assert_eq!(record_of(&instance).to_string(), record);
        assert_eq!(
            backup_count(&config),
            0,
            "a commit that creates a file takes none"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A backup that no longer holds the bytes it was taken from, or is gone,
    /// is named selector by selector and read from nothing; file and record stay.
    #[test]
    fn a_changed_or_missing_backup_is_reported_and_nothing_is_written() {
        let dir = tmp_dir("unwire-backup");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let append = |path: &std::path::Path| {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"\n").unwrap();
        };
        let remove = |path: &std::path::Path| std::fs::remove_file(path).unwrap();
        for (name, damage, reason) in [
            (
                "changed",
                append as fn(&std::path::Path),
                "no longer holds the bytes it was taken from",
            ),
            ("gone", remove as fn(&std::path::Path), "is gone"),
        ] {
            let (instance, config) = applied_entry(&dir, name);
            let backups = superai_config::backup::list_backups(&config).unwrap();
            assert_eq!(backups.len(), 1, "{name}");
            let backup = &backups[0];
            damage(&backup.backup_path);
            let file = std::fs::read(&config).unwrap();
            let record = record_of(&instance).to_string();
            let backups_before = backup_count(&config);

            let preview = preview_unwire(&instance, &oc, "pin-prov");
            let expected = format!(
                "nothing of provider `pin-prov` was put back on `opencode.json`: {}",
                every_write()
                    .iter()
                    .map(|selector| {
                        format!(
                            "`{selector}`: backup `{}` of `opencode.json` {reason}; left as it is",
                            backup.id
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            );
            assert_eq!(refusal(&preview), expected, "{name}");
            match unwire(&instance, &oc, "pin-prov") {
                Err(CoreError::Validation { field, reason }) => {
                    assert_eq!(field, "unwire_provider", "{name}");
                    assert_eq!(reason, expected, "{name}");
                }
                other => panic!("{name}: expected the typed refusal, got {other:?}"),
            }
            assert_eq!(std::fs::read(&config).unwrap(), file, "{name}");
            assert_eq!(record_of(&instance).to_string(), record, "{name}");
            assert_eq!(backup_count(&config), backups_before, "{name}");
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Two commits: a selector both wrote goes back to what the first backup held.
    /// A model list only the second wrote goes key by key, so a model of the user's stays.
    #[test]
    fn a_selector_written_by_two_changes_restores_from_the_first_backup() {
        let dir = tmp_dir("unwire-twice");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let (instance, config) = applied_entry(&dir, "unwire-twice");
        let provider = listed_provider("pin-prov");
        commit_sync(&instance, &oc, &provider).unwrap();
        commit_provider_change(
            &instance,
            &oc,
            &ProviderChange::SwitchDefaultModel {
                provider: &provider,
                model: "glm-4",
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        // The user adds a model of their own after the sync.
        let mut theirs: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(theirs["model"], "pin-prov/glm-4");
        theirs["provider"]["pin-prov"]["models"]["my-model"] = serde_json::json!({"name": "Mine"});
        std::fs::write(&config, serde_json::to_string_pretty(&theirs).unwrap()).unwrap();

        let preview = preview_unwire(&instance, &oc, "pin-prov");
        assert_eq!(preview.warnings, Vec::<String>::new(), "{preview:?}");
        let mut lines = unwire_entry_lines("pin-prov/glm-4");
        lines.extend(
            [
                "provider.pin-prov.models.glm-4.5: [REDACTED] -> (removed)",
                "provider.pin-prov.models.glm-4: [REDACTED] -> (removed)",
            ]
            .map(String::from),
        );
        assert_eq!(preview.edits, lines, "{preview:?}");
        assert_eq!(
            preview.backups.len(),
            2,
            "the first commit's backup and the sync's: {:?}",
            preview.backups
        );

        unwire(&instance, &oc, "pin-prov").unwrap();
        let after: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        let mut expected: Value = serde_json::from_str::<Value>(SEEDED_ENTRY).unwrap();
        expected["provider"]["pin-prov"]["models"] =
            serde_json::json!({"my-model": {"name": "Mine"}});
        assert_eq!(after, expected, "the user's model stays, superai's two go");
        assert_eq!(record_of(&instance)["writes"], serde_json::json!([]));
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removing a provider drops its recorded writes; a default it reassigned stays
    /// recorded under the next provider, so that one unwires to the user's default.
    #[test]
    fn removing_a_provider_drops_its_writes_and_hands_the_default_on() {
        let dir = tmp_dir("unwire-removed");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let (instance, config) = applied_entry(&dir, "unwire-removed");
        let first = superai_config::backup::list_backups(&config)
            .unwrap()
            .remove(0);
        let writes_before = record_backups(&instance);
        let next = universal_provider("next-prov");
        commit_provider_change(
            &instance,
            &oc,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("pin-prov").unwrap(),
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();

        let record = record_of(&instance);
        assert_eq!(record["writes"].as_array().unwrap().len(), 1, "{record}");
        assert_eq!(
            record_backups(&instance),
            writes_before + 1,
            "the relabel and the drop were one write to the record"
        );
        assert_eq!(record["writes"][0]["provider"], "next-prov");
        assert_eq!(record["writes"][0]["selector"], "model");
        assert_eq!(record["writes"][0]["backup"]["id"], first.id.as_str());
        match unwire(&instance, &oc, "pin-prov") {
            Err(CoreError::Validation { field, reason }) => {
                assert_eq!(field, "provider");
                assert!(reason.contains("no recorded write"), "{reason}");
            }
            other => panic!("expected the typed refusal, got {other:?}"),
        }

        let outcome = unwire(&instance, &oc, "next-prov").unwrap();
        assert_eq!(
            outcome.applied,
            ["model: next-prov/model-a -> pin-prov/user-model"]
        );
        let after: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(after["model"], "pin-prov/user-model");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// With nothing recorded, unwire is refused naming the provider: the
    /// preview plans no write, and the file gains no record or backup.
    #[test]
    fn unwire_without_a_record_names_the_provider_and_writes_nothing() {
        let dir = tmp_dir("unwire-none");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "unwire-none");
        let config = instance.config_root.as_path().join("opencode.json");
        std::fs::write(&config, SEEDED_ENTRY).unwrap();

        let preview = preview_unwire(&instance, &oc, "pin-prov");
        assert_eq!(
            refusal(&preview),
            "provider `pin-prov` has no recorded write on this instance; nothing to put back"
        );
        match unwire(&instance, &oc, "pin-prov") {
            Err(CoreError::Validation { field, reason }) => {
                assert_eq!(field, "provider");
                assert!(
                    reason.contains("provider `pin-prov` has no recorded write on this instance"),
                    "{reason}"
                );
            }
            other => panic!("expected the typed refusal, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&config).unwrap(), SEEDED_ENTRY);
        assert_eq!(entries_under(&instance), ["opencode.json"]);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An entry the user took away whole is not rebuilt: its selectors are reported
    /// and stay recorded, while a default that still has a place goes back.
    #[test]
    fn unwire_does_not_rebuild_an_entry_the_user_took_away() {
        let dir = tmp_dir("unwire-taken");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let (instance, config) = applied_entry(&dir, "unwire-taken");
        let mut theirs: Value = serde_json::from_str(SEEDED_ENTRY).unwrap();
        theirs["provider"]
            .as_object_mut()
            .unwrap()
            .remove("pin-prov");
        theirs["model"] = Value::String("openrouter/gpt-5.2".to_owned());
        std::fs::write(&config, serde_json::to_string_pretty(&theirs).unwrap()).unwrap();

        let preview = preview_unwire(&instance, &oc, "pin-prov");
        assert_eq!(
            preview.warnings,
            ENTRY_WRITES
                .iter()
                .map(|selector| format!(
                    "`{selector}`: `opencode.json` holds nowhere to put it back into; left as it is"
                ))
                .collect::<Vec<_>>(),
            "{preview:?}"
        );
        assert_eq!(
            preview.edits,
            ["model: openrouter/gpt-5.2 -> pin-prov/user-model"]
        );
        let outcome = unwire(&instance, &oc, "pin-prov").unwrap();
        assert_eq!(outcome.applied, preview.edits);
        let after: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(after["model"], "pin-prov/user-model");
        assert!(
            after["provider"].get("pin-prov").is_none(),
            "the taken entry stays gone"
        );
        let record = record_of(&instance);
        let left: Vec<&str> = record["writes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|write| write["selector"].as_str().unwrap())
            .collect();
        assert_eq!(left, ENTRY_WRITES.to_vec());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An entry recorded on a surface unwire does not read is reported and stays
    /// recorded; a record naming half an identity is refused whole, nothing written.
    #[test]
    fn unwire_reports_an_entry_it_cannot_place() {
        let dir = tmp_dir("unwire-odd");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let (instance, config) = applied_entry(&dir, "unwire-odd");
        let mut record = record_of(&instance);
        record["writes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "provider": "pin-prov", "surface": "tui.json", "selector": "theme",
                "backup": null, "identity_key": null, "identity_value": null
            }));
        write_record(&instance, &record);

        let preview = preview_unwire(&instance, &oc, "pin-prov");
        assert_eq!(
            preview.warnings,
            ["`theme`: recorded on `tui.json`, unwire reads `opencode.json`; left as it is"]
        );
        assert_eq!(preview.edits, unwire_entry_lines("pin-prov/model-a"));
        unwire(&instance, &oc, "pin-prov").unwrap();
        let after: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(after["model"], "pin-prov/user-model");
        let record = record_of(&instance);
        let left: Vec<&str> = record["writes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|write| write["selector"].as_str().unwrap())
            .collect();
        assert_eq!(left, ["theme"]);

        let mut record = record_of(&instance);
        record["writes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "provider": "pin-prov", "surface": "opencode.json",
                "selector": "provider.pin-prov.models",
                "backup": null, "identity_key": "name", "identity_value": null
            }));
        write_record(&instance, &record);
        let file = std::fs::read(&config).unwrap();
        let preview = preview_unwire(&instance, &oc, "pin-prov");
        assert_eq!(
            refusal(&preview),
            "the entry for `provider.pin-prov.models` names an identity key or a value alone"
        );
        match unwire(&instance, &oc, "pin-prov") {
            Err(CoreError::Validation { field, reason }) => {
                assert_eq!(field, "provider_writes");
                assert!(
                    reason.contains("names an identity key or a value alone"),
                    "{reason}"
                );
            }
            other => panic!("expected the typed refusal, got {other:?}"),
        }
        assert_eq!(std::fs::read(&config).unwrap(), file);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Identity items go back one by one: in place with the keys they had, the user's
    /// own model beside them; where the render created the entry, its tables go again.
    #[test]
    fn unwire_puts_each_listed_model_back_and_takes_an_emptied_entry_away() {
        let dir = tmp_dir("unwire-zed");
        let zed = zed();
        let provider = zed_provider("list-prov");

        let instance = instance_in(&dir, "zed-acp", "seeded");
        let config = seed_zed(&instance, SEEDED_ZED);
        commit_add(&instance, &zed, &provider);
        let preview = preview_unwire(&instance, &zed, "list-prov");
        assert_eq!(preview.warnings, Vec::<String>::new(), "{preview:?}");
        assert_eq!(
            preview.edits,
            [
                "language_models.openai_compatible.list-prov.api_url: https://api.example.com/v1 -> https://old.example.com/v1",
                "agent.default_model.provider: list-prov -> (removed)",
                "agent.default_model.model: glm-4.5 -> (removed)",
                "language_models.openai_compatible.list-prov.available_models[name=glm-4.5]: (present) -> (put back)",
                "agent.default_model: (removed)",
                "agent: (removed)",
            ]
        );
        unwire(&instance, &zed, "list-prov").unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(after, serde_json::from_str::<Value>(SEEDED_ZED).unwrap());

        let fresh = instance_in(&dir, "zed-acp", "created");
        let config = seed_zed(&fresh, r#"{"unmodelledKey": "preserve-me"}"#);
        commit_add(&fresh, &zed, &provider);
        let preview = preview_unwire(&fresh, &zed, "list-prov");
        assert_eq!(
            preview.edits,
            [
                "language_models.openai_compatible.list-prov.api_url: https://api.example.com/v1 -> (removed)",
                "agent.default_model.provider: list-prov -> (removed)",
                "agent.default_model.model: glm-4.5 -> (removed)",
                "language_models.openai_compatible.list-prov.available_models[name=glm-4.5]: (present) -> (dropped)",
                "language_models.openai_compatible.list-prov.available_models: (removed)",
                "language_models.openai_compatible.list-prov: (removed)",
                "agent.default_model: (removed)",
                "language_models.openai_compatible: (removed)",
                "agent: (removed)",
                "language_models: (removed)",
            ],
            "{preview:?}"
        );
        unwire(&fresh, &zed, "list-prov").unwrap();
        assert_eq!(
            load_surface_value(&config, DocumentKind::Json)
                .unwrap()
                .unwrap(),
            serde_json::json!({"unmodelledKey": "preserve-me"})
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A TOML entry goes back the same way: each leaf returns to what the user had
    /// or goes, a table the commit created goes once empty, the user's comments stay.
    #[test]
    fn unwire_returns_a_toml_entry_and_takes_the_created_table_away() {
        let dir = tmp_dir("unwire-toml");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "unwire-toml");
        let config = instance.config_root.as_path().join("config.toml");
        let seed = "# user comment\nmodel = \"gpt-4o\"\n\n[model_providers.openai]\nname = \"OpenAI\"\n\
                    base_url = \"https://api.openai.com/v1\"\n\n[foreign_root]\nkeep = true\n";
        std::fs::write(&config, seed).unwrap();
        commit_add(&instance, &cx, &universal_provider("glm-add"));
        assert_ne!(std::fs::read_to_string(&config).unwrap(), seed);

        let preview = preview_unwire(&instance, &cx, "glm-add");
        assert_eq!(preview.warnings, Vec::<String>::new(), "{preview:?}");
        assert_eq!(
            preview.edits,
            [
                "model_providers.glm-add.name: Universal -> (removed)",
                "model_providers.glm-add.base_url: https://api.example.com/v1 -> (removed)",
                "model_providers.glm-add.env_key: UNIVERSAL_API_KEY -> (removed)",
                "model_providers.glm-add.wire_api: chat -> (removed)",
                "model_catalog_json: superai-models.json -> (removed)",
                "superai-models.json: (removed)",
                "model_provider: glm-add -> (removed)",
                "model: model-a -> gpt-4o",
                "model_providers.glm-add: (removed)",
            ],
            "{preview:?}"
        );
        unwire(&instance, &cx, "glm-add").unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), seed);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A Claude Code instance with `seed` as its `settings.json` and a provider
    /// that pins `opus` and `haiku` applied over it.
    fn applied_env_keys(dir: &std::path::Path, name: &str, seed: &str) -> (Instance, PathBuf) {
        let cc = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let instance = instance_in(dir, "claude-code", name);
        let settings = instance.config_root.as_path().join("settings.json");
        std::fs::write(&settings, seed).unwrap();
        commit_add(
            &instance,
            &cc,
            &provider_with_roles("tier-prov", &[("opus", "model-a"), ("haiku", "model-b")]),
        );
        (instance, settings)
    }

    fn settings_value(settings: &std::path::Path) -> Option<Value> {
        load_surface_value(settings, DocumentKind::Jsonc).unwrap()
    }

    /// On an env-key surface a role pin the render overwrote goes back to the
    /// user's value, every leaf the render created goes, and the user's `env` block stays.
    #[test]
    fn unwire_puts_a_role_pin_back_on_an_env_key_surface() {
        let dir = tmp_dir("unwire-env-key");
        let cc = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let seed = r#"{"env": {"ANTHROPIC_DEFAULT_HAIKU_MODEL": "user-pick"}}"#;
        let (instance, settings) = applied_env_keys(&dir, "seeded", seed);

        let preview = preview_unwire(&instance, &cc, "tier-prov");
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.warnings, Vec::<String>::new(), "{preview:?}");
        assert_eq!(preview.surface_id, "settings.json");
        assert_eq!(preview.path, settings);
        assert_eq!(preview.redacted_fields, Vec::<String>::new());
        let edits = [
            "env.ANTHROPIC_BASE_URL: https://api.example.com/anthropic -> (removed)",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL: model-a -> (removed)",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL: model-b -> user-pick",
            "env.ANTHROPIC_SMALL_FAST_MODEL: model-b -> (removed)",
            "model: model-a -> (removed)",
        ];
        assert_eq!(preview.edits, edits, "{preview:?}");
        assert_eq!(preview.backups.len(), 1, "{:?}", preview.backups);
        assert_eq!(
            settings_value(&settings),
            Some(serde_json::json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://api.example.com/anthropic",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "model-a",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "model-b",
                    "ANTHROPIC_SMALL_FAST_MODEL": "model-b",
                },
                "model": "model-a",
            })),
            "a preview writes nothing"
        );

        let outcome = unwire(&instance, &cc, "tier-prov").unwrap();
        assert_eq!(outcome.applied, preview.edits);
        assert_eq!(outcome.warnings, Vec::<String>::new());
        assert_eq!(
            settings_value(&settings),
            serde_json::from_str::<Value>(seed).ok(),
            "the user's pin is back and nothing of the provider is left"
        );
        assert_eq!(record_of(&instance)["writes"], serde_json::json!([]));
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An `env` block the render created goes once its leaves are back, and the
    /// user's own keys around it stay.
    #[test]
    fn unwire_takes_the_env_block_a_render_created() {
        let dir = tmp_dir("unwire-env-created");
        let cc = crate::adapters::claude_code::ClaudeCodeAdapter::new().unwrap();
        let seed = r#"{"foreign": true}"#;
        let (instance, settings) = applied_env_keys(&dir, "created", seed);

        let preview = preview_unwire(&instance, &cc, "tier-prov");
        assert_eq!(preview.warnings, Vec::<String>::new(), "{preview:?}");
        let edits = [
            "env.ANTHROPIC_BASE_URL: https://api.example.com/anthropic -> (removed)",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL: model-a -> (removed)",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL: model-b -> (removed)",
            "env.ANTHROPIC_SMALL_FAST_MODEL: model-b -> (removed)",
            "model: model-a -> (removed)",
            "env: (removed)",
        ];
        assert_eq!(preview.edits, edits, "{preview:?}");

        let outcome = unwire(&instance, &cc, "tier-prov").unwrap();
        assert_eq!(outcome.applied, preview.edits);
        assert_eq!(
            settings_value(&settings),
            serde_json::from_str::<Value>(seed).ok(),
            "the file is the user's again, the created block included"
        );
        assert_eq!(record_of(&instance)["writes"], serde_json::json!([]));
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A harness whose declared support permits no provider change refuses
    /// an unwire the same way, before it reads any record.
    #[test]
    fn unwire_is_refused_where_a_provider_change_is() {
        let dir = tmp_dir("unwire-refused");
        let instance = instance_in(&dir, "generic", "unwire-refused");
        let generic = crate::adapter::GenericAdapter::new(
            HarnessId::new("generic-harness").unwrap(),
            "Generic",
            crate::adapter::ProductStatus::Active,
            "docs/harness-configs/generic.md",
            "2026-08-25",
            crate::state::AdapterSupport::ResearchBlocked,
            "managed backend",
            "docs/harness-configs/generic.md",
        );
        let preview = preview_unwire(&instance, &generic, "glm");
        assert!(
            !preview.supported && preview.edits.is_empty(),
            "{preview:?}"
        );
        assert!(
            preview.unsupported_reason.as_deref().is_some_and(|reason| reason
                .contains("declares no `configure_provider` operation")),
            "{preview:?}"
        );
        match commit_unwire_provider(
            &instance,
            &generic,
            &ProviderId::new("glm").unwrap(),
            &ProviderChangeOptions::default(),
        ) {
            Err(CoreError::UnsupportedOperation {
                operation, reason, ..
            }) => {
                assert_eq!(operation, "configure_provider");
                assert!(
                    reason.contains("declares no `configure_provider` operation"),
                    "{reason}"
                );
            }
            Err(other) => panic!("expected UnsupportedOperation, got {other:?}"),
            Ok(outcome) => panic!("the unwire went through: {:?}", outcome.applied),
        }
        assert_eq!(entries_under(&instance), Vec::<String>::new());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The TOML writer honours `expected_old` as the value engine does: a write planned
    /// against an earlier read refuses once the table changed, printing neither value.
    #[test]
    fn the_toml_writer_refuses_a_write_planned_against_an_earlier_read() {
        let seed = "model = \"gpt-4o\"\n\n[model_providers.glm]\nname = \"GLM\"\n";
        let planned = set_op(
            "model_providers.glm.name",
            Value::String("Universal".to_owned()),
            vec!["model_providers".to_owned()],
        )
        .with_expected_old(Some(Value::String("GLM".to_owned())))
        .with_redaction_policy(RedactionPolicy::Full);

        let mut doc = seed.parse::<toml_edit::DocumentMut>().unwrap();
        apply_ops_to_toml(&mut doc, std::slice::from_ref(&planned)).unwrap();
        assert_eq!(
            doc.to_string(),
            "model = \"gpt-4o\"\n\n[model_providers.glm]\nname = \"Universal\"\n"
        );

        let changed = "model = \"gpt-4o\"\n\n[model_providers.glm]\nname = \"Theirs\"\n";
        let mut doc = changed.parse::<toml_edit::DocumentMut>().unwrap();
        let err = apply_ops_to_toml(&mut doc, std::slice::from_ref(&planned)).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("`[REDACTED]` was [REDACTED] when the change was planned and is [REDACTED] now; refusing the write"),
            "{text}"
        );
        assert!(
            !text.contains("GLM") && !text.contains("Theirs"),
            "the refusal prints a value: {text}"
        );
        assert_eq!(doc.to_string(), changed);
    }

    /// A provider change whose record cannot be stored is taken back whole:
    /// the file is the user's again and the typed error says so.
    #[test]
    fn a_change_whose_record_cannot_be_written_is_taken_back() {
        let dir = tmp_dir("unwire-unrecorded-commit");
        let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
        let instance = instance_in(&dir, "opencode", "unrecorded");
        let config = instance.config_root.as_path().join("opencode.json");
        std::fs::write(&config, SEEDED_ENTRY).unwrap();
        // A file where the record's directory would go leaves nowhere to write it.
        let blocker = instance.config_root.as_path().join(".superai");
        std::fs::write(&blocker, "not a directory").unwrap();

        let error = commit_provider_change(
            &instance,
            &oc,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("pin-prov"),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        match error {
            CoreError::Commit { path, reason } => {
                assert_eq!(path, config);
                assert!(
                    reason.starts_with(
                        "the provider change to `opencode.json` was taken back: its write record failed ("
                    ),
                    "{reason}"
                );
            }
            other => panic!("expected the typed error, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            SEEDED_ENTRY,
            "the change went back"
        );
        // The backup the transaction took first holds the file's own bytes.
        let backups: Vec<String> = entries_under(&instance)
            .into_iter()
            .filter(|name| name.starts_with("opencode.json.bak."))
            .collect();
        assert_eq!(backups.len(), 1, "one backup, taken before the write");
        let backup = instance.config_root.as_path().join(&backups[0]);
        assert_eq!(std::fs::read_to_string(backup).unwrap(), SEEDED_ENTRY);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The same for an unwire once its file is written and only its record
    /// cannot be: the file returns to the applied state and the record is as it was.
    #[test]
    fn an_unwire_whose_record_cannot_be_written_is_taken_back() {
        #[cfg(unix)]
        {
            let dir = tmp_dir("unwire-unrecorded-unwire");
            let oc = crate::adapters::opencode::OpenCodeAdapter::new().unwrap();
            let (instance, config) = applied_entry(&dir, "unrecorded");
            let applied = std::fs::read(&config).unwrap();
            let record = std::fs::read_to_string(
                instance
                    .config_root
                    .as_path()
                    .join(crate::provider_writes::PROVIDER_WRITES_FILE),
            )
            .unwrap();
            // The record still reads, through a link, but no write may follow one.
            let kept = instance.config_root.as_path().join(".superai/kept.json");
            std::fs::rename(
                instance
                    .config_root
                    .as_path()
                    .join(crate::provider_writes::PROVIDER_WRITES_FILE),
                &kept,
            )
            .unwrap();
            std::os::unix::fs::symlink(
                &kept,
                instance
                    .config_root
                    .as_path()
                    .join(crate::provider_writes::PROVIDER_WRITES_FILE),
            )
            .unwrap();

            let error = unwire(&instance, &oc, "pin-prov").unwrap_err();
            match error {
                CoreError::Commit { path, reason } => {
                    assert_eq!(path, config);
                    assert!(
                        reason.starts_with(
                            "the unwire of provider `pin-prov` on `opencode.json` was taken back: its write record failed ("
                        ),
                        "{reason}"
                    );
                }
                other => panic!("expected the typed error, got {other:?}"),
            }
            assert_eq!(
                std::fs::read(&config).unwrap(),
                applied,
                "the unwire went back"
            );
            assert_eq!(std::fs::read_to_string(&kept).unwrap(), record);
            drop(std::fs::remove_dir_all(&dir));
        }
    }

    /// A listed model the user took out after the commit comes back at the
    /// end of the array with the keys it had.
    #[test]
    fn unwire_appends_a_listed_model_the_user_took_out() {
        let dir = tmp_dir("unwire-zed-absent");
        let zed = zed();
        let provider = zed_provider("list-prov");
        let instance = instance_in(&dir, "zed-acp", "absent");
        let config = seed_zed(&instance, SEEDED_ZED);
        commit_add(&instance, &zed, &provider);
        let mut theirs: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let models =
            theirs["language_models"]["openai_compatible"]["list-prov"]["available_models"]
                .as_array_mut()
                .unwrap();
        let before = models.len();
        models.retain(|item| item["name"] != "glm-4.5");
        assert_eq!(models.len(), before - 1);
        std::fs::write(&config, serde_json::to_string_pretty(&theirs).unwrap()).unwrap();

        let preview = preview_unwire(&instance, &zed, "list-prov");
        assert_eq!(
            preview.edits,
            [
                "language_models.openai_compatible.list-prov.api_url: https://api.example.com/v1 -> https://old.example.com/v1",
                "agent.default_model.provider: list-prov -> (removed)",
                "agent.default_model.model: glm-4.5 -> (removed)",
                "language_models.openai_compatible.list-prov.available_models[name=glm-4.5]: (absent) -> (put back)",
                "agent.default_model: (removed)",
                "agent: (removed)",
            ],
            "{preview:?}"
        );
        unwire(&instance, &zed, "list-prov").unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(after, serde_json::from_str::<Value>(SEEDED_ZED).unwrap());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A TOML syntax error names the line and column and never the line's
    /// text, which may hold a key; the preview and the unwire both say so.
    #[test]
    fn a_toml_parse_error_names_the_place_and_not_the_line() {
        let dir = tmp_dir("toml-parse-place");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "place");
        let config = instance.config_root.as_path().join("config.toml");
        std::fs::write(&config, "model = \"gpt-4o\"\n").unwrap();
        commit_add(&instance, &cx, &universal_provider("glm"));
        let sentinel = "line-sentinel-9c1d";
        std::fs::write(
            &config,
            format!("model = \"gpt-4o\"\napi_key = \"{sentinel}\" trailing\n"),
        )
        .unwrap();

        let preview = preview_provider_change(
            &instance,
            &cx,
            &ProviderChange::AddOrUpdate {
                provider: &universal_provider("glm"),
            },
        );
        let text = format!("{preview:?}");
        assert!(text.contains("at line 2, column"), "{text}");
        assert!(
            !text.contains(sentinel),
            "the parser's line reached the preview: {text}"
        );
        let preview = preview_unwire(&instance, &cx, "glm");
        let text = format!("{preview:?}");
        assert!(text.contains("at line 2, column"), "{text}");
        assert!(
            !text.contains(sentinel),
            "the parser's line reached the preview: {text}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }
    /// The catalog builder maps each model field, leaves retired models
    /// out, and warns once about modalities Codex cannot carry.
    #[test]
    fn codex_catalog_builder_maps_the_provider_model_list() {
        let base = universal_provider("builder-prov").model_list[0].clone();
        let mut retired = base.clone();
        retired.id = "model-retired".to_owned();
        retired.status = crate::provider::ModelStatus::Retired;
        let mut first = base.clone();
        first.id = "model-a".to_owned();
        first.display_name = Some("Model A".to_owned());
        first.input_modalities = vec![Modality::Text, Modality::Video, Modality::Audio];
        first.supports_tools = true;
        first.limits.context_tokens = Some(128_000);
        let mut second = base.clone();
        second.id = "model-b".to_owned();
        second.status = crate::provider::ModelStatus::Preview;
        let mut third = base.clone();
        third.id = "model-c".to_owned();
        third.display_name = Some(String::new());
        third.status = crate::provider::ModelStatus::Deprecated;
        third.input_modalities = vec![Modality::Video];
        third.limits.context_tokens = Some(u64::MAX);
        let mut fourth = base;
        fourth.id = "model-d".to_owned();
        fourth.input_modalities = vec![Modality::Pdf, Modality::Image, Modality::Image];
        fourth.limits.context_tokens = Some(0);
        let mut provider = universal_provider("builder-prov");
        provider.model_list = vec![retired, first, second, third, fourth];

        let mut warnings: Vec<String> = Vec::new();
        let bytes = codex_model_catalog(&provider, &mut warnings)
            .unwrap()
            .expect("models are listed");
        assert!(bytes.ends_with(b"\n"), "the catalog ends in a newline");
        let catalog: Value = serde_json::from_slice(&bytes).unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 4, "{catalog}");
        let slugs: Vec<&str> = models
            .iter()
            .map(|model| model["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, ["model-a", "model-b", "model-c", "model-d"]);
        let priorities: Vec<u64> = models
            .iter()
            .map(|model| model["priority"].as_u64().unwrap())
            .collect();
        assert_eq!(priorities, [1, 2, 3, 4]);
        assert_eq!(models[0]["display_name"], "Model A");
        assert_eq!(models[0]["description"], "Model A");
        assert_eq!(models[1]["display_name"], "model-b");
        assert_eq!(models[1]["description"], Value::Null);
        assert_eq!(models[2]["display_name"], "model-c");
        assert_eq!(models[2]["description"], "");
        for model in models {
            assert_eq!(model["base_instructions"], CODEX_BASE_INSTRUCTIONS);
            assert_eq!(model["supported_reasoning_levels"], serde_json::json!([]));
            assert_eq!(model["shell_type"], "unified_exec");
            assert_eq!(model["visibility"], "list");
            assert_eq!(model["supported_in_api"], true);
            assert_eq!(model["support_verbosity"], false);
            assert_eq!(model["default_verbosity"], Value::Null);
            assert_eq!(model["apply_patch_tool_type"], "freeform");
            assert_eq!(
                model["truncation_policy"],
                serde_json::json!({"mode": "tokens", "limit": 10000})
            );
            assert_eq!(model["experimental_supported_tools"], serde_json::json!([]));
            assert_eq!(model["effective_context_window_percent"], 95);
            assert_eq!(model["supports_reasoning_summaries"], false);
            assert!(model.get("default_reasoning_level").is_none());
        }
        assert_eq!(
            models[0]["input_modalities"],
            serde_json::json!(["text", "audio"])
        );
        assert_eq!(models[1]["input_modalities"], serde_json::json!(["text"]));
        assert_eq!(models[2]["input_modalities"], serde_json::json!(["text"]));
        assert_eq!(models[3]["input_modalities"], serde_json::json!(["image"]));
        assert_eq!(models[0]["context_window"], 128_000);
        assert!(models[1].get("context_window").is_none());
        assert!(models[2].get("context_window").is_none());
        assert!(models[3].get("context_window").is_none());
        assert_eq!(models[0]["supports_parallel_tool_calls"], true);
        assert_eq!(models[1]["supports_parallel_tool_calls"], false);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("video or pdf"), "{warnings:?}");

        let mut duplicate = provider.clone();
        duplicate.model_list[2].id = "MODEL-A".to_owned();
        let mut ignored: Vec<String> = Vec::new();
        let error = codex_model_catalog(&duplicate, &mut ignored).unwrap_err();
        assert!(error.contains("more than once"), "{error}");
        let mut blank = provider.clone();
        blank.model_list[1].id = " \t".to_owned();
        let error = codex_model_catalog(&blank, &mut ignored).unwrap_err();
        assert!(
            error.contains("blank or holds a control character"),
            "{error}"
        );
        let mut empty = provider.clone();
        empty.model_list = Vec::new();
        assert!(codex_model_catalog(&empty, &mut ignored).unwrap().is_none());
    }

    /// With no includable model an add still lands its entry, writes no
    /// catalog and no pointer, and warns that no catalog was written.
    #[test]
    fn a_codex_provider_with_no_live_model_writes_no_catalog() {
        let dir = tmp_dir("codex-empty-catalog");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        for (name, retire) in [("empty", false), ("retired", true)] {
            let instance = instance_in(&dir, "codex-cli", name);
            let mut provider = universal_provider("empty-prov");
            if retire {
                provider.model_list[0].status = crate::provider::ModelStatus::Retired;
            } else {
                provider.model_list = Vec::new();
            }
            let outcome = commit_add(&instance, &cx, &provider);
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("lists no model; no catalog written")),
                "{name}: {:?}",
                outcome.warnings
            );
            assert!(outcome.extra_paths.is_empty(), "{name}");
            let config = instance.config_root.as_path().join("config.toml");
            let after = load_surface_value(&config, DocumentKind::Toml)
                .unwrap()
                .expect("the file still parses");
            assert!(
                value_at(&after, "model_providers.empty-prov").is_some(),
                "{name}: the entry landed"
            );
            assert!(
                value_at(&after, "model_catalog_json").is_none(),
                "{name}: no pointer without a file"
            );
            assert!(
                !instance
                    .config_root
                    .as_path()
                    .join(CODEX_MODEL_CATALOG_FILE)
                    .exists(),
                "{name}: no catalog file"
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A commit overwrites an older catalog under a backup, leaves a
    /// catalog at another path alone, and keeps foreign config text.
    #[test]
    fn a_codex_commit_backs_up_a_catalog_it_overwrites() {
        let dir = tmp_dir("codex-catalog-backup");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "backup");
        let config = instance.config_root.as_path().join("config.toml");
        std::fs::write(
            &config,
            "# mine\nforeign = true\nmodel_catalog_json = \"user-catalog.json\"\n",
        )
        .unwrap();
        let user_catalog = instance.config_root.as_path().join("user-catalog.json");
        std::fs::write(&user_catalog, "sentinel-user-catalog").unwrap();
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        std::fs::write(&catalog_path, "sentinel-old-catalog").unwrap();

        let outcome = commit_add(&instance, &cx, &universal_provider("prov-a"));
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains("# mine"), "{text}");
        assert!(text.contains("foreign = true"), "{text}");
        assert!(
            text.contains("model_catalog_json = \"superai-models.json\""),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(&user_catalog).unwrap(),
            "sentinel-user-catalog"
        );
        assert_eq!(outcome.extra_paths, vec![catalog_path.clone()]);
        assert!(
            outcome
                .backups
                .iter()
                .any(
                    |backup| backup.source_path.as_path() == catalog_path.as_path()
                        && backup
                            .backup_path
                            .as_ref()
                            .is_some_and(|path| path.as_path().exists())
                ),
            "the old catalog was backed up: {:?}",
            outcome.backups
        );
        let catalog: Value =
            serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        assert_eq!(catalog["models"][0]["slug"], "model-a");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A second identical commit leaves the config and the catalog alone.
    #[test]
    fn a_second_codex_commit_rewrites_neither_file() {
        let dir = tmp_dir("codex-catalog-stable");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "stable");
        let provider = universal_provider("stable-prov");
        commit_add(&instance, &cx, &provider);
        let config = instance.config_root.as_path().join("config.toml");
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        let first_config = std::fs::read(&config).unwrap();
        let first_catalog = std::fs::read(&catalog_path).unwrap();
        commit_add(&instance, &cx, &provider);
        assert_eq!(std::fs::read(&config).unwrap(), first_config);
        assert_eq!(std::fs::read(&catalog_path).unwrap(), first_catalog);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A preview names the pointer and a count-only catalog line, writes
    /// nothing, and carries no prompt text.
    #[test]
    fn a_codex_preview_is_read_only_and_hides_the_prompt() {
        let dir = tmp_dir("codex-catalog-preview");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "preview");
        let provider = universal_provider("preview-prov");
        let preview = preview_provider_change(
            &instance,
            &cx,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
        );
        assert!(preview.supported, "{preview:?}");
        assert!(
            preview
                .edits
                .iter()
                .any(|line| line == "model_catalog_json: (absent) -> superai-models.json"),
            "{:?}",
            preview.edits
        );
        assert!(
            preview.edits.iter().any(|line| line
                == "superai-models.json: (written) 1 model from provider `preview-prov`"),
            "{:?}",
            preview.edits
        );
        assert_eq!(
            preview.extra_files,
            [instance
                .config_root
                .as_path()
                .join(CODEX_MODEL_CATALOG_FILE)]
        );
        let shown = format!("{preview:?}");
        assert!(
            !shown.contains("You are a coding agent"),
            "the preview leaked the prompt"
        );
        assert!(
            entries_under(&instance).is_empty(),
            "a preview wrote a file"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A catalog path held by a directory fails the whole commit and
    /// leaves the config bytes as they were.
    #[test]
    fn a_catalog_path_held_by_a_directory_rolls_the_commit_back() {
        let dir = tmp_dir("codex-catalog-directory");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "directory");
        let config = instance.config_root.as_path().join("config.toml");
        let original = "model = \"gpt-4o\"\n";
        std::fs::write(&config, original).unwrap();
        std::fs::create_dir(
            instance
                .config_root
                .as_path()
                .join(CODEX_MODEL_CATALOG_FILE),
        )
        .unwrap();
        let provider = universal_provider("dir-prov");
        let error = commit_provider_change(
            &instance,
            &cx,
            &ProviderChange::AddOrUpdate {
                provider: &provider,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(!error.to_string().is_empty());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Codex sync needs the entry first, then rewrites only the catalog.
    #[test]
    fn a_codex_model_list_sync_rewrites_only_the_catalog() {
        let dir = tmp_dir("codex-sync");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "sync");
        let mut provider = universal_provider("sync-prov");
        let error = commit_sync(&instance, &cx, &provider).unwrap_err();
        assert!(
            error.to_string().contains("apply the provider first"),
            "{error}"
        );
        assert!(
            !instance
                .config_root
                .as_path()
                .join(CODEX_MODEL_CATALOG_FILE)
                .exists()
        );

        let entry = commit_add(&instance, &cx, &provider).path;
        let before = std::fs::read(&entry).unwrap();
        let mut second = provider.model_list[0].clone();
        second.id = "model-b".to_owned();
        provider.model_list.push(second);
        let outcome = commit_sync(&instance, &cx, &provider).unwrap();
        assert_eq!(
            std::fs::read(&entry).unwrap(),
            before,
            "the config entry is untouched"
        );
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        assert_eq!(outcome.extra_paths, vec![catalog_path.clone()]);
        let catalog: Value =
            serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, ["model-a", "model-b"]);
        assert!(outcome.applied.iter().any(
            |line| line == "superai-models.json: (written) 2 models from provider `sync-prov`"
        ));

        let mut empty = provider.clone();
        empty.model_list = Vec::new();
        let error = commit_sync(&instance, &cx, &empty).unwrap_err();
        assert!(error.to_string().contains("lists no model"), "{error}");
        let mut retired_only = provider.clone();
        retired_only
            .model_list
            .iter_mut()
            .for_each(|model| model.status = crate::provider::ModelStatus::Retired);
        let error = commit_sync(&instance, &cx, &retired_only).unwrap_err();
        assert!(error.to_string().contains("lists no model"), "{error}");

        let trae = crate::adapters::trae_agent::TraeAgentAdapter::new().unwrap();
        let trae_instance = instance_in(&dir, "trae-agent", "sync");
        let trae_provider = universal_provider("sync-prov");
        commit_add(&trae_instance, &trae, &trae_provider);
        let error = commit_sync(&trae_instance, &trae, &trae_provider).unwrap_err();
        assert!(
            error.to_string().contains("another provider shape"),
            "{error}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removing a provider that did not write the catalog leaves the
    /// catalog and its pointer exactly as they were.
    #[test]
    fn removing_a_non_selected_codex_provider_leaves_the_catalog() {
        let dir = tmp_dir("codex-remove-other");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "other");
        let config = instance.config_root.as_path().join("config.toml");
        std::fs::write(
            &config,
            "model = \"gpt-4o\"\n\n[model_providers.b-prov]\nname = \"B\"\nbase_url = \"https://api.example.com/v1\"\n",
        )
        .unwrap();
        commit_add(&instance, &cx, &universal_provider("a-prov"));
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        let catalog_before = std::fs::read(&catalog_path).unwrap();
        commit_provider_change(
            &instance,
            &cx,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("b-prov").unwrap(),
                reassign_to: None,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read(&catalog_path).unwrap(), catalog_before);
        let after = load_surface_value(&config, DocumentKind::Toml)
            .unwrap()
            .expect("the file still parses");
        assert_eq!(
            value_at(&after, "model_catalog_json"),
            Some(&Value::String(CODEX_MODEL_CATALOG_FILE.to_owned()))
        );
        assert!(value_at(&after, "model_providers.b-prov").is_none());
        assert!(value_at(&after, "model_providers.a-prov").is_some());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removing the selected provider without a reassignment refuses
    /// with the config and the catalog both untouched.
    #[test]
    fn removing_the_selected_codex_provider_without_reassign_leaves_both_files() {
        let dir = tmp_dir("codex-remove-dangling");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "dangling");
        commit_add(&instance, &cx, &universal_provider("a-prov"));
        let config = instance.config_root.as_path().join("config.toml");
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        let config_before = std::fs::read(&config).unwrap();
        let catalog_before = std::fs::read(&catalog_path).unwrap();
        let error = commit_provider_change(
            &instance,
            &cx,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("a-prov").unwrap(),
                reassign_to: None,
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("dangling default"), "{error}");
        assert_eq!(std::fs::read(&config).unwrap(), config_before);
        assert_eq!(std::fs::read(&catalog_path).unwrap(), catalog_before);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removing the selected provider with a reassignment regenerates
    /// the catalog for the next provider.
    #[test]
    fn removing_the_selected_codex_provider_regenerates_the_catalog() {
        let dir = tmp_dir("codex-remove-reassign");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "reassign");
        commit_add(&instance, &cx, &universal_provider("a-prov"));
        let mut next = universal_provider("b-prov");
        next.model_list[0].id = "model-b".to_owned();
        let outcome = commit_provider_change(
            &instance,
            &cx,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("a-prov").unwrap(),
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        assert_eq!(outcome.extra_paths, vec![catalog_path.clone()]);
        let catalog: Value =
            serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, ["model-b"]);
        let config = instance.config_root.as_path().join("config.toml");
        let after = load_surface_value(&config, DocumentKind::Toml)
            .unwrap()
            .expect("the file still parses");
        assert_eq!(
            value_at(&after, "model_provider"),
            Some(&Value::String("b-prov".to_owned()))
        );
        assert_eq!(
            value_at(&after, "model_catalog_json"),
            Some(&Value::String(CODEX_MODEL_CATALOG_FILE.to_owned()))
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Removing the selected provider for one with no models drops the
    /// pointer and deletes the unmodified catalog it owned.
    #[test]
    fn removing_the_selected_codex_provider_for_a_model_less_one_drops_the_catalog() {
        let dir = tmp_dir("codex-remove-model-less");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "model-less");
        commit_add(&instance, &cx, &universal_provider("a-prov"));
        let mut next = universal_provider("b-prov");
        next.model_list = Vec::new();
        let outcome = commit_provider_change(
            &instance,
            &cx,
            &ProviderChange::RemoveProvider {
                provider_id: &ProviderId::new("a-prov").unwrap(),
                reassign_to: Some(&next),
            },
            &ProviderChangeOptions::default(),
        )
        .unwrap();
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("lists no model; no catalog written")),
            "{:?}",
            outcome.warnings
        );
        let config = instance.config_root.as_path().join("config.toml");
        let after = load_surface_value(&config, DocumentKind::Toml)
            .unwrap()
            .expect("the file still parses");
        assert!(value_at(&after, "model_catalog_json").is_none());
        assert!(
            !instance
                .config_root
                .as_path()
                .join(CODEX_MODEL_CATALOG_FILE)
                .exists(),
            "the owned, unmodified catalog is gone"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An unwire of a clean Codex add puts the config back, deletes the
    /// catalog it created, and leaves nothing for a second unwire.
    #[test]
    fn unwiring_a_clean_codex_add_takes_the_catalog_with_it() {
        let dir = tmp_dir("codex-unwire-clean");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "clean");
        let config = instance.config_root.as_path().join("config.toml");
        let seed = "# user comment\nmodel = \"gpt-4o\"\n";
        std::fs::write(&config, seed).unwrap();
        commit_add(&instance, &cx, &universal_provider("glm-x"));
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        assert!(catalog_path.exists());

        let preview = preview_unwire(&instance, &cx, "glm-x");
        assert!(preview.supported, "{preview:?}");
        assert_eq!(preview.extra_files, vec![catalog_path.clone()]);
        assert!(
            preview
                .edits
                .iter()
                .any(|line| line == "superai-models.json: (removed)"),
            "{:?}",
            preview.edits
        );
        let outcome = unwire(&instance, &cx, "glm-x").unwrap();
        assert_eq!(outcome.extra_paths, vec![catalog_path.clone()]);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), seed);
        assert!(!catalog_path.exists());
        let again = preview_unwire(&instance, &cx, "glm-x");
        assert!(!again.supported, "{again:?}");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A hand-edited catalog survives unwire: the pointer goes back, the
    /// file stays, and the warning says why.
    #[test]
    fn unwiring_leaves_a_hand_edited_codex_catalog_alone() {
        let dir = tmp_dir("codex-unwire-edited");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "edited");
        let config = instance.config_root.as_path().join("config.toml");
        let seed = "model = \"gpt-4o\"\n";
        std::fs::write(&config, seed).unwrap();
        commit_add(&instance, &cx, &universal_provider("glm-x"));
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        std::fs::write(&catalog_path, "{\"mine\": true}\n").unwrap();

        let preview = preview_unwire(&instance, &cx, "glm-x");
        assert!(preview.supported, "{preview:?}");
        assert!(
            preview.warnings.iter().any(|warning| warning
                .contains("`superai-models.json`: changed since superai wrote it; left as it is")),
            "{:?}",
            preview.warnings
        );
        assert!(preview.extra_files.is_empty(), "{preview:?}");
        unwire(&instance, &cx, "glm-x").unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), seed);
        assert_eq!(
            std::fs::read_to_string(&catalog_path).unwrap(),
            "{\"mine\": true}\n"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// An unwire after overwriting a catalog the user already had puts
    /// the backed-up bytes back.
    #[test]
    fn unwiring_restores_a_codex_catalog_superai_overwrote() {
        let dir = tmp_dir("codex-unwire-restore");
        let cx = crate::adapters::codex_cli::CodexCliAdapter::new().unwrap();
        let instance = instance_in(&dir, "codex-cli", "restore");
        let config = instance.config_root.as_path().join("config.toml");
        let seed = "model = \"gpt-4o\"\n";
        std::fs::write(&config, seed).unwrap();
        let catalog_path = instance
            .config_root
            .as_path()
            .join(CODEX_MODEL_CATALOG_FILE);
        std::fs::write(&catalog_path, "{\"sentinel\": true}\n").unwrap();
        commit_add(&instance, &cx, &universal_provider("glm-x"));

        let outcome = unwire(&instance, &cx, "glm-x").unwrap();
        assert_eq!(outcome.extra_paths, vec![catalog_path.clone()]);
        assert_eq!(
            std::fs::read_to_string(&catalog_path).unwrap(),
            "{\"sentinel\": true}\n"
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), seed);
        drop(std::fs::remove_dir_all(&dir));
    }
}
