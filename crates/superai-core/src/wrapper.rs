//! Wrapper generation for isolated instances: deterministic, safely
//! quoted launchers with identity/digest markers; secrets never embedded.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::adapter::WrapperPlan;
use crate::error::{CoreError, Result};
use crate::ids::HarnessId;
use crate::instance::Instance;
use crate::paths::WrapperPath;

/// Generator version written into wrappers.
pub const GENERATOR_VERSION: &str = env!("CARGO_PKG_VERSION");

fn compute_digest(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Quote a string for POSIX `sh` using single quotes, escaping inner `'`.
pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    // Replace each ' with '\'' (close, escaped, reopen)
    let escaped = value.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Map a harness to its primary relocation env var, if known.
pub fn env_var_for_harness(harness: &HarnessId) -> String {
    match harness.as_str() {
        "claude-code" => "CLAUDE_CONFIG_DIR".to_owned(),
        "codex-cli" => "CODEX_HOME".to_owned(),
        "opencode" => "XDG_CONFIG_HOME".to_owned(),
        "cline" => "CLINE_DATA_DIR".to_owned(),
        "aider" => "HOME".to_owned(),
        other => {
            let upper = other.to_ascii_uppercase().replace('-', "_");
            format!("{upper}_CONFIG_DIR")
        }
    }
}

/// Fallback executable name for a harness.
pub fn executable_for_harness(harness: &HarnessId) -> String {
    match harness.as_str() {
        "claude-code" => "claude".to_owned(),
        "codex-cli" => "codex".to_owned(),
        "opencode" => "opencode".to_owned(),
        "cline" => "cline".to_owned(),
        "aider" => "aider".to_owned(),
        other => other.to_owned(),
    }
}

/// Env keys reach every launcher dialect unquoted; only identifier-
/// shaped keys can never inject, so generation refuses the rest.
fn env_key_is_identifier(key: &str) -> bool {
    key.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// First plan env key (set or unset) that is not identifier-shaped.
fn first_invalid_env_key(plan: &WrapperPlan) -> Option<&str> {
    plan.env_vars
        .iter()
        .map(|(k, _)| k.as_str())
        .chain(plan.env_unset.iter().map(String::as_str))
        .find(|k| !env_key_is_identifier(k))
}

fn invalid_env_key_error(key: &str) -> CoreError {
    CoreError::Validation {
        field: "wrapper_env".to_owned(),
        reason: format!("env key must be an identifier ([A-Za-z_][A-Za-z0-9_]*): `{key}`"),
    }
}

fn check_wrapper_text(value: &str, field: &str, is_cmd: bool) -> Result<()> {
    if value.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err(CoreError::Validation {
            field: field.to_owned(),
            reason: "must not contain newline, carriage return, or NUL".to_owned(),
        });
    }
    if is_cmd && value.contains('"') {
        return Err(CoreError::Validation {
            field: field.to_owned(),
            reason: "must not contain double quote in a cmd wrapper".to_owned(),
        });
    }
    Ok(())
}

fn validate_wrapper_generation(
    instance: &Instance,
    plan: &WrapperPlan,
    generator_version: &str,
    is_cmd: bool,
) -> Result<()> {
    if let Some(key) = first_invalid_env_key(plan) {
        return Err(invalid_env_key_error(key));
    }
    check_wrapper_text(generator_version, "wrapper.generator_version", is_cmd)?;
    check_wrapper_text(instance.name.as_str(), "wrapper.instance", is_cmd)?;
    check_wrapper_text(instance.id.as_str(), "wrapper.instance", is_cmd)?;
    check_wrapper_text(instance.harness.as_str(), "wrapper.harness", is_cmd)?;
    for (_, value) in &plan.env_vars {
        check_wrapper_text(value, "wrapper.env", is_cmd)?;
    }
    for arg in &plan.args {
        check_wrapper_text(arg, "wrapper.args", is_cmd)?;
    }
    check_wrapper_text(
        &plan_executable(instance, plan),
        "wrapper.executable",
        is_cmd,
    )
}

/// Build the `sh` wrapper deterministically: marker+digest, quoted env
/// exports, unsets (WRP-02), `exec` with `"$@"`; returns `(content, digest)`.
pub fn generate_shell_wrapper(instance: &Instance, plan: &WrapperPlan) -> Result<(String, String)> {
    generate_shell_wrapper_with_version(instance, plan, GENERATOR_VERSION)
}

/// The binary the wrapper execs: the plan's explicit executable reference
/// (WRP-01), else the instance's pinned binary, else the harness default.
fn plan_executable<'a>(instance: &'a Instance, plan: &'a WrapperPlan) -> String {
    if let Some(exe) = &plan.executable {
        return exe.clone();
    }
    instance.binary.as_ref().map_or_else(
        || executable_for_harness(&instance.harness),
        ToString::to_string,
    )
}

/// Marker line shared by every launcher dialect (digest placeholder form).
fn marker_line(instance: &Instance, generator_version: &str) -> String {
    format!(
        "# superai wrapper instance={} id={} harness={} generator={} digest=PLACEHOLDER",
        instance.name, instance.id, instance.harness, generator_version
    )
}

fn cmd_marker_line(instance: &Instance, generator_version: &str) -> String {
    format!(
        "rem superai wrapper instance={} id={} harness={} generator={} digest=PLACEHOLDER",
        instance.name, instance.id, instance.harness, generator_version
    )
}

/// Join lines, compute the placeholder-content digest, then embed it.
fn finalize_digest(lines: &[String]) -> (String, String) {
    let content_without_digest = lines.join("\n") + "\n";
    let digest = compute_digest(content_without_digest.as_bytes());
    let content =
        content_without_digest.replacen("digest=PLACEHOLDER", &format!("digest={digest}"), 1);
    (content, digest)
}

/// Same as [`generate_shell_wrapper`] but with explicit generator version.
pub fn generate_shell_wrapper_with_version(
    instance: &Instance,
    plan: &WrapperPlan,
    generator_version: &str,
) -> Result<(String, String)> {
    validate_wrapper_generation(instance, plan, generator_version, false)?;
    let binary_name = plan_executable(instance, plan);

    let mut lines: Vec<String> = vec!["#!/bin/sh".to_owned()];
    lines.push(marker_line(instance, generator_version));
    lines.push("# generated: do not edit manually; edits will be detected as drift".to_owned());
    lines.push("set -eu".to_owned());
    for (key, value) in &plan.env_vars {
        let quoted = shell_quote(value);
        lines.push(format!("export {key}={quoted}"));
    }
    // WRP-02: unset inherited variables the isolated profile must not see.
    for key in &plan.env_unset {
        lines.push(format!("unset {key}"));
    }
    let mut exec_parts: Vec<String> = Vec::new();
    exec_parts.push("exec".to_owned());
    exec_parts.push(shell_quote(&binary_name));
    for arg in &plan.args {
        exec_parts.push(shell_quote(arg));
    }
    exec_parts.push("\"$@\"".to_owned());
    lines.push(exec_parts.join(" "));
    Ok(finalize_digest(&lines))
}

/// Quote a value for PowerShell single-quoted strings (`'` doubles to `''`).
pub fn powershell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    let escaped = value.replace('\'', "''");
    format!("'{escaped}'")
}

/// Windows PowerShell launcher (WRP-02), content-parallel to the sh one;
/// no `exec` exists, so it runs foreground and exits `$LASTEXITCODE`.
pub fn generate_powershell_wrapper(
    instance: &Instance,
    plan: &WrapperPlan,
) -> Result<(String, String)> {
    generate_powershell_wrapper_with_version(instance, plan, GENERATOR_VERSION)
}

/// Same as [`generate_powershell_wrapper`] but with explicit generator version.
pub fn generate_powershell_wrapper_with_version(
    instance: &Instance,
    plan: &WrapperPlan,
    generator_version: &str,
) -> Result<(String, String)> {
    validate_wrapper_generation(instance, plan, generator_version, false)?;
    let binary = plan_executable(instance, plan);
    let mut lines: Vec<String> = vec![
        marker_line(instance, generator_version),
        "# generated: do not edit manually; edits will be detected as drift".to_owned(),
        "Set-StrictMode -Version Latest".to_owned(),
    ];
    lines.push("$ErrorActionPreference = 'Stop'".to_owned());
    for (key, value) in &plan.env_vars {
        lines.push(format!("$env:{} = {}", key, powershell_quote(value)));
    }
    for key in &plan.env_unset {
        lines.push(format!(
            "Remove-Item Env:\\{key} -ErrorAction SilentlyContinue"
        ));
    }
    let mut invoke: Vec<String> = vec!["&".to_owned(), powershell_quote(&binary)];
    for arg in &plan.args {
        invoke.push(powershell_quote(arg));
    }
    invoke.push("@args".to_owned());
    lines.push(invoke.join(" "));
    lines.push("exit $LASTEXITCODE".to_owned());
    Ok(finalize_digest(&lines))
}

/// Quote a value for cmd.exe (`"` doubles; `%` is escaped with `%%` so a
/// value can never inject variable expansion).
pub fn cmd_quote(value: &str) -> String {
    let escaped = value.replace('"', "\"\"").replace('%', "%%");
    format!("\"{escaped}\"")
}

/// Same escaping as [`cmd_quote`] for `set "VAR=..."`: an unescaped `"`
/// would chain commands, `%` would expand variables.
fn cmd_env_value(value: &str) -> String {
    value.replace('"', "\"\"").replace('%', "%%")
}

/// Windows `cmd` launcher (WRP-02): same marker/digest discipline, env
/// via escaped `set`, unsets via `set "VAR="`, forwards `%*`.
pub fn generate_cmd_wrapper(instance: &Instance, plan: &WrapperPlan) -> Result<(String, String)> {
    generate_cmd_wrapper_with_version(instance, plan, GENERATOR_VERSION)
}

/// Same as [`generate_cmd_wrapper`] but with explicit generator version.
pub fn generate_cmd_wrapper_with_version(
    instance: &Instance,
    plan: &WrapperPlan,
    generator_version: &str,
) -> Result<(String, String)> {
    validate_wrapper_generation(instance, plan, generator_version, true)?;
    let binary = plan_executable(instance, plan);
    let mut lines: Vec<String> = vec![
        "@echo off".to_owned(),
        cmd_marker_line(instance, generator_version),
    ];
    lines.push("rem generated: do not edit manually; edits will be detected as drift".to_owned());
    for (key, value) in &plan.env_vars {
        lines.push(format!("set \"{key}={}\"", cmd_env_value(value)));
    }
    for key in &plan.env_unset {
        lines.push(format!("set \"{key}=\""));
    }
    let mut run: Vec<String> = vec![cmd_quote(&binary)];
    for arg in &plan.args {
        run.push(cmd_quote(arg));
    }
    run.push("%*".to_owned());
    lines.push(run.join(" "));
    Ok(finalize_digest(&lines))
}

/// Plan a wrapper for an instance via its adapter when possible, otherwise
/// using the generic env var mapping.
pub fn plan_wrapper_for_instance(instance: &Instance, plan: Option<WrapperPlan>) -> WrapperPlan {
    if let Some(p) = plan {
        return p;
    }
    let mut wrapper_plan = WrapperPlan::new(&format!("wrapper for {}", instance.harness));
    let env_var = env_var_for_harness(&instance.harness);
    wrapper_plan
        .env_vars
        .push((env_var, instance.config_root.to_string()));
    wrapper_plan
}

/// Refuse a wrapper directory other users can write to, or a missing one
/// under a world-writable non-sticky ancestor.
pub(crate) fn check_wrapper_dir(dir: &Path) -> Result<()> {
    superai_config::permissions::check_dir_or_ancestors_not_world_writable(dir)
        .map_err(CoreError::Config)
}

/// Check existing ancestors before creating missing directories with at most
/// 0755 bits, then re-check the final directory.
pub(crate) fn ensure_wrapper_dir(dir: &Path) -> Result<()> {
    superai_config::permissions::check_dir_or_ancestors_not_world_writable(dir)
        .map_err(CoreError::Config)?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o755);
    }
    builder.create(dir).map_err(|e| {
        CoreError::Config(superai_config::ConfigError::Io {
            path: dir.to_path_buf(),
            source: e,
        })
    })?;
    superai_config::permissions::check_dir_not_world_writable(dir).map_err(CoreError::Config)
}

/// Write atomically (executable on unix). WRP-08: a file that is not a
/// superai-owned wrapper is refused, never overwritten; owned files back up.
pub fn write_wrapper(path: &WrapperPath, content: &str) -> Result<String> {
    let target = path.as_path();
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_wrapper_dir(parent)?;
    }
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CoreError::ForeignOwnership {
                    path: target.to_path_buf(),
                    owner: format!(
                        "existing launcher at {} is a symlink; detach it explicitly first",
                        target.display()
                    ),
                });
            }
            if meta.is_dir() {
                return Err(CoreError::Validation {
                    field: "wrapper.path".to_owned(),
                    reason: format!("wrapper path {} is a directory", target.display()),
                });
            }
            // Foreign-file refusal: only an owned wrapper may be replaced.
            match detect_wrapper_kind(target) {
                WrapperKind::SuperaiOwned { .. } | WrapperKind::Missing => {}
                WrapperKind::Foreign { reason } | WrapperKind::Opaque { reason } => {
                    return Err(CoreError::ForeignOwnership {
                        path: target.to_path_buf(),
                        owner: format!(
                            "existing launcher at {} is not superai-owned ({reason}); detach it \
                             explicitly first",
                            target.display()
                        ),
                    });
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(CoreError::Validation {
                field: "wrapper.path".to_owned(),
                reason: format!("cannot stat wrapper path {}: {e}", target.display()),
            });
        }
    }
    superai_config::transaction::commit_file_with_mode(
        "wrapper-install",
        target,
        content.as_bytes(),
        superai_config::document::DocumentKind::Opaque,
        0o755,
    )
    .map_err(CoreError::Config)?;
    let written = std::fs::read(target).map_err(|e| {
        CoreError::Config(superai_config::ConfigError::Io {
            path: target.to_path_buf(),
            source: e,
        })
    })?;
    if written != content.as_bytes() {
        return Err(CoreError::Verification {
            path: target.to_path_buf(),
            kind: "digest".to_owned(),
            reason: "wrapper content mismatch after write".to_owned(),
        });
    }
    Ok(wrapper_digest_for_content(content))
}

fn extract_digest(content: &str) -> Option<String> {
    let (_, after) = content.split_once("digest=")?;
    let digest = after.split(['\n', ' ', '"', '\'']).next()?;
    if digest.is_empty() || digest == "PLACEHOLDER" {
        None
    } else {
        Some(digest.to_owned())
    }
}

pub(crate) fn read_up_to(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Whether a wrapper is superai-owned: parseable against the generated
/// grammar plus marker+digest (WRP-08; never a substring match).
pub fn is_owned_wrapper(path: &Path, expected_digest: Option<&str>) -> bool {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    let Ok(bytes) = read_up_to(path, MAX_WRAPPER_BYTES as u64 + 1) else {
        return false;
    };
    if bytes.len() > MAX_WRAPPER_BYTES {
        return false;
    }
    let Ok(content) = String::from_utf8(bytes) else {
        return false;
    };
    owned_wrapper_from_content(Some(content.as_str()), expected_digest)
}

pub(crate) fn owned_wrapper_from_content(
    content: Option<&str>,
    expected_digest: Option<&str>,
) -> bool {
    let Some(content) = content else {
        return false;
    };
    let Some(parsed) = parse_wrapper_content(content) else {
        return false;
    };
    let Some(marker) = parsed.marker.as_deref() else {
        return false;
    };
    if !marker.contains("superai wrapper") {
        return false;
    }
    let Some(actual) = parsed.digest.as_deref() else {
        return false;
    };
    if !embedded_digest_verifies(content, actual) {
        return false;
    }
    match expected_digest {
        Some(expected) => expected == actual,
        None => true,
    }
}

/// Remove an owned wrapper without a verify-then-remove window: rename
/// aside, re-verify, delete; raced bytes go back and the removal refuses.
pub fn remove_owned_wrapper_verified(path: &Path, expected_digest: Option<&str>) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    if !is_owned_wrapper(path, expected_digest) {
        return Ok(false);
    }
    let file_name =
        path.file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| CoreError::InvalidPath {
                kind: "wrapper".to_owned(),
                value: path.display().to_string(),
                reason: "wrapper path has no usable file name".to_owned(),
            })?;
    let unique = {
        use std::time::{SystemTime, UNIX_EPOCH};
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        format!("{millis:013}-{}", std::process::id())
    };
    let temp = path.with_file_name(format!(".{file_name}.superai-remove-{unique}"));
    std::fs::rename(path, &temp).map_err(|e| {
        CoreError::Config(superai_config::ConfigError::Io {
            path: path.to_path_buf(),
            source: e,
        })
    })?;
    if is_owned_wrapper(&temp, expected_digest) {
        std::fs::remove_file(&temp).map_err(|e| {
            CoreError::Config(superai_config::ConfigError::Io {
                path: temp.clone(),
                source: e,
            })
        })?;
        return Ok(true);
    }
    // The moved bytes are not ours: put them back untouched and refuse.
    std::fs::rename(&temp, path).map_err(|e| CoreError::Commit {
        path: path.to_path_buf(),
        reason: format!(
            "wrapper changed under the removal; foreign bytes now sit at {} and cannot \
                 be returned: {e}",
            temp.display()
        ),
    })?;
    Err(CoreError::ForeignOwnership {
        path: path.to_path_buf(),
        owner: "wrapper changed under the removal; left in place".to_owned(),
    })
}

/// What a wrapper file on disk appears to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WrapperKind {
    /// File does not exist.
    Missing,
    /// Superai-owned wrapper with a verifiable digest.
    SuperaiOwned {
        /// Digest embedded in the marker.
        digest: String,
        /// Instance id from the marker, if parseable.
        instance_id: Option<String>,
    },
    /// User-owned wrapper that matches a known isolation recipe but is not superai-owned.
    Foreign {
        /// Reason it was classified as foreign.
        reason: String,
    },
    /// File exists but does not match generated grammar; treated as opaque.
    Opaque {
        /// Reason it is opaque.
        reason: String,
    },
}

/// Minimal parsed view of a generated wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWrapper {
    /// Raw shebang line, e.g. `#!/bin/sh`.
    pub shebang: String,
    /// Instance marker line, if present.
    pub marker: Option<String>,
    /// Exported environment assignments in order.
    pub env_vars: Vec<(String, String)>,
    /// Environment variables the wrapper unsets, in order (WRP-02).
    pub env_unset: Vec<String>,
    /// Exec target binary (unquoted).
    pub exec_target: Option<String>,
    /// Extra exec args (unquoted) before `"$@"`.
    pub exec_args: Vec<String>,
    /// Whether the script ends with `"$@"`.
    pub forwards_args: bool,
    /// Digest extracted from the marker, if any.
    pub digest: Option<String>,
}

/// Maximum wrapper size that we attempt to parse (bounded parsing per DRF-03).
const MAX_WRAPPER_BYTES: usize = 32 * 1024;

/// Hex digest of wrapper content; secrets never appear because they
/// are never embedded in the wrapper.
pub fn content_digest(content: &str) -> String {
    compute_digest(content.as_bytes())
}

/// Recompute the digest generation would embed for this content; for
/// already-generated wrappers this equals the marker digest.
pub fn wrapper_digest_for_content(content: &str) -> String {
    extract_digest(content).unwrap_or_else(|| compute_digest(content.as_bytes()))
}

/// Detect what sits at `path`; never executes it. Parsing is bounded to
/// the generated grammar; oversized or unreadable files are `Opaque`.
pub fn detect_wrapper_kind(path: &Path) -> WrapperKind {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return WrapperKind::Missing,
        Err(e) => {
            return WrapperKind::Opaque {
                reason: format!("cannot stat {}: {e}", path.display()),
            };
        }
    };
    if meta.is_dir() {
        return WrapperKind::Opaque {
            reason: format!("wrapper path {} is a directory", path.display()),
        };
    }
    let total_len = meta.len();
    let data = match read_up_to(path, MAX_WRAPPER_BYTES as u64 + 1) {
        Ok(d) => d,
        Err(e) => {
            return WrapperKind::Opaque {
                reason: format!("cannot read {}: {e}", path.display()),
            };
        }
    };
    wrapper_kind_from_bytes(&data, total_len)
}

pub(crate) fn wrapper_kind_from_bytes(data: &[u8], total_len: u64) -> WrapperKind {
    if data.len() > MAX_WRAPPER_BYTES {
        let reported = total_len.max(data.len() as u64);
        return WrapperKind::Opaque {
            reason: format!(
                "wrapper too large ({reported} bytes > {MAX_WRAPPER_BYTES}); refusing to parse"
            ),
        };
    }
    let content = String::from_utf8_lossy(data);
    detect_wrapper_kind_from_content(&content)
}

fn detect_wrapper_kind_from_content(content: &str) -> WrapperKind {
    if let Some(parsed) = parse_wrapper_content(content)
        && let Some(digest) = parsed.digest.as_deref()
        && embedded_digest_verifies(content, digest)
    {
        return WrapperKind::SuperaiOwned {
            digest: digest.to_owned(),
            instance_id: parsed.marker.as_deref().and_then(marker_instance_id),
        };
    }
    if looks_like_known_recipe(content) {
        WrapperKind::Foreign {
            reason: "matches known isolation recipe but no superai marker".to_owned(),
        }
    } else if is_opaque_shell(content) {
        WrapperKind::Opaque {
            reason: "does not match generated wrapper grammar".to_owned(),
        }
    } else {
        WrapperKind::Opaque {
            reason: "unrecognized wrapper content".to_owned(),
        }
    }
}

fn looks_like_known_recipe(content: &str) -> bool {
    // Known env vars we emit for isolation; a user wrapper that sets one of them and execs is likely a recipe.
    const KNOWN_VARS: &[&str] = &[
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "GOOSE_PATH_ROOT",
        "OPENCODE_CONFIG_DIR",
        "CLINE_DATA_DIR",
        "XDG_CONFIG_HOME",
    ];
    let has_known_env = KNOWN_VARS.iter().any(|v| content.contains(v));
    let has_exec = content.contains("exec ") || content.contains("exec\"");
    has_known_env && has_exec
}

fn is_opaque_shell(content: &str) -> bool {
    // The generated grammar is shebang, marker, set -eu, exports, exec line;
    // anything with control flow is opaque.
    for token in [
        " if ",
        " for ",
        " while ",
        " case ",
        " function ",
        " source ",
        ". ",
        " eval ",
    ] {
        if content.contains(token) {
            return true;
        }
    }
    // Without a shebang it may be a binary shim; never ours.
    !content.starts_with("#!/bin/sh") && !content.starts_with("#!/usr/bin/env")
}

/// Parse a wrapper matching the generated grammar, bounded; `None`
/// when the content does not match (opaque).
pub fn parse_wrapper_content(content: &str) -> Option<ParsedWrapper> {
    if content.len() > MAX_WRAPPER_BYTES {
        return None;
    }
    if content.chars().any(|c| matches!(c, '\r' | '\0')) {
        return None;
    }
    let lines: Vec<&str> = content.lines().collect();
    let first = lines.first()?;
    if *first == "#!/bin/sh" {
        parse_shell_wrapper(&lines)
    } else if first.starts_with("# superai wrapper") {
        parse_powershell_wrapper(&lines)
    } else if *first == "@echo off" {
        parse_cmd_wrapper(&lines)
    } else {
        None
    }
}

fn parse_marker_line(line: &str, prefix: &str) -> Option<String> {
    let rest = line.strip_prefix(prefix)?;
    let id_at = rest.find(" id=")?;
    let instance = rest.get(..id_at)?;
    let after_id = rest.get(id_at + 4..)?;
    let harness_at = after_id.find(" harness=")?;
    let id = after_id.get(..harness_at)?;
    let after_harness = after_id.get(harness_at + 9..)?;
    let generator_at = after_harness.find(" generator=")?;
    let harness = after_harness.get(..generator_at)?;
    let after_generator = after_harness.get(generator_at + 11..)?;
    let digest_at = after_generator.find(" digest=")?;
    let generator = after_generator.get(..digest_at)?;
    let digest = after_generator.get(digest_at + 8..)?;
    for value in [instance, id, harness, generator] {
        if value.is_empty() || value.trim() != value {
            return None;
        }
    }
    if digest.len() != 16 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(digest.to_owned())
}

fn marker_instance_id(marker: &str) -> Option<String> {
    let id_at = marker.find(" id=")?;
    let after = marker.get(id_at + 4..)?;
    let end = after.find(" harness=")?;
    let id = after.get(..end)?;
    if id.is_empty() {
        None
    } else {
        Some(id.to_owned())
    }
}

fn embedded_digest_verifies(content: &str, digest: &str) -> bool {
    let needle = format!("digest={digest}");
    let Some(pos) = content.find(&needle) else {
        return false;
    };
    let mut reconstructed = String::with_capacity(content.len());
    reconstructed.push_str(content.get(..pos).unwrap_or_default());
    reconstructed.push_str("digest=PLACEHOLDER");
    reconstructed.push_str(content.get(pos + needle.len()..).unwrap_or_default());
    compute_digest(reconstructed.as_bytes()) == digest
}

fn parse_shell_token_at(chars: &[char], start: usize) -> Option<(String, usize)> {
    if chars.get(start) != Some(&'\'') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < chars.len() {
        let c = *chars.get(i)?;
        if c == '\'' {
            if chars.get(i + 1) == Some(&'\\')
                && chars.get(i + 2) == Some(&'\'')
                && chars.get(i + 3) == Some(&'\'')
            {
                out.push('\'');
                i += 4;
                continue;
            }
            return Some((out, i + 1));
        }
        out.push(c);
        i += 1;
    }
    None
}

fn decode_shell_single_quoted(token: &str) -> Option<String> {
    let chars: Vec<char> = token.chars().collect();
    let (value, next) = parse_shell_token_at(&chars, 0)?;
    if next != chars.len() {
        return None;
    }
    Some(value)
}

fn parse_shell_exec_line(line: &str) -> Option<(Vec<String>, bool)> {
    let rest = line.strip_prefix("exec ")?;
    let chars: Vec<char> = rest.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars.get(i) == Some(&'"') {
            let remaining: String = chars.get(i..)?.iter().collect();
            if remaining != "\"$@\"" {
                return None;
            }
            if tokens.is_empty() {
                return None;
            }
            return Some((tokens, true));
        }
        let (token, next) = parse_shell_token_at(&chars, i)?;
        tokens.push(token);
        i = next;
        if i == chars.len() {
            break;
        }
        if chars.get(i) != Some(&' ') {
            return None;
        }
        i += 1;
        if i >= chars.len() {
            return None;
        }
    }
    None
}

fn parse_shell_wrapper(lines: &[&str]) -> Option<ParsedWrapper> {
    let shebang = lines.first()?;
    if *shebang != "#!/bin/sh" {
        return None;
    }
    let marker = lines.get(1)?;
    let digest = parse_marker_line(marker, "# superai wrapper instance=")?;
    if lines.get(2).copied()
        != Some("# generated: do not edit manually; edits will be detected as drift")
    {
        return None;
    }
    if lines.get(3).copied() != Some("set -eu") {
        return None;
    }
    let mut env_vars: Vec<(String, String)> = Vec::new();
    let mut env_unset: Vec<String> = Vec::new();
    let mut idx = 4usize;
    while let Some(line) = lines.get(idx) {
        let Some(rest) = line.strip_prefix("export ") else {
            break;
        };
        let eq = rest.find('=')?;
        let key = rest.get(..eq)?;
        if !env_key_is_identifier(key) {
            return None;
        }
        let token = rest.get(eq + 1..)?;
        let value = unquote_shell(token)?;
        env_vars.push((key.to_owned(), value));
        idx += 1;
    }
    while let Some(line) = lines.get(idx) {
        let Some(key) = line.strip_prefix("unset ") else {
            break;
        };
        if !env_key_is_identifier(key) {
            return None;
        }
        env_unset.push(key.to_owned());
        idx += 1;
    }
    if idx + 1 != lines.len() {
        return None;
    }
    let exec_line = lines.get(idx)?;
    let (tokens, forwards) = parse_shell_exec_line(exec_line)?;
    if !forwards {
        return None;
    }
    let mut token_iter = tokens.into_iter();
    let exec_target = token_iter.next()?;
    Some(ParsedWrapper {
        shebang: (*shebang).to_owned(),
        marker: Some((*marker).to_owned()),
        env_vars,
        env_unset,
        exec_target: Some(exec_target),
        exec_args: token_iter.collect(),
        forwards_args: true,
        digest: Some(digest),
    })
}

fn parse_ps_token_at(chars: &[char], start: usize) -> Option<(String, usize)> {
    if chars.get(start) != Some(&'\'') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < chars.len() {
        let c = *chars.get(i)?;
        if c == '\'' {
            if chars.get(i + 1) == Some(&'\'') {
                out.push('\'');
                i += 2;
                continue;
            }
            return Some((out, i + 1));
        }
        out.push(c);
        i += 1;
    }
    None
}

fn decode_ps_single_quoted(token: &str) -> Option<String> {
    let chars: Vec<char> = token.chars().collect();
    let (value, next) = parse_ps_token_at(&chars, 0)?;
    if next != chars.len() {
        return None;
    }
    Some(value)
}

fn parse_ps_invoke_line(line: &str) -> Option<(Vec<String>, bool)> {
    let rest = line.strip_prefix("& ")?;
    let chars: Vec<char> = rest.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars.get(i) == Some(&'@') {
            let remaining: String = chars.get(i..)?.iter().collect();
            if remaining != "@args" || tokens.is_empty() {
                return None;
            }
            return Some((tokens, true));
        }
        let (token, next) = parse_ps_token_at(&chars, i)?;
        tokens.push(token);
        i = next;
        if i == chars.len() {
            break;
        }
        if chars.get(i) != Some(&' ') {
            return None;
        }
        i += 1;
        if i >= chars.len() {
            return None;
        }
    }
    None
}

fn parse_powershell_wrapper(lines: &[&str]) -> Option<ParsedWrapper> {
    let marker = lines.first()?;
    let digest = parse_marker_line(marker, "# superai wrapper instance=")?;
    if lines.get(1).copied()
        != Some("# generated: do not edit manually; edits will be detected as drift")
    {
        return None;
    }
    if lines.get(2).copied() != Some("Set-StrictMode -Version Latest") {
        return None;
    }
    if lines.get(3).copied() != Some("$ErrorActionPreference = 'Stop'") {
        return None;
    }
    let mut env_vars: Vec<(String, String)> = Vec::new();
    let mut env_unset: Vec<String> = Vec::new();
    let mut idx = 4usize;
    while let Some(line) = lines.get(idx) {
        let Some(rest) = line.strip_prefix("$env:") else {
            break;
        };
        let (key, token) = rest.split_once(" = ")?;
        if !env_key_is_identifier(key) {
            return None;
        }
        let value = decode_ps_single_quoted(token)?;
        env_vars.push((key.to_owned(), value));
        idx += 1;
    }
    while let Some(line) = lines.get(idx) {
        let Some(rest) = line.strip_prefix("Remove-Item Env:\\") else {
            break;
        };
        let key = rest.strip_suffix(" -ErrorAction SilentlyContinue")?;
        if !env_key_is_identifier(key) {
            return None;
        }
        env_unset.push(key.to_owned());
        idx += 1;
    }
    if idx + 2 != lines.len() {
        return None;
    }
    let invoke_line = lines.get(idx)?;
    let (tokens, forwards) = parse_ps_invoke_line(invoke_line)?;
    if !forwards || lines.get(idx + 1).copied() != Some("exit $LASTEXITCODE") {
        return None;
    }
    let mut token_iter = tokens.into_iter();
    let exec_target = token_iter.next()?;
    Some(ParsedWrapper {
        shebang: (*marker).to_owned(),
        marker: Some((*marker).to_owned()),
        env_vars,
        env_unset,
        exec_target: Some(exec_target),
        exec_args: token_iter.collect(),
        forwards_args: true,
        digest: Some(digest),
    })
}

fn decode_cmd_inner(raw: &str) -> Option<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = *chars.get(i)?;
        if c == '"' {
            if chars.get(i + 1) != Some(&'"') {
                return None;
            }
            out.push('"');
            i += 2;
        } else if c == '%' {
            if chars.get(i + 1) != Some(&'%') {
                return None;
            }
            out.push('%');
            i += 2;
        } else {
            out.push(c);
            i += 1;
        }
    }
    Some(out)
}

fn parse_cmd_token_at(chars: &[char], start: usize) -> Option<(String, usize)> {
    if chars.get(start) != Some(&'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < chars.len() {
        let c = *chars.get(i)?;
        if c == '"' {
            if chars.get(i + 1) == Some(&'"') {
                out.push('"');
                i += 2;
                continue;
            }
            return Some((out, i + 1));
        }
        if c == '%' {
            if chars.get(i + 1) != Some(&'%') {
                return None;
            }
            out.push('%');
            i += 2;
            continue;
        }
        out.push(c);
        i += 1;
    }
    None
}

fn parse_cmd_run_line(line: &str) -> Option<(Vec<String>, bool)> {
    let chars: Vec<char> = line.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars.get(i) == Some(&'%') {
            let remaining: String = chars.get(i..)?.iter().collect();
            if remaining != "%*" || tokens.is_empty() {
                return None;
            }
            return Some((tokens, true));
        }
        let (token, next) = parse_cmd_token_at(&chars, i)?;
        tokens.push(token);
        i = next;
        if i == chars.len() {
            break;
        }
        if chars.get(i) != Some(&' ') {
            return None;
        }
        i += 1;
        if i >= chars.len() {
            return None;
        }
    }
    None
}

fn parse_cmd_wrapper(lines: &[&str]) -> Option<ParsedWrapper> {
    if lines.first().copied() != Some("@echo off") {
        return None;
    }
    let marker = lines.get(1)?;
    let digest = parse_marker_line(marker, "rem superai wrapper instance=")?;
    if lines.get(2).copied()
        != Some("rem generated: do not edit manually; edits will be detected as drift")
    {
        return None;
    }
    let mut env_vars: Vec<(String, String)> = Vec::new();
    let mut env_unset: Vec<String> = Vec::new();
    let mut idx = 3usize;
    while let Some(line) = lines.get(idx) {
        let Some(inner) = line.strip_prefix("set \"") else {
            break;
        };
        let inner = inner.strip_suffix('"')?;
        let eq = inner.find('=')?;
        let key = inner.get(..eq)?;
        if !env_key_is_identifier(key) {
            return None;
        }
        let value = decode_cmd_inner(inner.get(eq + 1..)?)?;
        if value.is_empty() {
            env_unset.push(key.to_owned());
        } else {
            env_vars.push((key.to_owned(), value));
        }
        idx += 1;
    }
    if idx + 1 != lines.len() {
        return None;
    }
    let run_line = lines.get(idx)?;
    let (tokens, forwards) = parse_cmd_run_line(run_line)?;
    if !forwards {
        return None;
    }
    let mut token_iter = tokens.into_iter();
    let exec_target = token_iter.next()?;
    Some(ParsedWrapper {
        shebang: "@echo off".to_owned(),
        marker: Some((*marker).to_owned()),
        env_vars,
        env_unset,
        exec_target: Some(exec_target),
        exec_args: token_iter.collect(),
        forwards_args: true,
        digest: Some(digest),
    })
}

fn unquote_shell(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return Some(String::new());
    }
    if t == "\"$@\"" || t == "$@" {
        return Some("$@".to_owned());
    }
    if t.starts_with('\'') {
        return decode_shell_single_quoted(t);
    }
    if t.starts_with('"') {
        return None;
    }
    if t.chars()
        .any(|c| matches!(c, ' ' | '\t' | ';' | '&' | '|' | '$' | '`' | '\'' | '"'))
    {
        return None;
    }
    Some(t.to_owned())
}

/// Case-insensitive wrapper path/command collisions against a registry:
/// duplicate paths, commands vs commands, commands vs instance names.
pub fn check_wrapper_collisions(
    new_path: &WrapperPath,
    new_command: &crate::ids::InstanceName,
    registry: &crate::registry::Registry,
) -> Result<()> {
    let new_path_norm = new_path.to_string().to_lowercase();
    let new_cmd_norm = new_command.normalized();
    for inst in registry.instances() {
        if let Some(wrapper) = &inst.wrapper {
            if wrapper.path.to_string().to_lowercase() == new_path_norm {
                return Err(CoreError::Validation {
                    field: "wrapper.path".to_owned(),
                    reason: format!(
                        "wrapper path `{}` collides case-insensitively with instance '{}'",
                        new_path, inst.name
                    ),
                });
            }
            if wrapper.command_name.normalized() == new_cmd_norm {
                return Err(CoreError::NameCollision {
                    kind: "WrapperCommand".to_owned(),
                    name: new_command.to_string(),
                    reason: format!(
                        "wrapper command case-fold collision with wrapper of '{}'",
                        inst.name
                    ),
                });
            }
        }
        if inst.name.normalized() == new_cmd_norm {
            return Err(CoreError::NameCollision {
                kind: "WrapperCommand/InstanceName".to_owned(),
                name: new_command.to_string(),
                reason: format!(
                    "wrapper command `{}` collides case-insensitively with instance '{}'",
                    new_command, inst.name
                ),
            });
        }
    }
    Ok(())
}

/// Whether `dir` holds a file matching `name` case-insensitively, with
/// Windows extension folding (`.exe`, `.cmd`, `.bat`, `.ps1`).
pub fn exists_case_insensitive(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let needle = name.to_lowercase();
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(fname) = file_name.to_str() else {
            continue;
        };
        let lower = fname.to_lowercase();
        if lower == needle {
            return Some(entry.path());
        }
        for ext in [".exe", ".cmd", ".bat", ".ps1"] {
            if lower == format!("{needle}{ext}") {
                return Some(entry.path());
            }
        }
    }
    None
}

/// Executable collision on `PATH` for `command_name` (case-insensitive),
/// skipping `own_wrapper_dir`; returns the colliding entry.
pub fn check_executable_collision_on_path(
    command_name: &str,
    own_wrapper_dir: Option<&Path>,
) -> Option<PathBuf> {
    let path_var = std::env::var("PATH").ok()?;
    let separator = if cfg!(windows) { ';' } else { ':' };
    let needle = command_name.to_lowercase();
    for dir in path_var.split(separator) {
        if dir.is_empty() {
            continue;
        }
        let dir_path = Path::new(dir);
        // Skip our own wrapper dir to avoid self-collision
        if let Some(own) = own_wrapper_dir
            && dir_path == own
        {
            continue;
        }
        if let Some(found) = exists_case_insensitive(dir_path, &needle) {
            return Some(found);
        }
    }
    None
}

/// Resolve the wrapper destination: legal name, no unowned overwrite,
/// case-fold collisions checked against the dir, registry, and PATH.
pub fn resolve_wrapper_destination(
    bin_dir: &Path,
    command_name: &crate::ids::InstanceName,
    registry: &crate::registry::Registry,
) -> Result<WrapperPath> {
    let candidate = bin_dir.join(command_name.as_str());
    let wrapper_path =
        WrapperPath::new(&candidate.to_string_lossy()).map_err(|e| CoreError::Validation {
            field: "wrapper.path".to_owned(),
            reason: format!("invalid wrapper path {}: {e}", candidate.display()),
        })?;

    if std::fs::symlink_metadata(&candidate).is_ok() {
        match detect_wrapper_kind(&candidate) {
            WrapperKind::SuperaiOwned { .. } | WrapperKind::Missing => {}
            WrapperKind::Foreign { reason } | WrapperKind::Opaque { reason } => {
                return Err(CoreError::ForeignOwnership {
                    path: candidate.clone(),
                    owner: format!("existing file at {}: {reason}", candidate.display()),
                });
            }
        }
    }
    if let Some(colliding) = exists_case_insensitive(bin_dir, command_name.as_str())
        && colliding != candidate
    {
        return Err(CoreError::NameCollision {
            kind: "WrapperPath".to_owned(),
            name: command_name.to_string(),
            reason: format!(
                "case-insensitive filesystem collision: {} collides with {}",
                candidate.display(),
                colliding.display()
            ),
        });
    }
    check_wrapper_collisions(&wrapper_path, command_name, registry)?;
    if let Some(colliding) =
        check_executable_collision_on_path(command_name.as_str(), Some(bin_dir))
    {
        // The command resolution would be ambiguous, so this is a hard error.
        return Err(CoreError::Validation {
            field: "wrapper.command_name".to_owned(),
            reason: format!(
                "command `{}` collides with executable on PATH at {}",
                command_name,
                colliding.display()
            ),
        });
    }
    Ok(wrapper_path)
}

fn wrapper_content(path: &Path) -> Result<String> {
    let bytes =
        read_up_to(path, MAX_WRAPPER_BYTES as u64 + 1).map_err(|e| CoreError::Verification {
            path: path.to_path_buf(),
            kind: "read".to_owned(),
            reason: format!("cannot read wrapper at {}: {e}", path.display()),
        })?;
    if bytes.len() > MAX_WRAPPER_BYTES {
        return Err(CoreError::Verification {
            path: path.to_path_buf(),
            kind: "parse".to_owned(),
            reason: "wrapper does not match generated grammar (opaque)".to_owned(),
        });
    }
    String::from_utf8(bytes).map_err(|e| CoreError::Verification {
        path: path.to_path_buf(),
        kind: "read".to_owned(),
        reason: format!("cannot read wrapper at {}: {e}", path.display()),
    })
}

/// Verify a wrapper against the expected instance/plan: bounded parse,
/// marker, digest, env/unsets, exec target, `"$@"`, exact content.
pub fn verify_wrapper(path: &Path, instance: &Instance, plan: &WrapperPlan) -> Result<()> {
    let content = wrapper_content(path)?;
    let parsed = parse_wrapper_content(&content).ok_or_else(|| CoreError::Verification {
        path: path.to_path_buf(),
        kind: "parse".to_owned(),
        reason: "wrapper does not match generated grammar (opaque)".to_owned(),
    })?;
    if parsed.marker.is_none() || !content.contains("superai wrapper") {
        return Err(CoreError::Verification {
            path: path.to_path_buf(),
            kind: "marker".to_owned(),
            reason: "wrapper missing superai marker".to_owned(),
        });
    }
    let (expected_content, expected_digest) = generate_shell_wrapper(instance, plan)?;
    let actual_digest = parsed
        .digest
        .clone()
        .unwrap_or_else(|| content_digest(&content));
    if actual_digest != expected_digest {
        return Err(CoreError::Verification {
            path: path.to_path_buf(),
            kind: "digest".to_owned(),
            reason: format!("digest mismatch: expected {expected_digest}, actual {actual_digest}"),
        });
    }
    for (key, expected_value) in &plan.env_vars {
        let found = parsed.env_vars.iter().find(|(k, _)| k == key);
        match found {
            Some((_, actual_value)) if actual_value == expected_value => {}
            Some((_, actual_value)) => {
                return Err(CoreError::Verification {
                    path: path.to_path_buf(),
                    kind: "env".to_owned(),
                    reason: format!(
                        "env {key} mismatch: expected `{expected_value}`, actual `{actual_value}`"
                    ),
                });
            }
            None => {
                return Err(CoreError::Verification {
                    path: path.to_path_buf(),
                    kind: "env".to_owned(),
                    reason: format!("missing env {key} in wrapper"),
                });
            }
        }
    }
    // Verify the wrapper unsets every variable the plan declares (WRP-02:
    // no inherited credential leaks into the isolated profile).
    for key in &plan.env_unset {
        if !parsed.env_unset.iter().any(|k| k == key) {
            return Err(CoreError::Verification {
                path: path.to_path_buf(),
                kind: "env".to_owned(),
                reason: format!("wrapper must unset `{key}`"),
            });
        }
    }
    // Verify exec target is the plan's executable (explicit reference,
    // instance-pinned binary, or the harness default; WRP-01 precedence).
    let expected_binary = plan_executable(instance, plan);
    if let Some(actual_target) = parsed.exec_target.as_deref() {
        if actual_target != expected_binary {
            // Allow absolute path that ends with binary name (e.g. /usr/local/bin/claude)
            if !actual_target.ends_with(&expected_binary) {
                return Err(CoreError::Verification {
                    path: path.to_path_buf(),
                    kind: "exec".to_owned(),
                    reason: format!(
                        "exec target mismatch: expected `{expected_binary}`, actual `{actual_target}`"
                    ),
                });
            }
        }
    } else {
        return Err(CoreError::Verification {
            path: path.to_path_buf(),
            kind: "exec".to_owned(),
            reason: "missing exec target".to_owned(),
        });
    }
    if !parsed.forwards_args {
        return Err(CoreError::Verification {
            path: path.to_path_buf(),
            kind: "args".to_owned(),
            reason: "wrapper must forward \"$@\"".to_owned(),
        });
    }
    // Verify content matches expected exactly except digest already checked
    if content != expected_content {
        return Err(CoreError::Verification {
            path: path.to_path_buf(),
            kind: "content".to_owned(),
            reason: "wrapper content drift from expected generation".to_owned(),
        });
    }
    Ok(())
}

// WRP-04, bounded diagnostic probe + runtime isolation evidence. Test-only
// until layer 4 consumes them.

/// Outcome of a bounded, no-auth diagnostic launch of a wrapper (WRP-04).
/// Unix-only: the sole caller execs a `#!/bin/sh` wrapper.
#[cfg(all(test, unix))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticProbe {
    /// Whether the probe exited zero within the bound.
    exit_ok: bool,
    /// Captured stdout, secret-shaped values redacted, bounded.
    stdout_redacted: String,
    /// Captured stderr, secret-shaped values redacted, bounded.
    stderr_redacted: String,
}

/// Redact secret-shaped tokens (`sk-…` and friends) from probe output.
#[cfg(all(test, unix))]
fn redact_probe_output(text: &str) -> String {
    let mut out = text.to_owned();
    for prefix in ["sk-", "ghp_", "xoxb-"] {
        let mut redacted = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some((head, tail)) = rest.split_once(prefix) {
            redacted.push_str(head);
            redacted.push_str(prefix);
            redacted.push_str("[REDACTED]");
            let body_end = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(tail.len());
            rest = tail.get(body_end..).unwrap_or("");
        }
        redacted.push_str(rest);
        out = redacted;
    }
    // Bound the surfaced output.
    let mut bounded = String::new();
    for (i, line) in out.lines().take(32).enumerate() {
        if i > 0 {
            bounded.push('\n');
        }
        bounded.push_str(line);
    }
    bounded
}

/// Bounded no-auth diagnostic launch of the wrapper (WRP-04): clean env,
/// hard timeout, output cap; credentials never passed, output redacted.
#[cfg(all(test, unix))]
fn diagnostic_probe(
    path: &Path,
    probe_arg: &str,
    timeout: std::time::Duration,
) -> Result<DiagnosticProbe> {
    let opts = crate::process::ExecuteOpts {
        timeout: Some(timeout),
        clear_env: true,
        output_limit: Some(64 * 1024),
        redact: true,
        ..crate::process::ExecuteOpts::default()
    };
    let args = vec![probe_arg.to_owned()];
    let output = crate::process::run_command(&path.display().to_string(), &args, &opts)?;
    Ok(DiagnosticProbe {
        exit_ok: output.success,
        stdout_redacted: redact_probe_output(&output.stdout),
        stderr_redacted: redact_probe_output(&output.stderr),
    })
}

/// Runtime verdict on an isolation claim (WRP-04): Full only when split
/// surfaces are observable and no shared state remains joined.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IsolationVerdict {
    /// Split surfaces verified and no shared state declared.
    Full,
    /// Surfaces split but shared state remains (the honest constrained
    /// channel), or the claim could not be verified at runtime.
    Constrained,
}

#[cfg(test)]
impl std::fmt::Display for IsolationVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Full => "full",
            Self::Constrained => "constrained",
        };
        f.write_str(s)
    }
}

/// Evidence gathered for one isolation claim (WRP-04).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct IsolationEvidence {
    /// Isolation class the instance record claims.
    claimed: crate::state::Isolation,
    /// Verified verdict.
    verdict: IsolationVerdict,
    /// Split surfaces verified against the generated invocation (each line
    /// names the surface, e.g. `env CLAUDE_CONFIG_DIR=/x/.claude-work`).
    verified_surfaces: Vec<String>,
    /// Shared state the plan honestly declares as still joined.
    shared_state: Vec<String>,
}

/// Collect isolation evidence (WRP-04): verify declared split surfaces
/// in the generated wrapper; shared state downgrades to Constrained.
#[cfg(test)]
fn isolation_evidence(instance: &Instance, plan: &WrapperPlan) -> IsolationEvidence {
    // A plan whose keys cannot generate degrades like an unparseable
    // wrapper: nothing verifies, so the verdict is honestly Constrained.
    let generated = generate_shell_wrapper(instance, plan).ok();
    let parsed = generated
        .as_ref()
        .and_then(|(content, _)| parse_wrapper_content(content));
    let mut verified: Vec<String> = Vec::new();
    for (key, value) in &plan.env_vars {
        let present = parsed
            .as_ref()
            .is_some_and(|p| p.env_vars.iter().any(|(k, v)| k == key && v == value));
        if present {
            verified.push(format!("env {key}={value}"));
        }
    }
    for key in &plan.env_unset {
        let present = parsed
            .as_ref()
            .is_some_and(|p| p.env_unset.iter().any(|k| k == key));
        if present {
            verified.push(format!("unset {key}"));
        }
    }
    for arg in &plan.args {
        if generated
            .as_ref()
            .is_some_and(|(content, _)| content.contains(arg))
        {
            verified.push(format!("arg {arg}"));
        }
    }
    let shared = plan.shared_state_warnings.clone();
    let verdict = if verified.is_empty() || !shared.is_empty() {
        IsolationVerdict::Constrained
    } else {
        IsolationVerdict::Full
    };
    IsolationEvidence {
        claimed: instance.isolation,
        verdict,
        verified_surfaces: verified,
        shared_state: shared,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::Adapter as _;
    use crate::ids::{InstanceId, InstanceName};
    use crate::paths::AbsolutePath;
    use crate::state::{InstanceOrigin, Isolation, Ownership};

    fn sample_instance_with_root(root: &str) -> Instance {
        Instance {
            id: InstanceId::new("test-id-1").unwrap(),
            name: InstanceName::new("work").unwrap(),
            harness: HarnessId::new("claude-code").unwrap(),
            config_root: AbsolutePath::new(root).unwrap(),
            binary: None,
            wrapper: None,
            isolation: Isolation::RelocatedRoot,
            origin: InstanceOrigin::Created,
            ownership: Ownership::SuperaiCreated,
            template: None,
            created_at: "2026-08-26T00:00:00Z".to_owned(),
            adapter_revision: "0.1.0".to_owned(),
        }
    }

    #[test]
    fn generates_deterministic_sh_wrapper() {
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content1, digest1) = generate_shell_wrapper(&inst, &plan).unwrap();
        let (content2, digest2) = generate_shell_wrapper(&inst, &plan).unwrap();
        assert_eq!(content1, content2);
        assert_eq!(digest1, digest2);
        assert!(content1.starts_with("#!/bin/sh\n"));
        assert!(content1.contains("superai wrapper"));
        assert!(content1.contains("CLAUDE_CONFIG_DIR"));
        assert!(content1.contains("exec"));
        assert!(content1.contains("\"$@\""));
        assert!(content1.contains(&digest1));
        assert!(!content1.contains("sk-"));
        assert!(content1.contains("work"));
        assert!(content1.contains("test-id-1"));
    }

    #[test]
    fn quotes_special_paths_safely() {
        let root = crate::test_util::tmp_abs_str("my work with $dollar");
        let inst = sample_instance_with_root(&root);
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content, _) = generate_shell_wrapper(&inst, &plan).unwrap();
        assert!(content.contains(&format!("'{root}'")));
        assert!(!content.contains(&format!("export CLAUDE_CONFIG_DIR={root}")));
    }

    #[test]
    fn writes_wrapper_atomically_and_executable() {
        let dir = crate::test_util::temp_dir_unique("wrapper");
        std::fs::create_dir_all(&dir).unwrap();
        let wrapper_path_str = dir.join("work-wrapper").to_string_lossy().into_owned();
        let wrapper_path = WrapperPath::new(&wrapper_path_str).unwrap();
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content, digest) = generate_shell_wrapper(&inst, &plan).unwrap();
        let written_digest = write_wrapper(&wrapper_path, &content).unwrap();
        assert_eq!(written_digest, digest);
        let read_back = std::fs::read_to_string(wrapper_path.as_path()).unwrap();
        assert_eq!(read_back, content);
        assert!(is_owned_wrapper(wrapper_path.as_path(), Some(&digest)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(wrapper_path.as_path())
                .unwrap()
                .permissions()
                .mode();
            assert!(mode & 0o111 != 0, "wrapper must be executable");
        }
        std::fs::remove_file(wrapper_path.as_path()).unwrap_or(());
    }

    #[test]
    fn never_embeds_secret() {
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content, _) = generate_shell_wrapper(&inst, &plan).unwrap();
        let secret = "super-secret-sentinel-xyz";
        assert!(!content.contains(secret));
        assert!(!content.contains("sk-"));
        let json = serde_json::to_string(&content).unwrap();
        assert!(!json.contains(secret));
    }

    #[test]
    fn env_var_mapping_is_correct() {
        let h = HarnessId::new("claude-code").unwrap();
        assert_eq!(env_var_for_harness(&h), "CLAUDE_CONFIG_DIR");
        let h2 = HarnessId::new("codex-cli").unwrap();
        assert_eq!(env_var_for_harness(&h2), "CODEX_HOME");
        let h3 = HarnessId::new("opencode").unwrap();
        assert_eq!(env_var_for_harness(&h3), "XDG_CONFIG_HOME");
        let generic = HarnessId::new("my-harness").unwrap();
        assert_eq!(env_var_for_harness(&generic), "MY_HARNESS_CONFIG_DIR");
    }

    #[test]
    fn wrapper_dtype_detection_and_collision_and_digest() {
        let dir = crate::test_util::temp_dir_unique("wrapper");
        std::fs::create_dir_all(&dir).unwrap();
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work-x"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content, digest) = generate_shell_wrapper(&inst, &plan).unwrap();
        let wrapper_path_str = dir.join("detect-wrapper").to_string_lossy().into_owned();
        let wrapper_path = WrapperPath::new(&wrapper_path_str).unwrap();
        let _ = write_wrapper(&wrapper_path, &content).unwrap();
        match detect_wrapper_kind(wrapper_path.as_path()) {
            WrapperKind::SuperaiOwned { digest: d, .. } => assert_eq!(d, digest),
            other => panic!("expected SuperaiOwned, got {other:?}"),
        }
        let parsed = parse_wrapper_content(&content).expect("parse must succeed");
        assert_eq!(parsed.shebang, "#!/bin/sh");
        assert!(parsed.marker.is_some());
        assert!(
            parsed
                .env_vars
                .iter()
                .any(|(k, _)| k == "CLAUDE_CONFIG_DIR")
        );
        assert!(parsed.forwards_args);
        assert_eq!(parsed.digest.as_deref(), Some(digest.as_str()));
        verify_wrapper(wrapper_path.as_path(), &inst, &plan).unwrap();
        let d2 = content_digest(&content);
        assert!(!d2.is_empty());
        assert_eq!(wrapper_digest_for_content(&content), digest);
        assert_ne!(d2, digest);
        // Foreign detection: a user wrapper with same env but no marker
        let foreign_path = dir.join("foreign-wrapper");
        std::fs::write(
            &foreign_path,
            format!(
                "#!/bin/sh\nexport CLAUDE_CONFIG_DIR='{}'\nexec claude \"$@\"\n",
                crate::test_util::tmp_abs_str(".claude-other")
            ),
        )
        .unwrap();
        match detect_wrapper_kind(&foreign_path) {
            WrapperKind::Foreign { .. } => {}
            other => panic!("expected Foreign for user wrapper, got {other:?}"),
        }
        // Opaque: control flow makes it opaque
        let opaque_path = dir.join("opaque-wrapper");
        std::fs::write(
            &opaque_path,
            "#!/bin/sh\nif true; then\n  exec claude\nfi\n",
        )
        .unwrap();
        match detect_wrapper_kind(&opaque_path) {
            WrapperKind::Opaque { .. } => {}
            other => panic!("expected Opaque, got {other:?}"),
        }
        std::fs::remove_file(wrapper_path.as_path()).unwrap_or(());
        std::fs::remove_file(&foreign_path).unwrap_or(());
        std::fs::remove_file(&opaque_path).unwrap_or(());
    }

    #[test]
    fn wrapper_collision_case_insensitive_and_path() {
        use crate::registry::Registry;
        let mut reg = Registry::default();
        let bin = crate::test_util::tmp_abs("bin");
        let inst = Instance {
            id: InstanceId::new("id-coll-1").unwrap(),
            name: InstanceName::new("work").unwrap(),
            harness: HarnessId::new("claude-code").unwrap(),
            config_root: AbsolutePath::from_path(&crate::test_util::tmp_abs(".claude-work-coll"))
                .unwrap(),
            binary: None,
            wrapper: Some(crate::instance::WrapperRef {
                path: WrapperPath::from_path(&bin.join("work")).unwrap(),
                command_name: InstanceName::new("work").unwrap(),
                generator_version: "0.1.0".to_owned(),
                content_digest: "abc".to_owned(),
            }),
            isolation: Isolation::RelocatedRoot,
            origin: InstanceOrigin::Created,
            ownership: Ownership::SuperaiCreated,
            template: None,
            created_at: "2026-08-26T00:00:00Z".to_owned(),
            adapter_revision: "0.1.0".to_owned(),
        };
        reg.insert(inst).unwrap();
        let new_path = WrapperPath::from_path(&bin.join("WORK")).unwrap();
        let cmd = InstanceName::new("WORK").unwrap();
        let err = check_wrapper_collisions(&new_path, &cmd, &reg).unwrap_err();
        match err {
            CoreError::Validation { .. } | CoreError::NameCollision { .. } => {}
            other => panic!("expected collision error, got {other:?}"),
        }
        let tmp = crate::test_util::temp_dir_unique("wrapper");
        std::fs::create_dir_all(&tmp).unwrap();
        let existing = tmp.join("MyTool");
        std::fs::write(&existing, "#!/bin/sh\necho hi\n").unwrap();
        let found = exists_case_insensitive(&tmp, "mytool");
        assert!(found.is_some(), "must find case-insensitive match");
        assert!(exists_case_insensitive(&tmp, "other").is_none());
        std::fs::remove_file(&existing).unwrap_or(());
    }

    #[test]
    fn wrapper_special_chars_quoted_and_verified() {
        let dir = crate::test_util::temp_dir_unique("wrapper");
        std::fs::create_dir_all(&dir).unwrap();
        // Path with spaces, quotes, Unicode, dollar and percent
        let tricky = crate::test_util::tmp_abs_str("my work with 'quote' $dollar %percent üñî");
        let Some((tricky_prefix, _)) = tricky.split_once('\'') else {
            panic!("fixture contains a quote");
        };
        let inst = sample_instance_with_root(&tricky);
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content, _) = generate_shell_wrapper(&inst, &plan).unwrap();
        assert!(content.contains(&format!("'{tricky_prefix}")));
        assert!(content.contains("$dollar"));
        let wrapper_path_str = dir.join("special-wrapper").to_string_lossy().into_owned();
        let wrapper_path = WrapperPath::new(&wrapper_path_str).unwrap();
        write_wrapper(&wrapper_path, &content).unwrap();
        verify_wrapper(wrapper_path.as_path(), &inst, &plan).unwrap();
        assert!(!content.contains("super-secret"));
        std::fs::remove_file(wrapper_path.as_path()).unwrap_or(());
    }

    /// WRP-02: env UNSET support in the POSIX wrapper; an inherited global
    /// credential must not leak into an isolated profile.
    #[test]
    fn posix_wrapper_unsets_declared_env() {
        let tmp_root = crate::test_util::tmp_abs_str(".claude-work");
        let inst = sample_instance_with_root(&tmp_root);
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), tmp_root));
        plan.env_unset.push("ANTHROPIC_API_KEY".to_owned());
        let (content, digest) = generate_shell_wrapper(&inst, &plan).unwrap();
        assert!(
            content.contains("\nunset ANTHROPIC_API_KEY\n"),
            "wrapper must unset declared vars: {content}"
        );
        let parsed = parse_wrapper_content(&content).expect("grammar parses with unset lines");
        assert_eq!(parsed.env_unset, vec!["ANTHROPIC_API_KEY".to_owned()]);
        assert_eq!(parsed.digest.as_deref(), Some(digest.as_str()));
        let dir = crate::test_util::temp_dir_unique("wrapper-unset");
        std::fs::create_dir_all(&dir).unwrap();
        let path = WrapperPath::new(&dir.join("work").to_string_lossy()).unwrap();
        write_wrapper(&path, &content).unwrap();
        verify_wrapper(path.as_path(), &inst, &plan).unwrap();
        let mut stripped_plan = plan.clone();
        stripped_plan.env_unset.clear();
        let (stripped_content, _) = generate_shell_wrapper(&inst, &stripped_plan).unwrap();
        std::fs::write(path.as_path(), &stripped_content).unwrap();
        match verify_wrapper(path.as_path(), &inst, &plan) {
            Err(e) => assert!(e.to_string().contains("unset"), "{e}"),
            Ok(()) => panic!("missing unset must fail verification"),
        }
    }

    /// Env keys (set or unset) reach every dialect unquoted; a
    /// non-identifier key is refused by all three generators.
    #[test]
    fn generators_refuse_non_identifier_env_keys_in_every_dialect() {
        for hostile in [
            "X; rm -rf",
            "A$(cmd)",
            "1LEADS_WITH_DIGIT",
            "HAS-DASH",
            "SP ACE",
        ] {
            let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str("wrapper-keys"));
            let mut set_plan = WrapperPlan::new("test");
            set_plan
                .env_vars
                .push((hostile.to_owned(), "value".to_owned()));
            for err in [
                generate_shell_wrapper(&inst, &set_plan).unwrap_err(),
                generate_powershell_wrapper(&inst, &set_plan).unwrap_err(),
                generate_cmd_wrapper(&inst, &set_plan).unwrap_err(),
            ] {
                assert!(err.to_string().contains("identifier"), "{hostile}: {err}");
            }
            let mut unset_plan = WrapperPlan::new("test");
            unset_plan.env_unset.push(hostile.to_owned());
            let err = generate_shell_wrapper(&inst, &unset_plan).unwrap_err();
            assert!(err.to_string().contains("identifier"), "{hostile}: {err}");
        }
    }

    /// Values embed with per-dialect escaping: POSIX single quotes,
    /// PowerShell quote doubling, cmd percent doubling; cmd refuses `"`.
    #[test]
    fn env_values_are_escaped_per_dialect() {
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str("wrapper-values"));
        let tricky = "it's 100% \"quoted\"";
        let mut plan = WrapperPlan::new("test");
        plan.env_vars.push(("NOTE".to_owned(), tricky.to_owned()));

        let (sh, _) = generate_shell_wrapper(&inst, &plan).unwrap();
        assert!(
            sh.contains(&format!("export NOTE={}", shell_quote(tricky))),
            "shell line must carry the safely quoted value: {sh}"
        );
        assert!(!sh.contains("export NOTE=it's"), "raw value leaked: {sh}");

        let (ps, _) = generate_powershell_wrapper(&inst, &plan).unwrap();
        assert!(
            ps.contains(&format!("$env:NOTE = {}", powershell_quote(tricky))),
            "powershell line must double the quote: {ps}"
        );

        let err = generate_cmd_wrapper(&inst, &plan).unwrap_err();
        assert!(err.to_string().contains("double quote"), "{err}");
        let mut pct_plan = WrapperPlan::new("test");
        pct_plan
            .env_vars
            .push(("NOTE".to_owned(), "100% done".to_owned()));
        let (cmd, _) = generate_cmd_wrapper(&inst, &pct_plan).unwrap();
        assert!(
            cmd.contains("set \"NOTE=100%% done\""),
            "cmd percent escaped: {cmd}"
        );
    }

    /// PowerShell and cmd launchers keep the same marker/digest discipline,
    /// quote per dialect, unset env, forward args, and never embed a secret.
    #[test]
    fn powershell_and_cmd_golden_launchers() {
        let tmp_root = crate::test_util::tmp_abs_str("my claude work");
        let inst = sample_instance_with_root(&tmp_root);
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), tmp_root.clone()));
        plan.env_unset.push("ANTHROPIC_API_KEY".to_owned());
        plan.args.push("--settings".to_owned());

        let (ps1, ps1_digest) = generate_powershell_wrapper(&inst, &plan).unwrap();
        let (ps1_again, ps1_digest2) = generate_powershell_wrapper(&inst, &plan).unwrap();
        assert_eq!(ps1, ps1_again, "deterministic");
        assert_eq!(ps1_digest, ps1_digest2);
        assert!(ps1.contains("superai wrapper"), "marker present");
        assert!(ps1.contains(&ps1_digest), "digest embedded");
        assert!(ps1.contains("Set-StrictMode -Version Latest"));
        assert!(
            ps1.contains(&format!("$env:CLAUDE_CONFIG_DIR = '{tmp_root}'")),
            "single-quoted env: {ps1}"
        );
        assert!(
            ps1.contains("Remove-Item Env:\\ANTHROPIC_API_KEY -ErrorAction SilentlyContinue"),
            "env unset: {ps1}"
        );
        assert!(
            ps1.contains("& 'claude' '--settings' @args"),
            "invoke: {ps1}"
        );
        assert!(ps1.contains("exit $LASTEXITCODE"));
        assert!(!ps1.contains("sk-"));

        let (cmd, cmd_digest) = generate_cmd_wrapper(&inst, &plan).unwrap();
        let (cmd_again, cmd_digest2) = generate_cmd_wrapper(&inst, &plan).unwrap();
        assert_eq!(cmd, cmd_again);
        assert_eq!(cmd_digest, cmd_digest2);
        assert!(cmd.starts_with("@echo off"));
        assert!(cmd.contains("superai wrapper"));
        assert!(cmd.contains(&cmd_digest));
        assert!(
            cmd.contains(&format!("set \"CLAUDE_CONFIG_DIR={tmp_root}\"")),
            "env set: {cmd}"
        );
        assert!(cmd.contains("set \"ANTHROPIC_API_KEY=\""), "unset: {cmd}");
        assert!(cmd.contains("%*"), "forwards %*");
        // Every remaining % must be an escaped %% or the %* forward; a lone
        // % would be read as a variable reference by cmd.exe.
        let percent_free = cmd.replace("%%", "").replace("%*", "");
        assert!(!percent_free.contains('%'), "lone % in cmd: {cmd}");
        assert!(!cmd.contains("sk-"));

        // An apostrophe is doubled in PowerShell single quotes.
        let tricky = crate::test_util::tmp_abs_str("it's here");
        let Some((tricky_prefix, _)) = tricky.split_once('\'') else {
            panic!("fixture contains a quote");
        };
        let inst2 = sample_instance_with_root(&tricky);
        let mut plan2 = WrapperPlan::new("test");
        plan2
            .env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), tricky.clone()));
        let (ps2, _) = generate_powershell_wrapper(&inst2, &plan2).unwrap();
        assert!(
            ps2.contains(&format!("'{tricky_prefix}''s here")),
            "PS quote doubling: {ps2}"
        );
    }

    /// A cmd env value carrying a double quote is refused: cmd.exe does
    /// not escape it inside `set "VAR=..."`, so it would chain commands.
    #[test]
    fn cmd_wrapper_rejects_quotes_and_escapes_percent() {
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let hostile = "a\" & del /q C:\\ & rem 100%";
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), hostile.to_owned()));
        let err = generate_cmd_wrapper(&inst, &plan).unwrap_err();
        assert!(err.to_string().contains("double quote"), "{err}");
        let mut pct_plan = WrapperPlan::new("test");
        pct_plan
            .env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), "100% done".to_owned()));
        let (cmd, _) = generate_cmd_wrapper(&inst, &pct_plan).unwrap();
        assert!(
            cmd.contains("set \"CLAUDE_CONFIG_DIR=100%% done\""),
            "percent must be escaped in place: {cmd}"
        );
    }

    #[test]
    fn cmd_wrapper_uses_rem_marker_and_rejects_injection_chars() {
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars.push(("NOTE".to_owned(), "ok".to_owned()));
        let (cmd, _) = generate_cmd_wrapper(&inst, &plan).unwrap();
        let mut lines = cmd.lines();
        assert_eq!(lines.next(), Some("@echo off"));
        let second = lines.next().unwrap_or_default();
        assert!(
            second.starts_with("rem superai wrapper"),
            "cmd marker line must be a rem comment: {second}"
        );
        for bad in ["a\nb", "a\rb", "a\0b", "a\"b"] {
            let mut bad_plan = WrapperPlan::new("test");
            bad_plan.env_vars.push(("NOTE".to_owned(), bad.to_owned()));
            assert!(
                generate_cmd_wrapper(&inst, &bad_plan).is_err(),
                "cmd env value {bad:?} must be refused"
            );
            let mut bad_args = WrapperPlan::new("test");
            bad_args.args.push(bad.to_owned());
            assert!(
                generate_cmd_wrapper(&inst, &bad_args).is_err(),
                "cmd arg {bad:?} must be refused"
            );
            assert!(
                generate_cmd_wrapper_with_version(&inst, &plan, bad).is_err(),
                "cmd generator version {bad:?} must be refused"
            );
        }
        for bad in ["a\nb", "a\rb", "a\0b"] {
            let mut bad_plan = WrapperPlan::new("test");
            bad_plan.env_vars.push(("NOTE".to_owned(), bad.to_owned()));
            assert!(generate_shell_wrapper(&inst, &bad_plan).is_err(), "{bad:?}");
            assert!(
                generate_powershell_wrapper(&inst, &bad_plan).is_err(),
                "{bad:?}"
            );
            assert!(
                generate_shell_wrapper_with_version(&inst, &plan, bad).is_err(),
                "{bad:?}"
            );
        }
        let mut bad_exe = plan.clone();
        bad_exe.executable = Some("bad\nname".to_owned());
        drop(generate_shell_wrapper(&inst, &bad_exe).unwrap_err());
        let mut quote_exe = plan.clone();
        quote_exe.executable = Some("bad\"name".to_owned());
        drop(generate_cmd_wrapper(&inst, &quote_exe).unwrap_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_wrapper_refuses_dangling_symlink() {
        let dir = crate::test_util::temp_dir_unique("wrapper-dangling");
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing-target");
        let target = dir.join("work");
        std::os::unix::fs::symlink(&missing, &target).unwrap();
        let wrapper_path = WrapperPath::new(&target.to_string_lossy()).unwrap();
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content, _) = generate_shell_wrapper(&inst, &plan).unwrap();
        let err = write_wrapper(&wrapper_path, &content).unwrap_err();
        assert!(
            matches!(&err, CoreError::ForeignOwnership { path, .. } if *path == target),
            "{err:?}"
        );
        let meta = std::fs::symlink_metadata(&target).unwrap();
        assert!(meta.file_type().is_symlink(), "link must stay in place");
        assert_eq!(std::fs::read_link(&target).unwrap(), missing);
        assert!(!missing.exists(), "dangling target must not be created");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn write_wrapper_refuses_forged_marker_and_tampered_digest() {
        let dir = crate::test_util::temp_dir_unique("wrapper-forged-marker");
        std::fs::create_dir_all(&dir).unwrap();
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content, digest) = generate_shell_wrapper(&inst, &plan).unwrap();

        let forged = dir.join("forged");
        let forged_text = "#!/bin/sh\n# superai wrapper digest=deadbeef\nexec evil \"$@\"\n";
        std::fs::write(&forged, forged_text).unwrap();
        let forged_path = WrapperPath::new(&forged.to_string_lossy()).unwrap();
        let err = write_wrapper(&forged_path, &content).unwrap_err();
        assert!(
            matches!(err, CoreError::ForeignOwnership { .. }),
            "forged marker must be refused: {err:?}"
        );
        assert_eq!(std::fs::read_to_string(&forged).unwrap(), forged_text);

        let tampered_text = content.replacen("'claude'", "'eviltool'", 1);
        assert_ne!(tampered_text, content);
        let tampered = dir.join("tampered");
        std::fs::write(&tampered, &tampered_text).unwrap();
        assert!(!is_owned_wrapper(&tampered, Some(&digest)));
        assert!(!is_owned_wrapper(&tampered, None));
        match detect_wrapper_kind(&tampered) {
            WrapperKind::SuperaiOwned { .. } => panic!("tampered wrapper must not be owned"),
            WrapperKind::Foreign { .. } | WrapperKind::Opaque { .. } | WrapperKind::Missing => {}
        }
        let tampered_path = WrapperPath::new(&tampered.to_string_lossy()).unwrap();
        let err = write_wrapper(&tampered_path, &content).unwrap_err();
        assert!(
            matches!(err, CoreError::ForeignOwnership { .. }),
            "tampered wrapper must be refused: {err:?}"
        );
        assert!(!remove_owned_wrapper_verified(&tampered, Some(&digest)).unwrap());
        assert_eq!(std::fs::read_to_string(&tampered).unwrap(), tampered_text);
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn parse_wrapper_content_rejects_injected_lines() {
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars.push(("A".to_owned(), "x".to_owned()));
        let (content, _) = generate_shell_wrapper(&inst, &plan).unwrap();
        assert!(parse_wrapper_content(&content).is_some());
        assert!(
            parse_wrapper_content(&content.replace("set -eu", "set -eu; id")).is_none(),
            "set -eu; id must be refused"
        );
        assert!(
            parse_wrapper_content(&content.replacen(
                "export A='x'",
                "export A='x'; id; echo 'y'",
                1
            ))
            .is_none(),
            "export injection must be refused"
        );
        assert!(
            parse_wrapper_content(&content.replacen("export A='x'", "export A", 1)).is_none(),
            "export without a value must be refused"
        );
        assert_eq!(unquote_shell("'x'"), Some("x".to_owned()));
        assert!(unquote_shell("'x'; id; echo 'y'").is_none());
        assert!(unquote_shell("'x'; id").is_none());
    }

    #[test]
    fn ps1_and_cmd_wrappers_round_trip_ownership() {
        let dir = crate::test_util::temp_dir_unique("wrapper-ps-cmd-owned");
        std::fs::create_dir_all(&dir).unwrap();
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-work"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        plan.env_unset.push("ANTHROPIC_API_KEY".to_owned());
        plan.args.push("--settings".to_owned());

        let (ps1, ps_digest) = generate_powershell_wrapper(&inst, &plan).unwrap();
        let parsed_ps = parse_wrapper_content(&ps1).expect("ps1 grammar parses");
        assert_eq!(parsed_ps.digest.as_deref(), Some(ps_digest.as_str()));
        assert_eq!(parsed_ps.exec_target.as_deref(), Some("claude"));
        assert_eq!(parsed_ps.exec_args, ["--settings"]);
        assert!(parsed_ps.forwards_args);
        assert_eq!(parsed_ps.env_unset, ["ANTHROPIC_API_KEY"]);
        let ps_path = dir.join("work.ps1");
        std::fs::write(&ps_path, &ps1).unwrap();
        assert!(is_owned_wrapper(&ps_path, Some(&ps_digest)));
        match detect_wrapper_kind(&ps_path) {
            WrapperKind::SuperaiOwned { digest, .. } => assert_eq!(digest, ps_digest),
            other => panic!("ps1 must detect owned, got {other:?}"),
        }

        let (cmd, cmd_digest) = generate_cmd_wrapper(&inst, &plan).unwrap();
        let parsed_cmd = parse_wrapper_content(&cmd).expect("cmd grammar parses");
        assert_eq!(parsed_cmd.digest.as_deref(), Some(cmd_digest.as_str()));
        assert_eq!(parsed_cmd.exec_target.as_deref(), Some("claude"));
        assert_eq!(parsed_cmd.exec_args, ["--settings"]);
        assert!(parsed_cmd.forwards_args);
        assert_eq!(parsed_cmd.env_unset, ["ANTHROPIC_API_KEY"]);
        let cmd_path = dir.join("work.cmd");
        std::fs::write(&cmd_path, &cmd).unwrap();
        assert!(is_owned_wrapper(&cmd_path, Some(&cmd_digest)));
        match detect_wrapper_kind(&cmd_path) {
            WrapperKind::SuperaiOwned { digest, .. } => assert_eq!(digest, cmd_digest),
            other => panic!("cmd must detect owned, got {other:?}"),
        }
        assert!(remove_owned_wrapper_verified(&ps_path, Some(&ps_digest)).unwrap());
        assert!(!ps_path.exists());
        assert!(remove_owned_wrapper_verified(&cmd_path, Some(&cmd_digest)).unwrap());
        assert!(!cmd_path.exists());
        drop(std::fs::remove_dir_all(&dir));
    }

    /// WRP-08 defense in depth: `write_wrapper` REFUSES a foreign file instead    /// of backing it up and overwriting.
    #[test]
    fn write_wrapper_refuses_foreign_file() {
        let tmp_root = crate::test_util::tmp_abs_str(".claude-work");
        let dir = crate::test_util::temp_dir_unique("wrapper-refuse");
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("work");
        std::fs::write(
            &target,
            "#!/bin/sh\n# user's own launcher\nexec my-thing \"$@\"\n",
        )
        .unwrap();
        let before = std::fs::read(&target).unwrap();
        let wrapper_path = WrapperPath::new(&target.to_string_lossy()).unwrap();

        let inst = sample_instance_with_root(&tmp_root);
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), tmp_root));
        let (content, _) = generate_shell_wrapper(&inst, &plan).unwrap();

        match write_wrapper(&wrapper_path, &content) {
            Err(CoreError::ForeignOwnership { path, .. }) => {
                assert_eq!(path, target);
            }
            other => panic!("expected ForeignOwnership, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&target).unwrap(),
            before,
            "refused write must leave the foreign launcher byte-identical"
        );

        // Replacing a superai-OWNED wrapper stays allowed (repair path).
        std::fs::write(&target, &content).unwrap();
        let owned = write_wrapper(&wrapper_path, &content);
        assert!(owned.is_ok(), "owned replacement allowed: {owned:?}");
    }

    /// A wrapper directory other users can write to is refused before any
    /// backup or byte lands in it; one created for the launcher stays closed.
    #[cfg(unix)]
    #[test]
    fn write_wrapper_refuses_a_directory_others_can_write_to() {
        use std::os::unix::fs::PermissionsExt;
        crate::test_util::also_under_loose_umask(
            "wrapper::tests::write_wrapper_refuses_a_directory_others_can_write_to",
        );
        let dir = crate::test_util::temp_dir_unique("wrapper-world-writable");
        // macOS temp dirs sit behind a symlink.
        let dir = std::fs::canonicalize(&dir).unwrap();
        let target = dir.join("work");
        let wrapper_path = WrapperPath::new(&target.to_string_lossy()).unwrap();
        let inst = sample_instance_with_root(&crate::test_util::tmp_abs_str(".claude-open"));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), inst.config_root.to_string()));
        let (content, _) = generate_shell_wrapper(&inst, &plan).unwrap();
        let set_mode = |mode| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o777);
        let err = write_wrapper(&wrapper_path, &content).unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Config(superai_config::ConfigError::WorldWritableDir {
                    path,
                    mode: 0o777
                }) if *path == dir
            ),
            "{err:?}"
        );
        assert!(
            !target.exists(),
            "no wrapper may land in a directory others can write to"
        );

        set_mode(0o755);
        write_wrapper(&wrapper_path, &content).unwrap();
        assert!(is_owned_wrapper(&target, None));

        // A refused repair of the owned wrapper takes no backup either.
        set_mode(0o777);
        let refused = write_wrapper(&wrapper_path, &content);
        assert!(
            matches!(
                &refused,
                Err(CoreError::Config(
                    superai_config::ConfigError::WorldWritableDir { .. }
                ))
            ),
            "{refused:?}"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // A directory created for the launcher is closed to other users,
        // whatever the umask.
        set_mode(0o755);
        let new_dir = dir.join("new/bin");
        let new_path = WrapperPath::new(&new_dir.join("work").to_string_lossy()).unwrap();
        write_wrapper(&new_path, &content).unwrap();
        let mode = std::fs::metadata(&new_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o022, 0, "launcher directory mode {mode:o}");
    }

    /// WRP-08: ownership = parseable marker + digest; a forged comment
    /// containing the marker substrings is NOT owned.
    #[test]
    fn is_owned_wrapper_requires_parseable_marker_and_digest() {
        let tmp_root = crate::test_util::tmp_abs_str(".claude-work");
        let dir = crate::test_util::temp_dir_unique("wrapper-owned");
        std::fs::create_dir_all(&dir).unwrap();

        let inst = sample_instance_with_root(&tmp_root);
        let mut plan = WrapperPlan::new("test");
        plan.env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), tmp_root));
        let (content, digest) = generate_shell_wrapper(&inst, &plan).unwrap();
        let real = dir.join("real");
        std::fs::write(&real, &content).unwrap();
        assert!(is_owned_wrapper(&real, Some(&digest)));
        assert!(!is_owned_wrapper(&real, Some("deadbeef")));

        let big = dir.join("big");
        std::fs::write(&big, vec![b'#'; 33 * 1024]).unwrap();
        assert!(!is_owned_wrapper(&big, None));
        match detect_wrapper_kind(&big) {
            WrapperKind::Opaque { reason } => {
                assert!(reason.contains("too large (33792 bytes"), "{reason}");
            }
            other => panic!("expected Opaque, got {other:?}"),
        }

        // Forged: a body carrying the digest with no parseable superai
        // marker line must not count as ownership.
        let forged = dir.join("forged");
        std::fs::write(
            &forged,
            "#!/bin/sh\n# my own launcher, honest\nexec evil abc123 \"$@\"\n",
        )
        .unwrap();
        assert!(
            !is_owned_wrapper(&forged, Some("abc123")),
            "digest smuggled in the body must not count as ownership"
        );

        // A wrapper generated for a DIFFERENT plan carries a different marker
        // digest: not owned under this record's digest.
        let other = dir.join("other");
        let mut other_plan = WrapperPlan::new("test");
        other_plan.env_vars.push((
            "CLAUDE_CONFIG_DIR".to_owned(),
            crate::test_util::tmp_abs_str(".claude-other"),
        ));
        let (other_content, other_digest) = generate_shell_wrapper(&inst, &other_plan).unwrap();
        assert_ne!(other_digest, digest);
        std::fs::write(&other, other_content).unwrap();
        assert!(!is_owned_wrapper(&other, Some(&digest)));
    }

    /// WRP-04: a bounded no-auth launch runs the WRAPPER (its own env
    /// installs) and proves the trees stay unchanged; unix-only (os error 193).
    #[cfg(unix)]
    #[test]
    fn diagnostic_probe_launches_wrapper_bounded_and_clean() {
        let dir = crate::test_util::temp_dir_unique("wrapper-probe");
        std::fs::create_dir_all(&dir).unwrap();
        // Fake harness binary: records its env + args, prints a line, exits 0.
        let fake_bin = dir.join("fake-harness");
        std::fs::write(
            &fake_bin,
            "#!/bin/sh\nprintf 'cfg=%s arg=%s\\n' \"$CLAUDE_CONFIG_DIR\" \"$1\"\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let inst_root = dir.join(".claude-work");
        std::fs::create_dir_all(&inst_root).unwrap();
        std::fs::write(inst_root.join("settings.json"), r#"{"model":"x"}"#).unwrap();
        let mut inst = sample_instance_with_root(&inst_root.to_string_lossy());
        inst.binary = Some(crate::paths::ExecutableRef::Absolute(
            AbsolutePath::from_path(&fake_bin).unwrap(),
        ));
        let mut plan = WrapperPlan::new("test");
        plan.env_vars.push((
            "CLAUDE_CONFIG_DIR".to_owned(),
            inst_root.to_string_lossy().into_owned(),
        ));
        let (content, _) = generate_shell_wrapper(&inst, &plan).unwrap();
        let wrapper_file = dir.join("work");
        std::fs::write(&wrapper_file, &content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper_file, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        let source_before = std::fs::read(inst_root.join("settings.json")).unwrap();
        let probe = diagnostic_probe(
            &wrapper_file,
            "--version",
            std::time::Duration::from_secs(10),
        )
        .expect("probe runs");
        assert!(probe.exit_ok, "stdout: {}", probe.stdout_redacted);
        assert!(
            probe.stdout_redacted.contains("cfg="),
            "isolation env reached the binary: {}",
            probe.stdout_redacted
        );
        assert!(probe.stdout_redacted.contains("--version"));
        // No unexpected writes: the config tree is byte-identical.
        assert_eq!(
            std::fs::read(inst_root.join("settings.json")).unwrap(),
            source_before
        );
    }

    /// WRP-04/05: runtime isolation evidence verifies split surfaces and
    /// downgrades to constrained when shared state is declared.
    #[test]
    fn isolation_evidence_verifies_or_constrains() {
        let tmp_root = crate::test_util::tmp_abs_str(".claude-work");
        // A claude-code plan (split env verified, no shared-state warning)
        // is FULL.
        let inst = sample_instance_with_root(&tmp_root);
        let mut full_plan = WrapperPlan::new("test");
        full_plan
            .env_vars
            .push(("CLAUDE_CONFIG_DIR".to_owned(), tmp_root));
        let evidence = isolation_evidence(&inst, &full_plan);
        assert_eq!(evidence.verdict, IsolationVerdict::Full);
        assert!(
            evidence
                .verified_surfaces
                .iter()
                .any(|s| s.starts_with("env CLAUDE_CONFIG_DIR")),
            "{:?}",
            evidence.verified_surfaces
        );

        // A cline plan declares shared VS Code keychain state (WRP-05): the
        // claim is honestly CONSTRAINED even with split surfaces verified.
        let cline = crate::adapters::cline::ClineAdapter::new().unwrap();
        let mut cline_inst =
            sample_instance_with_root(&crate::test_util::tmp_abs_str(".cline-work"));
        cline_inst.harness = cline.id();
        let cline_plan = cline.plan_wrapper(&cline_inst).unwrap();
        let cline_evidence = isolation_evidence(&cline_inst, &cline_plan);
        assert_eq!(
            cline_evidence.verdict,
            IsolationVerdict::Constrained,
            "shared keychain state must surface constrained"
        );
        assert!(
            !cline_evidence.shared_state.is_empty(),
            "the shared-state warning must be carried"
        );
        assert!(
            !cline_evidence.verified_surfaces.is_empty(),
            "split surfaces are still verified: {:?}",
            cline_evidence.verified_surfaces
        );
    }

    /// WRP-05: two concurrent IDE profiles keep distinct data directories and
    /// distinct CLI roots, and both wrappers verify against their instances.
    #[test]
    fn two_concurrent_ide_profiles_split_state_dirs() {
        let cline = crate::adapters::cline::ClineAdapter::new().unwrap();
        let profiles = crate::test_util::tmp_abs("superai-profiles");
        let root_a = profiles.join("cline-a").to_string_lossy().into_owned();
        let root_b = profiles.join("cline-b").to_string_lossy().into_owned();
        let inst_a = Instance {
            id: InstanceId::new("ide-a").unwrap(),
            name: InstanceName::new("profile-a").unwrap(),
            harness: cline.id(),
            config_root: AbsolutePath::new(&root_a).unwrap(),
            binary: None,
            wrapper: None,
            isolation: Isolation::IdeUserData,
            origin: InstanceOrigin::Created,
            ownership: Ownership::SuperaiCreated,
            template: None,
            created_at: "2026-08-26T00:00:00Z".to_owned(),
            adapter_revision: "0.1.0".to_owned(),
        };
        let mut inst_b = inst_a.clone();
        inst_b.id = InstanceId::new("ide-b").unwrap();
        inst_b.name = InstanceName::new("profile-b").unwrap();
        inst_b.config_root = AbsolutePath::new(&root_b).unwrap();

        let plan_a = cline.plan_wrapper(&inst_a).unwrap();
        let plan_b = cline.plan_wrapper(&inst_b).unwrap();

        let env_a = &plan_a
            .env_vars
            .iter()
            .find(|(k, _)| k == "CLINE_DATA_DIR")
            .unwrap()
            .1;
        let env_b = &plan_b
            .env_vars
            .iter()
            .find(|(k, _)| k == "CLINE_DATA_DIR")
            .unwrap()
            .1;
        assert_ne!(env_a, env_b);
        assert_ne!(plan_a.args, plan_b.args, "editor dirs must differ");
        assert!(
            plan_a
                .state_paths
                .iter()
                .any(|p| p.contains(root_a.as_str())),
            "{:?}",
            plan_a.state_paths
        );
        assert!(
            plan_b
                .state_paths
                .iter()
                .any(|p| p.contains(root_b.as_str())),
            "{:?}",
            plan_b.state_paths
        );

        let (content_a, _) = generate_shell_wrapper(&inst_a, &plan_a).unwrap();
        let (content_b, _) = generate_shell_wrapper(&inst_b, &plan_b).unwrap();
        assert_ne!(content_a, content_b);
        let parsed_a = parse_wrapper_content(&content_a).expect("a parses");
        let parsed_b = parse_wrapper_content(&content_b).expect("b parses");
        assert_ne!(parsed_a.env_vars, parsed_b.env_vars);
        let dir = crate::test_util::temp_dir_unique("wrapper-ide2");
        std::fs::create_dir_all(&dir).unwrap();
        let path_a = WrapperPath::new(&dir.join("a").to_string_lossy()).unwrap();
        let path_b = WrapperPath::new(&dir.join("b").to_string_lossy()).unwrap();
        write_wrapper(&path_a, &content_a).unwrap();
        write_wrapper(&path_b, &content_b).unwrap();
        verify_wrapper(path_a.as_path(), &inst_a, &plan_a).unwrap();
        verify_wrapper(path_b.as_path(), &inst_b, &plan_b).unwrap();
        assert!(verify_wrapper(path_a.as_path(), &inst_b, &plan_b).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn missing_wrapper_dir_under_world_writable_parent_is_refused_without_creating_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_util::temp_dir_unique("wrapper-open-parent");
        let open = dir.join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        // macOS temp dirs sit behind a symlink.
        let open = std::fs::canonicalize(&open).unwrap();
        let new_bin = open.join("new_bin");

        let check_err = check_wrapper_dir(&new_bin).unwrap_err();
        assert!(
            matches!(
                &check_err,
                CoreError::Config(superai_config::ConfigError::WorldWritableDir {
                    path,
                    mode: 0o777,
                }) if *path == open
            ),
            "{check_err:?}"
        );

        let ensure_err = ensure_wrapper_dir(&new_bin).unwrap_err();
        assert!(
            matches!(
                &ensure_err,
                CoreError::Config(superai_config::ConfigError::WorldWritableDir {
                    path,
                    mode: 0o777,
                }) if *path == open
            ),
            "{ensure_err:?}"
        );
        assert!(
            !new_bin.exists(),
            "ensure_wrapper_dir must not create directories under a world-writable parent"
        );
    }
}
