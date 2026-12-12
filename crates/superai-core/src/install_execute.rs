//! Install execution, verification receipt, update and uninstall (PKG-05..08).
//! Structured no-shell execution, receipts for new installs only, update compat blocking, uninstall preserves config.

#![expect(
    clippy::excessive_nesting,
    reason = "install execution branches across process, verification and lifecycle"
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::detect::{DetectOptions, Detection, DetectionSource, detect_all_for_entry};
use crate::error::CoreError;
use crate::harness_catalog;
use crate::ids::HarnessId;
use crate::install_catalog::{
    CommandTokens, InstallCatalog, InstallCatalogEntry, InstallMethodKind,
};
use crate::install_plan::{InstallPlan, InstallRequest, PlanState};
use crate::process::{
    ExecuteOpts, MAX_OUTPUT_BYTES, ProcessOutput, ProcessRunner, display_command, extract_version,
    run_command,
};
use crate::registry::{Registry, now_iso8601};
use crate::toride_bridge::{HostPlatform, TorideBridge, routed_install_version};

/// Wall-clock timeout for install/update/uninstall commands (PKG-05).
#[expect(
    clippy::duration_suboptimal_units,
    reason = "explicit 120s timeout per PKG-05"
)]
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(120);

/// Timeout for lightweight probes (version, smoke, fetch).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounded combined stdout+stderr for install commands (PKG-05).
pub const OUTPUT_LIMIT: usize = MAX_OUTPUT_BYTES;

/// Smoke probe timeout.
pub const SMOKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimal environment for structured execution (PKG-05): clear base plus
/// benign vars only; secrets are never injected, callers pass them explicitly.
pub fn minimal_env_vars() -> Vec<(String, String)> {
    const KEEP: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TERM",
        "SHELL",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
    ];
    let mut out = Vec::new();
    for key in KEEP {
        if let Ok(val) = std::env::var(key)
            && !val.contains('\0')
        {
            out.push(((*key).to_owned(), val));
        }
    }
    // Ensure PATH exists even when ambient is empty: `echo` and friends need
    // it for resolution when no absolute executable is used.
    if !out.iter().any(|(k, _)| k == "PATH")
        && let Some(path) = std::env::var_os("PATH")
    {
        let s = path.to_string_lossy().into_owned();
        if !s.contains('\0') {
            out.push(("PATH".to_owned(), s));
        }
    }
    out
}

/// Build `ExecuteOpts` for structured install commands (PKG-05).
pub fn structured_opts(redact: bool) -> ExecuteOpts {
    ExecuteOpts {
        timeout: Some(EXEC_TIMEOUT),
        cwd: None,
        env: minimal_env_vars(),
        env_remove: Vec::new(),
        clear_env: true,
        output_limit: Some(OUTPUT_LIMIT),
        redact,
    }
}

/// Build `ExecuteOpts` for lightweight probes (version, smoke, fetch).
pub fn probe_opts(redact: bool) -> ExecuteOpts {
    ExecuteOpts {
        timeout: Some(PROBE_TIMEOUT),
        cwd: None,
        env: minimal_env_vars(),
        env_remove: Vec::new(),
        clear_env: true,
        output_limit: Some(64 * 1024),
        redact,
    }
}

fn method_id(method: &InstallMethodKind) -> &'static str {
    match method {
        InstallMethodKind::Npm => "npm",
        InstallMethodKind::Homebrew => "homebrew",
        InstallMethodKind::HomebrewCask => "homebrew_cask",
        InstallMethodKind::Cargo => "cargo",
        InstallMethodKind::Mise => "mise",
        InstallMethodKind::Pipx => "pipx",
        InstallMethodKind::Uv => "uv",
        InstallMethodKind::Direct => "direct",
        InstallMethodKind::External => "external",
    }
}

/// Superai-owned install receipt (PKG-06), recorded only when the install
/// produced a new, verifiable binary. Pre-existing installs are never claimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallReceipt {
    /// Install method that produced the binary.
    pub method: InstallMethodKind,
    /// Official package identifier (e.g., `@anthropic-ai/claude-code`).
    pub package_id: String,
    /// Executable name (e.g., `claude`).
    pub executable: String,
    /// Detected version string.
    pub version: String,
    /// ISO8601 timestamp of verification.
    pub timestamp: String,
    /// Filesystem path to the executable.
    pub path: PathBuf,
}

impl InstallReceipt {
    /// Validate receipt fields.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.package_id.is_empty() {
            return Err(CoreError::Validation {
                field: "package_id".to_owned(),
                reason: "must not be empty".to_owned(),
            });
        }
        if self.executable.is_empty() {
            return Err(CoreError::Validation {
                field: "executable".to_owned(),
                reason: "must not be empty".to_owned(),
            });
        }
        if self.version.is_empty() {
            return Err(CoreError::Validation {
                field: "version".to_owned(),
                reason: "must not be empty".to_owned(),
            });
        }
        if self.timestamp.is_empty() {
            return Err(CoreError::Validation {
                field: "timestamp".to_owned(),
                reason: "must not be empty".to_owned(),
            });
        }
        if self.package_id.contains('\0')
            || self.executable.contains('\0')
            || self.version.contains('\0')
        {
            return Err(CoreError::Validation {
                field: "receipt".to_owned(),
                reason: "must not contain NUL".to_owned(),
            });
        }
        Ok(())
    }
}

/// Superai-owned install-receipt directory for `home`:
/// `<home>/.superai/install_receipts`.
pub fn receipts_root(home: &Path) -> PathBuf {
    home.join(".superai").join("install_receipts")
}

fn receipt_path(home: &Path, harness: &str, method: &InstallMethodKind) -> PathBuf {
    receipts_root(home).join(format!("{harness}-{}.json", method_id(method)))
}

/// Check existing ancestors before creating the receipts directory with at most
/// 0755 bits, then re-check the final directory.
fn ensure_receipts_dir(home: &Path) -> Result<(), CoreError> {
    let root = receipts_root(home);
    superai_config::permissions::check_dir_or_ancestors_not_world_writable(&root)?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o755);
    }
    builder.create(&root).map_err(|e| CoreError::InvalidPath {
        kind: "install_receipts".to_owned(),
        value: root.display().to_string(),
        reason: format!("cannot create receipts dir: {e}"),
    })?;
    superai_config::permissions::check_dir_not_world_writable(&root)?;
    Ok(())
}

/// Persist a verified receipt for an explicit `(harness, method)` key (PKG-06);
/// called only after `verify_install` claimed a NEW install.
pub fn persist_receipt(
    home: &Path,
    harness: &HarnessId,
    receipt: &InstallReceipt,
) -> Result<PathBuf, CoreError> {
    receipt.validate()?;
    ensure_receipts_dir(home)?;
    let path = receipt_path(home, harness.as_str(), &receipt.method);
    let bytes = serde_json::to_vec_pretty(receipt).map_err(|e| CoreError::Validation {
        field: "receipt".to_owned(),
        reason: format!("serialize receipt failed: {e}"),
    })?;
    superai_config::transaction::commit_file(
        "persist-receipt",
        &path,
        &bytes,
        superai_config::document::DocumentKind::StrictJson,
    )
    .map_err(CoreError::Config)?;
    Ok(path)
}

/// The receipts directory's entries, or `None` before any exists. Refuses a
/// directory other users can write to, where a planted receipt would pass as proof.
fn read_receipts_dir(home: &Path) -> Result<Option<std::fs::ReadDir>, CoreError> {
    let root = receipts_root(home);
    let unreadable = |e: std::io::Error| CoreError::InvalidPath {
        kind: "install_receipts".to_owned(),
        value: root.display().to_string(),
        reason: format!("cannot read receipts dir: {e}"),
    };
    match superai_config::permissions::check_dir_not_world_writable(&root) {
        Ok(()) => {}
        // A missing directory is for the read below to report on every
        // platform: off unix the check passes without looking.
        Err(superai_config::ConfigError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(superai_config::ConfigError::Io { source, .. }) => return Err(unreadable(source)),
        Err(e) => return Err(CoreError::Config(e)),
    }
    match std::fs::read_dir(&root) {
        Ok(entries) => Ok(Some(entries)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(unreadable(e)),
    }
}

/// Read and validate the receipt stored at `path`; an unparseable file is
/// an error (fail closed), never silently skipped.
fn read_receipt(path: &Path) -> Result<InstallReceipt, CoreError> {
    let bytes = std::fs::read(path).map_err(|e| CoreError::InvalidPath {
        kind: "install_receipt".to_owned(),
        value: path.display().to_string(),
        reason: format!("cannot read receipt: {e}"),
    })?;
    let receipt: InstallReceipt =
        serde_json::from_slice(&bytes).map_err(|e| CoreError::Validation {
            field: "install_receipt".to_owned(),
            reason: format!("invalid receipt at {}: {e}", path.display()),
        })?;
    receipt.validate()?;
    Ok(receipt)
}

/// Whether two paths name the same physical binary: equal as written, or
/// equal once both resolve through symlinks.
fn same_binary_path(a: &Path, b: &Path) -> bool {
    a == b
        || std::fs::canonicalize(a)
            .ok()
            .zip(std::fs::canonicalize(b).ok())
            .is_some_and(|(a, b)| a == b)
}

/// Load every persisted receipt under `home` (PKG-06); unparseable files are
/// errors (fail closed), never silently skipped.
pub fn load_receipts(home: &Path) -> Result<Vec<InstallReceipt>, CoreError> {
    let Some(entries) = read_receipts_dir(home)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        out.push(read_receipt(&path)?);
    }
    out.sort_by(|a, b| a.package_id.cmp(&b.package_id));
    Ok(out)
}

/// The receipt that names the binary at `path`; one for another copy of the
/// harness proves nothing. Two naming it through different managers are an error.
fn receipt_for_path(
    home: &Path,
    harness: &HarnessId,
    path: &Path,
) -> Result<Option<InstallReceipt>, CoreError> {
    let exact_names: Vec<String> = [
        InstallMethodKind::Npm,
        InstallMethodKind::Homebrew,
        InstallMethodKind::HomebrewCask,
        InstallMethodKind::Cargo,
        InstallMethodKind::Mise,
        InstallMethodKind::Pipx,
        InstallMethodKind::Uv,
        InstallMethodKind::Direct,
        InstallMethodKind::External,
    ]
    .iter()
    .map(|method| format!("{}-{}.json", harness.as_str(), method_id(method)))
    .collect();
    let entries = read_receipts_dir(home)?.into_iter().flatten();
    let mut found: Option<(PathBuf, InstallReceipt)> = None;
    for entry in entries.flatten() {
        let file = entry.path();
        let name = file
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        if !exact_names.contains(&name) {
            continue;
        }
        let receipt = read_receipt(&file)?;
        if !same_binary_path(&receipt.path, path) {
            continue;
        }
        if let Some((first_file, first)) = &found
            && first.method != receipt.method
        {
            let says = |file: &Path, receipt: &InstallReceipt| {
                format!(
                    "{} records an install by `{}`",
                    file.display(),
                    receipt.method
                )
            };
            return Err(CoreError::AmbiguousOwnership {
                path: path.to_path_buf(),
                evidence: vec![says(first_file, first), says(&file, &receipt)],
            });
        }
        found = Some((file, receipt));
    }
    Ok(found.map(|(_, receipt)| receipt))
}

pub(crate) fn availability_argv(
    method: &InstallMethodKind,
    package: &str,
) -> (&'static str, Vec<String>) {
    match method {
        InstallMethodKind::Npm => (
            "npm",
            vec![
                "view".to_owned(),
                package.to_owned(),
                "version".to_owned(),
                "--json".to_owned(),
            ],
        ),
        InstallMethodKind::Homebrew | InstallMethodKind::HomebrewCask => (
            "brew",
            vec![
                "info".to_owned(),
                "--json=v2".to_owned(),
                package.to_owned(),
            ],
        ),
        InstallMethodKind::Cargo => (
            "cargo",
            vec![
                "search".to_owned(),
                package.to_owned(),
                "--limit".to_owned(),
                "1".to_owned(),
            ],
        ),
        InstallMethodKind::Mise => ("mise", vec!["ls-remote".to_owned(), package.to_owned()]),
        InstallMethodKind::Pipx | InstallMethodKind::Uv => (
            "pip",
            vec![
                "index".to_owned(),
                "versions".to_owned(),
                package.to_owned(),
            ],
        ),
        InstallMethodKind::Direct | InstallMethodKind::External => ("echo", vec![]),
    }
}

pub(crate) fn is_channel(value: &str) -> bool {
    const CHANNELS: &[&str] = &[
        "latest", "stable", "beta", "nightly", "next", "canary", "lts",
    ];
    CHANNELS.contains(&value)
}

fn version_satisfies(requested: &str, detected: &str) -> bool {
    if is_channel(requested.trim()) {
        return true;
    }
    let req_trim = requested.trim();
    if req_trim.is_empty() {
        return true;
    }
    let req_clean = req_trim.strip_prefix('v').unwrap_or(req_trim).trim();
    let det_clean = detected
        .strip_prefix('v')
        .unwrap_or(detected)
        .trim()
        .to_owned();
    let det_token = extract_version(&det_clean)
        .unwrap_or(det_clean.clone())
        .trim()
        .to_owned();
    let det_token_clean = det_token.strip_prefix('v').unwrap_or(&det_token).trim();

    let is_range = req_clean.starts_with(['^', '~', '>', '<', '=', '*'])
        || req_clean.contains(',')
        || req_clean.contains(" - ")
        || req_clean
            .split('.')
            .any(|segment| matches!(segment, "x" | "X" | "*"));
    if is_range {
        if let Ok(req) = semver::VersionReq::parse(req_clean) {
            if let Ok(ver) = semver::Version::parse(det_token_clean) {
                return req.matches(&ver);
            }
            return version_prefix_at_segment_boundary(req_clean, det_token_clean);
        }
        return false;
    }
    if det_token_clean.starts_with(req_clean)
        && !version_prefix_at_segment_boundary(req_clean, det_token_clean)
    {
        return false;
    }
    let core = req_clean.split(['-', '+']).next().unwrap_or_default();
    let segment_count = core.split('.').count();
    if segment_count < 3 {
        return version_prefix_at_segment_boundary(req_clean, det_token_clean);
    }
    if let Ok(req) = semver::VersionReq::parse(req_clean) {
        if let Ok(ver) = semver::Version::parse(det_token_clean) {
            return req.matches(&ver);
        }
        return version_prefix_at_segment_boundary(req_clean, det_token_clean);
    }
    version_prefix_at_segment_boundary(req_clean, det_token_clean)
}

fn version_prefix_at_segment_boundary(requested: &str, detected: &str) -> bool {
    if detected == requested {
        return true;
    }
    if !detected.starts_with(requested) {
        return false;
    }
    matches!(
        detected
            .get(requested.len()..)
            .and_then(|rest| rest.chars().next()),
        Some('.' | '-' | '+')
    )
}

fn smoke_probe(path: &Path, detect_opts: &DetectOptions) -> Result<(), CoreError> {
    let exe_str = path.to_string_lossy().into_owned();
    let sets: Vec<Vec<String>> = vec![
        vec!["--help".to_owned()],
        vec!["--version".to_owned()],
        vec!["-h".to_owned()],
        vec!["help".to_owned()],
    ];
    let mut last_err: Option<CoreError> = None;
    let opts = ExecuteOpts {
        timeout: Some(SMOKE_TIMEOUT),
        cwd: None,
        env: minimal_env_vars(),
        env_remove: Vec::new(),
        clear_env: true,
        output_limit: Some(64 * 1024),
        redact: false,
    };
    for args in &sets {
        match detect_opts.runner().run(&exe_str, args, &opts) {
            Ok(out) => {
                let combined = format!("{} {}", out.stdout, out.stderr).to_ascii_lowercase();
                if combined.contains("help")
                    || combined.contains("version")
                    || combined.contains("usage")
                    || out.success
                {
                    return Ok(());
                }
                last_err = Some(CoreError::Verification {
                    path: path.to_path_buf(),
                    kind: "smoke_probe".to_owned(),
                    reason: format!(
                        "smoke probe `{} {}` exited {:?} without help text",
                        exe_str,
                        args.join(" "),
                        out.exit_code
                    ),
                });
            }
            Err(e) => {
                return Err(CoreError::Verification {
                    path: path.to_path_buf(),
                    kind: "smoke_probe".to_owned(),
                    reason: format!("failed to spawn smoke probe `{exe_str}`: {e}"),
                });
            }
        }
    }
    Err(last_err.unwrap_or_else(|| CoreError::Verification {
        path: path.to_path_buf(),
        kind: "smoke_probe".to_owned(),
        reason: format!("smoke probe failed for {}", path.display()),
    }))
}

fn select_best_detection(detections: &[Detection]) -> Option<&Detection> {
    if let Some(d) = detections
        .iter()
        .find(|d| d.path_rank == Some(0) && !d.broken_shim)
    {
        return Some(d);
    }
    let mut candidates: Vec<&Detection> = detections.iter().filter(|d| !d.broken_shim).collect();
    candidates.sort_by(|a, b| {
        let rank = |c: &Detection| match c.confidence {
            crate::detect::DetectionConfidence::High => 0,
            crate::detect::DetectionConfidence::Medium => 1,
            crate::detect::DetectionConfidence::Low => 2,
        };
        rank(a).cmp(&rank(b)).then_with(|| {
            a.path_rank
                .unwrap_or(usize::MAX)
                .cmp(&b.path_rank.unwrap_or(usize::MAX))
        })
    });
    candidates.into_iter().next()
}

/// Verify an install and build a superai-owned receipt (PKG-06): re-detect,
/// parse and confirm the version, smoke-probe; `Ok(None)` when pre-existing.
#[expect(
    clippy::too_many_lines,
    reason = "each PKG step runs as one verify/probe/plan flow; splitting scatters the transaction state"
)]
pub fn verify_install(
    harness: &HarnessId,
    requested_version: Option<&str>,
    requested_method: &InstallMethodKind,
    pre_detections: &[Detection],
    detect_opts: &DetectOptions,
) -> Result<Option<InstallReceipt>, CoreError> {
    let catalog = InstallCatalog::embedded()?;
    let entry = catalog.get(harness).ok_or_else(|| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("harness `{harness}` not in install catalog"),
    })?;
    let method_entry = entry
        .methods
        .iter()
        .find(|m| &m.kind == requested_method)
        .ok_or_else(|| CoreError::Validation {
            field: "method".to_owned(),
            reason: format!("method `{requested_method}` not supported for `{harness}`"),
        })?;

    let post = detect_all_for_entry(entry, detect_opts);
    let best = select_best_detection(&post).ok_or_else(|| CoreError::Verification {
        path: PathBuf::from(harness.as_str()),
        kind: "detect".to_owned(),
        reason: format!("post-install detection found no executable for `{harness}`"),
    })?;

    // Same canonical path means the same physical binary: an unknown version
    // on either side is "unknown, not new". A real version change upgrades.
    let pre_has_same = pre_detections.iter().any(|pre| {
        if !same_binary_path(&pre.path, &best.path) {
            return false;
        }
        match (&pre.version, &best.version) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    });
    if pre_has_same {
        return Ok(None);
    }

    let has_pre = pre_detections.iter().any(|d| !d.broken_shim);
    if has_pre {
        if let Some(req) = requested_version {
            let detected_version =
                best.version
                    .as_deref()
                    .ok_or_else(|| CoreError::Verification {
                        path: best.path.clone(),
                        kind: "version".to_owned(),
                        reason: format!(
                            "detected version missing for `{}` at {}",
                            harness,
                            best.path.display()
                        ),
                    })?;
            let detected_clean =
                extract_version(detected_version).unwrap_or_else(|| detected_version.to_owned());
            let satisfies = version_satisfies(req, &detected_clean);
            if !satisfies {
                return Err(CoreError::Verification {
                    path: best.path.clone(),
                    kind: "version".to_owned(),
                    reason: format!(
                        "detected version `{detected_clean}` does not satisfy requested `{req}`"
                    ),
                });
            }
            let pre_satisfies_same = pre_detections.iter().any(|pre| {
                if let Some(pv) = pre.version.as_deref() {
                    let pv_clean = extract_version(pv).unwrap_or_else(|| pv.to_owned());
                    version_satisfies(req, &pv_clean) && pv_clean == detected_clean
                } else {
                    false
                }
            });
            if pre_satisfies_same {
                return Ok(None);
            }
        } else {
            return Ok(None);
        }
    }

    let raw_version = best
        .version
        .as_deref()
        .ok_or_else(|| CoreError::Verification {
            path: best.path.clone(),
            kind: "version".to_owned(),
            reason: format!(
                "version probe failed for `{}` at {}",
                harness,
                best.path.display()
            ),
        })?;
    let version = extract_version(raw_version).unwrap_or_else(|| raw_version.to_owned());
    if version.is_empty() {
        return Err(CoreError::Verification {
            path: best.path.clone(),
            kind: "version".to_owned(),
            reason: format!("version string empty for {}", best.path.display()),
        });
    }
    if version.contains('\0') {
        return Err(CoreError::Validation {
            field: "version".to_owned(),
            reason: "version must not contain NUL".to_owned(),
        });
    }

    if let Some(req) = requested_version
        && !version_satisfies(req, &version)
    {
        return Err(CoreError::Verification {
            path: best.path.clone(),
            kind: "version".to_owned(),
            reason: format!("detected version `{version}` does not satisfy requested `{req}`"),
        });
    }

    smoke_probe(&best.path, detect_opts)?;

    let receipt = InstallReceipt {
        method: requested_method.clone(),
        package_id: method_entry.package_name.clone(),
        executable: best.executable.clone(),
        version,
        timestamp: now_iso8601(),
        path: best.path.clone(),
    };
    receipt.validate()?;
    Ok(Some(receipt))
}

/// The catalog entry a plan names. A harness outside the catalog has no entry
/// to hold the plan against, so it is refused here.
fn catalog_entry(harness: &str) -> Result<&'static InstallCatalogEntry, CoreError> {
    let id = HarnessId::new(harness).map_err(|e| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("invalid harness in plan: {e}"),
    })?;
    let catalog = InstallCatalog::embedded()?;
    catalog.get(&id).ok_or_else(|| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("harness `{id}` not in install catalog"),
    })
}

/// An entry that needs administrator rights is refused here: superai never
/// elevates and never prompts. This runs first, before detection can spawn a probe.
fn refuse_elevation(
    harness: &str,
    operation: &'static str,
    requires_admin: bool,
    docs: &str,
) -> Result<(), CoreError> {
    if requires_admin {
        return Err(CoreError::ElevationRequired {
            harness: harness.to_owned(),
            operation,
            instructions: docs.to_owned(),
        });
    }
    Ok(())
}

/// Every plan is built as a preview. Until it is confirmed it is refused
/// here, before any detection probe or package manager call.
fn refuse_preview(
    harness: &str,
    operation: &'static str,
    state: PlanState,
) -> Result<(), CoreError> {
    if state == PlanState::Preview {
        return Err(CoreError::PlanNotConfirmed {
            harness: harness.to_owned(),
            operation,
        });
    }
    Ok(())
}

/// Execute an install plan and verify it (PKG-05 + PKG-06). An unconfirmed
/// plan, External/Direct plans and an entry needing admin refuse typed (PKG-10);
/// a satisfying binary on disk declines (PKG-07).
pub fn execute_and_verify(
    plan: &InstallPlan,
    detect_opts: &DetectOptions,
    redact: bool,
    home: &Path,
) -> Result<Option<InstallReceipt>, CoreError> {
    execute_and_verify_with_bridge(plan, detect_opts, redact, home, &TorideBridge::new())
}

/// [`execute_and_verify`] over an injected bridge; tests route the six
/// package-manager kinds through a recording runner, never a real child.
fn execute_and_verify_with_bridge(
    plan: &InstallPlan,
    detect_opts: &DetectOptions,
    redact: bool,
    home: &Path,
    bridge: &TorideBridge,
) -> Result<Option<InstallReceipt>, CoreError> {
    refuse_elevation(&plan.harness, "install", plan.requires_admin, &plan.docs)?;
    let entry = catalog_entry(&plan.harness)?;
    execute_and_verify_for_entry(plan, entry, detect_opts, redact, home, bridge)
}

/// [`execute_and_verify_with_bridge`] over the catalog entry. The entry's own
/// claim to elevation is read here, since a plan is data.
fn execute_and_verify_for_entry(
    plan: &InstallPlan,
    entry: &InstallCatalogEntry,
    detect_opts: &DetectOptions,
    redact: bool,
    home: &Path,
    bridge: &TorideBridge,
) -> Result<Option<InstallReceipt>, CoreError> {
    refuse_elevation(&plan.harness, "install", entry.requires_admin, &entry.docs)?;
    refuse_preview(&plan.harness, "install", plan.state)?;
    let harness = HarnessId::new(&plan.harness).map_err(|e| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("invalid harness in plan: {e}"),
    })?;
    if let Some(external) = &plan.external_install {
        return Err(CoreError::ExternalInstallRequired {
            harness: plan.harness.clone(),
            instructions: format!("{} ({})", external.docs, external.reason),
        });
    }
    let pre = detect_all_for_entry(entry, detect_opts);

    let requested = plan.version.as_deref().or(plan.channel.as_deref());
    if let Some(best_pre) = select_best_detection(&pre) {
        let already_satisfies = match (requested, best_pre.version.as_deref()) {
            (Some(req), Some(detected)) => {
                let clean = extract_version(detected).unwrap_or_else(|| detected.to_owned());
                version_satisfies(req, &clean)
            }
            // No request: any present non-broken install is "already there".
            (None, _) => true,
            (Some(_), None) => false,
        };
        if already_satisfies {
            return Ok(None);
        }
    }

    plan.command_preview.validate()?;
    // Refused before the package manager runs: no receipt could be recorded
    // afterwards, and the binary would stay installed and unowned.
    ensure_receipts_dir(home)?;
    run_install(entry, plan, requested, redact, detect_opts, bridge)?;

    let receipt = verify_install(&harness, requested, &plan.method, &pre, detect_opts)?;
    if let Some(receipt) = &receipt {
        persist_receipt(home, &harness, receipt)?;
    }
    Ok(receipt)
}

fn validate_mise_install_preview(
    entry: &InstallCatalogEntry,
    plan: &InstallPlan,
) -> Result<(), CoreError> {
    let method = entry
        .methods
        .iter()
        .find(|m| m.kind == InstallMethodKind::Mise)
        .ok_or_else(|| CoreError::Validation {
            field: "method".to_owned(),
            reason: format!("method `mise` not in catalog for `{}`", plan.harness),
        })?;
    if plan.package_name != method.package_name {
        return Err(CoreError::Validation {
            field: "package_name".to_owned(),
            reason: format!(
                "plan package_name `{}` does not match the catalog package `{}` for `{}`",
                plan.package_name, method.package_name, plan.harness
            ),
        });
    }
    let harness = HarnessId::new(&plan.harness).map_err(|e| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("invalid harness in plan: {e}"),
    })?;
    let base_request = InstallRequest {
        harness,
        version: plan.version.clone(),
        channel: plan.channel.clone(),
        method: InstallMethodKind::Mise,
        destination: None,
    };
    let base = CommandTokens {
        executable: "mise".to_owned(),
        args: crate::install_plan::mise_use_args(method, &base_request),
    };
    if plan.command_preview == base {
        return Ok(());
    }
    if let Some(parent) = plan.expected_executable.parent()
        && !parent.as_os_str().is_empty()
    {
        let dest_request = InstallRequest {
            destination: Some(parent.to_path_buf()),
            ..base_request
        };
        let with_dest = CommandTokens {
            executable: "mise".to_owned(),
            args: crate::install_plan::mise_use_args(method, &dest_request),
        };
        if plan.command_preview == with_dest {
            return Ok(());
        }
    }
    Err(CoreError::Validation {
        field: "command_preview".to_owned(),
        reason: "plan preview does not match the proven mise install command; re-plan the install"
            .to_owned(),
    })
}

/// The install dispatch (PKG-05): the six package-manager kinds execute
/// through the toride backend under the bridge's forced posture; mise stays
/// native; Direct/External refuse typed.
fn run_install(
    entry: &InstallCatalogEntry,
    plan: &InstallPlan,
    requested: Option<&str>,
    redact: bool,
    detect_opts: &DetectOptions,
    bridge: &TorideBridge,
) -> Result<ProcessOutput, CoreError> {
    match plan.method {
        InstallMethodKind::Npm
        | InstallMethodKind::Homebrew
        | InstallMethodKind::HomebrewCask
        | InstallMethodKind::Cargo
        | InstallMethodKind::Pipx
        | InstallMethodKind::Uv => bridge.install(
            entry,
            &plan.method,
            routed_install_version(requested),
            redact,
            HostPlatform {
                os: &plan.platform_os,
                arch: &plan.platform_arch,
            },
        ),
        InstallMethodKind::Mise => {
            validate_mise_install_preview(entry, plan)?;
            let out = detect_opts.runner().run(
                &plan.command_preview.executable,
                &plan.command_preview.args,
                &structured_opts(redact),
            )?;
            if !out.success {
                let display = display_command(
                    &plan.command_preview.executable,
                    &plan.command_preview.args,
                    redact,
                );
                return Err(CoreError::Verification {
                    path: plan.expected_executable.clone(),
                    kind: "install_exit".to_owned(),
                    reason: format!(
                        "install command `{display}` failed with {:?}: {}",
                        out.exit_code,
                        out.stderr.trim()
                    ),
                });
            }
            Ok(out)
        }
        InstallMethodKind::Direct | InstallMethodKind::External => {
            Err(CoreError::ExternalInstallRequired {
                harness: plan.harness.clone(),
                instructions: format!(
                    "manual install required for method `{}`; see {}",
                    plan.method, plan.docs
                ),
            })
        }
    }
}

/// Compatibility impact of an update on a single instance (PKG-07).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatImpact {
    /// Instance name that would be affected.
    pub instance: String,
    /// Harness of the instance.
    pub harness: String,
    /// Whether the adapter currently reports compatible for this harness.
    pub current_compatible: bool,
    /// Whether the new version would be compatible.
    pub new_compatible: bool,
    /// Human-readable reason.
    pub reason: String,
}

/// How an update reaches the binary (PKG-07): through the package manager
/// proven to have installed it, or through the vendor's own updater in the
/// installed binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateRoute {
    /// A package manager method; `UpdatePlan::method` names it.
    #[default]
    Method,
    /// The vendor's updater, run as the installed binary at
    /// `UpdatePlan::current_path`; no receipt names the install, so none is
    /// written.
    VendorUpdater,
}

/// Update plan preview (PKG-07).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePlan {
    /// Harness being updated.
    pub harness: String,
    /// Route the update takes.
    #[serde(default)]
    pub route: UpdateRoute,
    /// Method that will be used (native to current install). With the
    /// vendor route this is a catalog method used as a reference label.
    pub method: InstallMethodKind,
    /// Official package name.
    pub package_name: String,
    /// Current detected version, if any.
    pub current_version: Option<String>,
    /// Current detected path, if any.
    pub current_path: Option<PathBuf>,
    /// Available version to update to, if fetched.
    pub available_version: Option<String>,
    /// Exact command tokens to execute for update.
    pub command_preview: CommandTokens,
    /// Whether network is required.
    pub requires_network: bool,
    /// Whether admin is required.
    pub requires_admin: bool,
    /// Compat impacts on instances (via `harness_catalog`).
    pub compat_impacts: Vec<CompatImpact>,
    /// Whether the update is blocked due to adapter incompatibility.
    pub blocked: bool,
    /// Reason for block, if any.
    pub blocked_reason: Option<String>,
    /// Documentation link.
    pub docs: String,
    /// Moved to `Confirmed` by [`confirm`](Self::confirm) alone. It travels
    /// in no serialized plan, so a plan read back from data must be confirmed
    /// again before an executor runs it.
    #[serde(skip)]
    pub state: PlanState,
}

impl UpdatePlan {
    /// Mark the plan as accepted after its preview was shown to the user.
    #[must_use]
    pub fn confirm(mut self) -> Self {
        self.state = PlanState::Confirmed;
        self
    }

    /// Human display of the update command.
    pub fn command_display(&self) -> String {
        self.command_preview.display()
    }
}

#[expect(clippy::redundant_closure, reason = "String vs &str coercion")]
fn update_compat_for_versions(current: Option<&str>, available: &str) -> (bool, bool, String) {
    let cur_ver = current
        .and_then(|s| extract_version(s))
        .and_then(|s| semver::Version::parse(s.strip_prefix('v').unwrap_or(&s)).ok());
    let new_ver = extract_version(available)
        .and_then(|s| semver::Version::parse(s.strip_prefix('v').unwrap_or(&s)).ok());

    match (cur_ver, new_ver) {
        (Some(cur), Some(new)) => {
            if cur.major == new.major {
                (true, true, format!("major {} retained", cur.major))
            } else {
                (
                    true,
                    false,
                    format!(
                        "major bump {} -> {} may be breaking (adapter range)",
                        cur.major, new.major
                    ),
                )
            }
        }
        (None, Some(new)) => {
            let compat = new.major >= 1 || new.major == 0 && new.minor < 1;
            if compat {
                (
                    false,
                    true,
                    "no current version, assuming new is compatible".to_owned(),
                )
            } else {
                (
                    false,
                    false,
                    format!("no current version, new {new} is pre-stable"),
                )
            }
        }
        _ => (
            false,
            false,
            "version parse failed, assuming incompatibility".to_owned(),
        ),
    }
}

fn fetch_available_version(
    entry: &InstallCatalogEntry,
    method: &InstallMethodKind,
    detect_opts: &DetectOptions,
    injected_available: Option<&str>,
) -> Option<String> {
    if let Some(v) = injected_available {
        if v.is_empty() {
            return None;
        }
        return Some(v.to_owned());
    }
    let method_entry = entry.methods.iter().find(|m| &m.kind == method)?;
    let exec_opts = ExecuteOpts {
        timeout: Some(PROBE_TIMEOUT),
        cwd: None,
        env: minimal_env_vars(),
        env_remove: Vec::new(),
        clear_env: true,
        output_limit: Some(256 * 1024),
        redact: false,
    };
    let (executable, args) = availability_argv(method, &method_entry.package_name);
    let out = detect_opts
        .runner()
        .run(executable, &args, &exec_opts)
        .ok()?;
    if !out.success {
        return None;
    }
    match method {
        // npm view prints a JSON string; mise prints one version per line.
        InstallMethodKind::Npm => {
            let trimmed = out.stdout.trim().trim_matches('"').trim().to_owned();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        InstallMethodKind::Mise => out
            .stdout
            .lines()
            .last()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .and_then(|s| extract_version(&s).or(Some(s))),
        InstallMethodKind::Direct | InstallMethodKind::External => None,
        _ => extract_version(&out.stdout),
    }
    .filter(|s| !s.contains('\0'))
    .map(|v| {
        let line = v.lines().next().unwrap_or(&v).trim().to_owned();
        if line.len() > 64 {
            let mut end = 64;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            line.get(0..end).unwrap_or(&line).to_owned()
        } else {
            line
        }
    })
}

/// Plan, never run, an update for `harness` (PKG-07): through a method a
/// listing or a receipt proves, else the vendor's own updater, else a typed refusal.
#[expect(
    clippy::too_many_lines,
    reason = "each PKG step runs as one verify/probe/plan flow; splitting scatters the transaction state"
)]
pub fn plan_update(
    harness: &HarnessId,
    detect_opts: &DetectOptions,
    registry: Option<&Registry>,
    explicit_accept: bool,
    injected_available: Option<&str>,
    home: &Path,
) -> Result<UpdatePlan, CoreError> {
    let catalog = InstallCatalog::embedded()?;
    let entry = catalog.get(harness).ok_or_else(|| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("harness `{harness}` not in install catalog"),
    })?;

    let detections = detect_all_for_entry(entry, detect_opts);
    let best = select_best_detection(&detections).ok_or_else(|| CoreError::Verification {
        path: PathBuf::from(harness.as_str()),
        kind: "detect".to_owned(),
        reason: format!("`{harness}` is not installed: detection found no executable to update"),
    })?;
    let (current_version, current_path) = (best.version.clone(), Some(best.path.clone()));

    let (route, method, method_entry, command_preview) =
        match resolve_provenance(entry, home, harness, best)? {
            Provenance::Method { method, .. } => {
                let method_entry =
                    entry
                        .methods
                        .iter()
                        .find(|m| m.kind == method)
                        .ok_or_else(|| CoreError::Validation {
                            field: "method".to_owned(),
                            reason: format!("method `{method}` not in catalog for `{harness}`"),
                        })?;
                let preview = match method {
                    InstallMethodKind::Npm
                    | InstallMethodKind::Homebrew
                    | InstallMethodKind::HomebrewCask
                    | InstallMethodKind::Cargo
                    | InstallMethodKind::Pipx
                    | InstallMethodKind::Uv => {
                        crate::toride_bridge::preview_update(entry, &method)?
                    }
                    InstallMethodKind::Mise => CommandTokens {
                        executable: "mise".to_owned(),
                        args: vec!["upgrade".to_owned(), method_entry.package_name.clone()],
                    },
                    InstallMethodKind::Direct | InstallMethodKind::External => CommandTokens {
                        executable: "open".to_owned(),
                        args: vec![entry.docs.clone()],
                    },
                };
                (UpdateRoute::Method, method, method_entry, preview)
            }
            Provenance::VendorUpdater { self_update } => {
                // Only the detection's own path is ever run, and only absolute.
                if !best.path.is_absolute() {
                    return Err(CoreError::InstallProvenanceUnknown {
                        harness: harness.as_str().to_owned(),
                        path: Some(best.path.clone()),
                        reason: format!(
                            "found by `{}` at a relative path, so the vendor updater cannot \
                             be run by absolute path",
                            best.source
                        ),
                        instructions: format!(
                            "update it the way it was installed, see {}",
                            entry.docs
                        ),
                    });
                }
                let method_entry = entry
                    .methods
                    .iter()
                    .find(|m| {
                        !matches!(
                            m.kind,
                            InstallMethodKind::Direct | InstallMethodKind::External
                        )
                    })
                    .or_else(|| entry.methods.first())
                    .ok_or_else(|| CoreError::Validation {
                        field: "methods".to_owned(),
                        reason: format!("`{harness}` declares no install method"),
                    })?;
                (
                    UpdateRoute::VendorUpdater,
                    method_entry.kind.clone(),
                    method_entry,
                    CommandTokens {
                        executable: best.path.to_string_lossy().into_owned(),
                        args: self_update.args,
                    },
                )
            }
            Provenance::None => {
                return Err(CoreError::InstallProvenanceUnknown {
                    harness: harness.as_str().to_owned(),
                    path: Some(best.path.clone()),
                    reason: format!(
                        "found by `{}` and no install receipt names it, so no package manager \
                         may update it",
                        best.source
                    ),
                    instructions: format!("update it the way it was installed, see {}", entry.docs),
                });
            }
        };
    command_preview.validate()?;

    let available_version =
        fetch_available_version(entry, &method, detect_opts, injected_available);

    let mut compat_impacts = Vec::new();
    let catalog_entry = harness_catalog::find_by_id(harness.as_str());
    let support_note = catalog_entry.map_or("unknown harness".to_owned(), |e| {
        format!("{} support: {}", e.display_name, e.support)
    });
    // The vendor route takes the registry's answer as a reference only: the
    // vendor publishes minutes apart from the registry, and its updater
    // alone decides the target, so that answer never blocks the update.
    let vendor_reference = |unknown: &str| {
        (
            true,
            true,
            format!("vendor updater picks the target; registry says {unknown}"),
        )
    };
    let compat = |unknown: &str| match available_version.as_deref() {
        Some(avail) if route == UpdateRoute::Method => {
            update_compat_for_versions(current_version.as_deref(), avail)
        }
        Some(avail) => {
            let (_, _, reference) = update_compat_for_versions(current_version.as_deref(), avail);
            (
                true,
                true,
                format!("vendor updater picks the target; registry says {reference}"),
            )
        }
        None if route == UpdateRoute::VendorUpdater => vendor_reference("nothing"),
        None => (false, false, unknown.to_owned()),
    };
    let (cur_compat, new_compat, reason) =
        compat("available version unknown, cannot assess compat");
    if let Some(reg) = registry {
        for inst in reg.instances() {
            if inst.harness.as_str() != harness.as_str() {
                continue;
            }
            let inst_name = inst.name.as_str().to_owned();
            let (_c, n, r) = compat("available version unknown");
            compat_impacts.push(CompatImpact {
                instance: inst_name,
                harness: harness.as_str().to_owned(),
                current_compatible: cur_compat,
                new_compatible: n,
                reason: format!("{support_note}; {r}"),
            });
        }
    }
    // With no recorded instances, surface harness-level compat so callers
    // still see the blocking signal.
    if compat_impacts.is_empty() {
        compat_impacts.push(CompatImpact {
            instance: "<harness>".to_owned(),
            harness: harness.as_str().to_owned(),
            current_compatible: cur_compat,
            new_compatible: new_compat,
            reason: format!("{support_note}; {reason}"),
        });
    }

    // Unknown availability is an unprovable update: it blocks exactly like a
    // known-incompatible one unless the caller explicitly accepted.
    let blocked = !explicit_accept && compat_impacts.iter().any(|c| !c.new_compatible);
    let blocked_reason = if blocked {
        Some(match available_version.as_deref() {
            Some(avail) => format!(
                "update to `{avail}` is outside adapter range (major bump or pre-stable); \
                 re-run with explicit accept to proceed"
            ),
            None => "available version unknown, cannot assess compatibility; \
                     re-run with explicit accept to proceed"
                .to_owned(),
        })
    } else {
        None
    };

    Ok(UpdatePlan {
        harness: harness.as_str().to_owned(),
        route,
        method,
        package_name: method_entry.package_name.clone(),
        current_version,
        current_path,
        available_version,
        command_preview,
        requires_network: true,
        requires_admin: entry.requires_admin,
        compat_impacts,
        blocked,
        blocked_reason,
        docs: entry.docs.clone(),
        state: PlanState::Preview,
    })
}

/// How a detection was installed, when its source says. An app bundle on disk
/// says nothing: it may have been downloaded by hand, so it proves no cask.
fn detection_source_to_method(source: &DetectionSource) -> Option<InstallMethodKind> {
    match source {
        DetectionSource::MiseShim | DetectionSource::MiseManaged => Some(InstallMethodKind::Mise),
        DetectionSource::Homebrew => Some(InstallMethodKind::Homebrew),
        DetectionSource::HomebrewCask => Some(InstallMethodKind::HomebrewCask),
        DetectionSource::Npm => Some(InstallMethodKind::Npm),
        DetectionSource::Cargo => Some(InstallMethodKind::Cargo),
        DetectionSource::Pipx => Some(InstallMethodKind::Pipx),
        DetectionSource::Uv => Some(InstallMethodKind::Uv),
        DetectionSource::AppBundle
        | DetectionSource::Path
        | DetectionSource::ConfiguredBinary
        | DetectionSource::SystemPackage => None,
    }
}

/// How a detected binary is proven to have been installed. `Method` carries
/// the superai receipt for that exact binary when one exists.
enum Provenance {
    Method {
        method: InstallMethodKind,
        receipt: Option<InstallReceipt>,
    },
    /// No manager is proven, but the binary sits where the vendor's own
    /// installer puts it, so the vendor's updater may run. Never a receipt.
    VendorUpdater {
        self_update: crate::install_catalog::SelfUpdate,
    },
    /// No manager is proven, so none may touch the binary.
    None,
}

/// A manager listing outranks the receipt, the receipt outranks the path
/// shape, and the shape is only a guess: it never overrides either proof.
fn resolve_provenance(
    entry: &InstallCatalogEntry,
    home: &Path,
    harness: &HarnessId,
    detection: &Detection,
) -> Result<Provenance, CoreError> {
    let by_listing = std::iter::once(&detection.source)
        .chain(detection.also_found_by.iter())
        .find_map(detection_source_to_method);
    // A listing outranks receipts, so their disagreement cannot refuse here.
    let receipt = match receipt_for_path(home, harness, &detection.path) {
        Ok(receipt) => receipt,
        Err(CoreError::AmbiguousOwnership { .. }) if by_listing.is_some() => None,
        Err(error) => return Err(error),
    };
    let by_receipt = receipt.as_ref().map(|r| r.method.clone());
    Ok(match by_listing.or(by_receipt) {
        Some(method) => Provenance::Method { method, receipt },
        None => match crate::install_catalog::self_update_for_path(entry, &detection.path)
            .filter(|self_update| self_update.executable == detection.executable)
        {
            Some(self_update) => Provenance::VendorUpdater {
                self_update: self_update.clone(),
            },
            None => Provenance::None,
        },
    })
}

/// How `detection` was installed, or the typed refusal that says to `verb`
/// the harness the way it was installed. A vendor updater is no method, so
/// it never lets a package manager at the binary.
fn require_provenance(
    entry: &InstallCatalogEntry,
    home: &Path,
    harness: &HarnessId,
    detection: &Detection,
    verb: &str,
) -> Result<(InstallMethodKind, Option<InstallReceipt>), CoreError> {
    let proven = resolve_provenance(entry, home, harness, detection)?;
    let Provenance::Method { method, receipt } = proven else {
        return Err(CoreError::InstallProvenanceUnknown {
            harness: harness.as_str().to_owned(),
            path: Some(detection.path.clone()),
            reason: format!(
                "found by `{}` and no install receipt names it, so no package manager may \
                 {verb} it",
                detection.source
            ),
            instructions: format!("{verb} it the way it was installed, see {}", entry.docs),
        });
    };
    Ok((method, receipt))
}

/// Fresh detection and its proven provenance, for an executor re-proving a plan.
fn reprove_plan(
    entry: &InstallCatalogEntry,
    home: &Path,
    harness: &HarnessId,
    detect_opts: &DetectOptions,
    detect_reason: String,
) -> Result<(Detection, Provenance), CoreError> {
    let detections = detect_all_for_entry(entry, detect_opts);
    let best = select_best_detection(&detections)
        .ok_or_else(|| CoreError::Verification {
            path: PathBuf::from(harness.as_str()),
            kind: "detect".to_owned(),
            reason: detect_reason,
        })?
        .clone();
    let proven = resolve_provenance(entry, home, harness, &best)?;
    Ok((best, proven))
}

fn provenance_mismatch(
    entry: &InstallCatalogEntry,
    harness: &str,
    path: &Path,
    verb: &str,
    reason: String,
) -> CoreError {
    CoreError::InstallProvenanceUnknown {
        harness: harness.to_owned(),
        path: Some(path.to_path_buf()),
        reason,
        instructions: format!("{verb} it the way it was installed, see {}", entry.docs),
    }
}

/// The preview a proven method route must carry, as the planners build it.
fn expected_update_preview(
    entry: &InstallCatalogEntry,
    plan: &UpdatePlan,
) -> Result<CommandTokens, CoreError> {
    match plan.method {
        InstallMethodKind::Npm
        | InstallMethodKind::Homebrew
        | InstallMethodKind::HomebrewCask
        | InstallMethodKind::Cargo
        | InstallMethodKind::Pipx
        | InstallMethodKind::Uv => crate::toride_bridge::preview_update(entry, &plan.method),
        InstallMethodKind::Mise => {
            let package = entry
                .methods
                .iter()
                .find(|m| m.kind == plan.method)
                .map(|m| m.package_name.clone())
                .ok_or_else(|| CoreError::Validation {
                    field: "method".to_owned(),
                    reason: format!(
                        "method `{}` not in catalog for `{}`",
                        plan.method, plan.harness
                    ),
                })?;
            Ok(CommandTokens {
                executable: "mise".to_owned(),
                args: vec!["upgrade".to_owned(), package],
            })
        }
        InstallMethodKind::Direct | InstallMethodKind::External => Ok(CommandTokens {
            executable: "open".to_owned(),
            args: vec![entry.docs.clone()],
        }),
    }
}

/// The preview a proven uninstall must carry, as the planner builds it.
fn expected_uninstall_preview(
    entry: &InstallCatalogEntry,
    plan: &UninstallPlan,
) -> Result<CommandTokens, CoreError> {
    match plan.preflight.method {
        InstallMethodKind::Npm
        | InstallMethodKind::Homebrew
        | InstallMethodKind::HomebrewCask
        | InstallMethodKind::Cargo
        | InstallMethodKind::Pipx
        | InstallMethodKind::Uv => crate::toride_bridge::preview_uninstall(
            entry,
            &plan.preflight.method,
            HostPlatform::current(),
        ),
        InstallMethodKind::Mise => {
            let package = entry
                .methods
                .iter()
                .find(|m| m.kind == plan.preflight.method)
                .map(|m| m.package_name.clone())
                .ok_or_else(|| CoreError::Validation {
                    field: "method".to_owned(),
                    reason: format!(
                        "method `{}` not in catalog for `{}`",
                        plan.preflight.method, plan.preflight.harness
                    ),
                })?;
            if package != plan.preflight.package_id {
                return Err(CoreError::Validation {
                    field: "package_id".to_owned(),
                    reason: format!(
                        "plan package_id `{}` does not match the catalog package `{package}` for `{}`",
                        plan.preflight.package_id, plan.preflight.harness
                    ),
                });
            }
            Ok(CommandTokens {
                executable: "mise".to_owned(),
                args: vec!["uninstall".to_owned(), package],
            })
        }
        InstallMethodKind::Direct | InstallMethodKind::External => Ok(CommandTokens {
            executable: "open".to_owned(),
            args: vec![entry.docs.clone()],
        }),
    }
}

/// Re-prove an update plan against the binary as it is now: route, method,
/// path and preview must be the proven ones, or nothing runs.
fn reprove_update_plan(
    entry: &InstallCatalogEntry,
    home: &Path,
    harness: &HarnessId,
    detect_opts: &DetectOptions,
    plan: &UpdatePlan,
    explicit_accept: bool,
) -> Result<Detection, CoreError> {
    let (best, proven) = reprove_plan(
        entry,
        home,
        harness,
        detect_opts,
        format!("`{harness}` is not installed: detection found no executable to update"),
    )?;
    let mismatch =
        |reason: String| provenance_mismatch(entry, &plan.harness, &best.path, "update", reason);
    match (&proven, plan.route) {
        (Provenance::Method { method, .. }, UpdateRoute::Method) if *method == plan.method => {}
        (Provenance::VendorUpdater { .. }, UpdateRoute::VendorUpdater) => {}
        (Provenance::Method { method, .. }, _) => {
            return Err(mismatch(format!(
                "plan names method `{}` but the binary is proven `{method}`; re-plan the update",
                plan.method
            )));
        }
        (Provenance::VendorUpdater { .. }, _) => {
            return Err(mismatch(
                "plan takes a package-manager route but the binary is proven to self-update; re-plan the update"
                    .to_owned(),
            ));
        }
        (Provenance::None, _) => {
            return Err(mismatch(format!(
                "found by `{}` and no install receipt names it, so no package manager may update it",
                best.source
            )));
        }
    }
    if let Some(planned) = &plan.current_path
        && !same_binary_path(planned, &best.path)
    {
        return Err(mismatch(format!(
            "plan names {} but the detected binary is {}",
            planned.display(),
            best.path.display()
        )));
    }
    if plan.route == UpdateRoute::Method {
        let expected = expected_update_preview(entry, plan)?;
        if expected != plan.command_preview {
            return Err(CoreError::Validation {
                field: "command_preview".to_owned(),
                reason: "plan preview does not match the proven method; re-plan the update"
                    .to_owned(),
            });
        }
    }
    let impacts_blocked = plan.compat_impacts.iter().any(|c| !c.new_compatible);
    if impacts_blocked && !explicit_accept {
        return Err(CoreError::Validation {
            field: "update".to_owned(),
            reason: plan.blocked_reason.clone().unwrap_or_else(|| {
                "update blocked due to adapter incompatibility; explicit accept required".to_owned()
            }),
        });
    }
    Ok(best)
}

/// Re-prove an uninstall plan against the binary as it is now: method, path
/// and preview must be the proven ones, or nothing runs.
fn reprove_uninstall_plan(
    entry: &InstallCatalogEntry,
    home: &Path,
    harness: &HarnessId,
    detect_opts: &DetectOptions,
    plan: &UninstallPlan,
) -> Result<Detection, CoreError> {
    let (best, proven) = reprove_plan(
        entry,
        home,
        harness,
        detect_opts,
        format!("no installed binary found for `{harness}` to uninstall"),
    )?;
    let mismatch = |reason: String| {
        provenance_mismatch(
            entry,
            &plan.preflight.harness,
            &best.path,
            "uninstall",
            reason,
        )
    };
    match &proven {
        Provenance::Method { method, .. } if *method == plan.preflight.method => {}
        Provenance::Method { method, .. } => {
            return Err(mismatch(format!(
                "plan names method `{}` but the binary is proven `{method}`; re-plan the uninstall",
                plan.preflight.method
            )));
        }
        Provenance::VendorUpdater { .. } => {
            return Err(mismatch(
                "the binary is proven to self-update, so no package manager may uninstall it"
                    .to_owned(),
            ));
        }
        Provenance::None => {
            return Err(mismatch(format!(
                "found by `{}` and no install receipt names it, so no package manager may uninstall it",
                best.source
            )));
        }
    }
    if !same_binary_path(&plan.preflight.path, &best.path) {
        return Err(mismatch(format!(
            "plan names {} but the detected binary is {}",
            plan.preflight.path.display(),
            best.path.display()
        )));
    }
    let expected = expected_uninstall_preview(entry, plan)?;
    if expected != plan.command_preview {
        return Err(CoreError::Validation {
            field: "command_preview".to_owned(),
            reason: "plan preview does not match the proven method; re-plan the uninstall"
                .to_owned(),
        });
    }
    Ok(best)
}

/// What an executed update did (PKG-07).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateOutcome {
    /// The installed version did not change: a method route ran no update
    /// command because it satisfies the available one, or the vendor updater ran.
    AlreadyUpToDate {
        /// The installed version, unchanged.
        version: String,
    },
    /// The update command ran and the binary now proves a version the
    /// available one admits, or on the vendor route a higher one than before.
    Updated {
        /// Version detected before the command, when a probe reported one.
        from: Option<String>,
        /// Version verified after the command.
        to: String,
    },
}

#[derive(Debug, Default)]
struct BridgeRunner {
    bridge: TorideBridge,
}

impl ProcessRunner for BridgeRunner {
    fn run(
        &self,
        executable: &str,
        args: &[String],
        opts: &ExecuteOpts,
    ) -> Result<ProcessOutput, CoreError> {
        // The previewed tokens for the six kinds are toride-generated argv;
        // the bridge routes them through backend update under its posture.
        if let Some(routed) = self.bridge.update_by_argv(executable, args, opts.redact) {
            return routed;
        }
        run_command(executable, args, opts)
    }
}

/// The version of the best-detected binary, cleaned; `None` when nothing is
/// detected or no probe reported a version.
fn detected_version(entry: &InstallCatalogEntry, detect_opts: &DetectOptions) -> Option<String> {
    select_best_detection(&detect_all_for_entry(entry, detect_opts))
        .and_then(|d| d.version.as_deref())
        .map(|raw| extract_version(raw).unwrap_or_else(|| raw.to_owned()))
}

/// Execute an update plan (PKG-07) past the elevation, confirmation, block and
/// external/direct (PKG-10) guards; a method route runs nothing when already current.
pub fn execute_update(
    plan: &UpdatePlan,
    detect_opts: &DetectOptions,
    explicit_accept: bool,
    redact: bool,
    home: &Path,
) -> Result<UpdateOutcome, CoreError> {
    execute_update_with_runner(
        plan,
        detect_opts,
        explicit_accept,
        redact,
        home,
        &BridgeRunner::default(),
    )
}

/// [`execute_update`] with an injected [`ProcessRunner`]: the
/// hermetic entry tests use so no real package manager executes.
pub fn execute_update_with_runner(
    plan: &UpdatePlan,
    detect_opts: &DetectOptions,
    explicit_accept: bool,
    redact: bool,
    home: &Path,
    runner: &dyn ProcessRunner,
) -> Result<UpdateOutcome, CoreError> {
    refuse_elevation(&plan.harness, "update", plan.requires_admin, &plan.docs)?;
    let entry = catalog_entry(&plan.harness)?;
    execute_update_for_entry(
        plan,
        entry,
        detect_opts,
        explicit_accept,
        redact,
        home,
        runner,
    )
}

/// [`execute_update_with_runner`] over the catalog entry.
#[expect(
    clippy::too_many_arguments,
    reason = "executor inputs are flat by design"
)]
fn execute_update_for_entry(
    plan: &UpdatePlan,
    entry: &InstallCatalogEntry,
    detect_opts: &DetectOptions,
    explicit_accept: bool,
    redact: bool,
    home: &Path,
    runner: &dyn ProcessRunner,
) -> Result<UpdateOutcome, CoreError> {
    refuse_elevation(&plan.harness, "update", entry.requires_admin, &entry.docs)?;
    refuse_preview(&plan.harness, "update", plan.state)?;
    if plan.blocked && !explicit_accept {
        return Err(CoreError::Validation {
            field: "update".to_owned(),
            reason: plan.blocked_reason.clone().unwrap_or_else(|| {
                "update blocked due to adapter incompatibility; explicit accept required".to_owned()
            }),
        });
    }
    plan.command_preview.validate()?;
    // PKG-10: external/manual methods are a typed state, not a fake `echo`
    // command the executor could trip over.
    if plan.route == UpdateRoute::Method
        && matches!(
            plan.method,
            InstallMethodKind::External | InstallMethodKind::Direct
        )
    {
        return Err(CoreError::ExternalInstallRequired {
            harness: plan.harness.clone(),
            instructions: format!(
                "manual update required for method `{}`; see {}",
                plan.method, plan.docs
            ),
        });
    }
    let harness = HarnessId::new(&plan.harness).map_err(|e| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("invalid harness in plan: {e}"),
    })?;
    let best = reprove_update_plan(entry, home, &harness, detect_opts, plan, explicit_accept)?;
    let from = best
        .version
        .as_deref()
        .map(|raw| extract_version(raw).unwrap_or_else(|| raw.to_owned()));
    if plan.route == UpdateRoute::VendorUpdater {
        return execute_vendor_update(plan, entry, from, detect_opts, redact, runner);
    }
    if let (Some(available), Some(current)) = (plan.available_version.as_deref(), from.as_deref())
        && !is_channel(available.trim())
        && version_satisfies(available, current)
    {
        return Ok(UpdateOutcome::AlreadyUpToDate {
            version: current.to_owned(),
        });
    }
    let out = runner.run(
        &plan.command_preview.executable,
        &plan.command_preview.args,
        &structured_opts(redact),
    )?;
    if !out.success {
        let display = display_command(
            &plan.command_preview.executable,
            &plan.command_preview.args,
            redact,
        );
        return Err(CoreError::Verification {
            path: plan
                .current_path
                .clone()
                .unwrap_or_else(|| PathBuf::from(&plan.harness)),
            kind: "update_exit".to_owned(),
            reason: format!(
                "update command `{display}` failed with {:?}: {}",
                out.exit_code,
                out.stderr.trim()
            ),
        });
    }
    let to = verify_post_update(plan, entry, detect_opts)?;
    Ok(UpdateOutcome::Updated { from, to })
}

/// The pre-update version a vendor run may start from: present and strict
/// semver, or the run refuses before dispatch.
fn vendor_current_version(
    plan: &UpdatePlan,
    target: &Path,
    from: Option<String>,
) -> Result<(String, semver::Version), CoreError> {
    let Some(previous) = from else {
        return Err(CoreError::Verification {
            path: target.to_path_buf(),
            kind: "version".to_owned(),
            reason: format!(
                "pre-update version probe failed for `{}` at {}",
                plan.harness,
                target.display()
            ),
        });
    };
    let Some(previous_ver) = parse_semver(&previous) else {
        return Err(CoreError::Verification {
            path: target.to_path_buf(),
            kind: "version".to_owned(),
            reason: format!("pre-update version `{previous}` is not a valid semver"),
        });
    };
    Ok((previous, previous_ver))
}

/// The vendor-updater route: the installed binary, by absolute path, under
/// the process rules, with no receipt written. The post-check re-reads the
/// binary: equal is already current, lower is a downgrade, and an unreadable
/// version is a failure. The registry's answer is not required here.
fn execute_vendor_update(
    plan: &UpdatePlan,
    entry: &InstallCatalogEntry,
    from: Option<String>,
    detect_opts: &DetectOptions,
    redact: bool,
    runner: &dyn ProcessRunner,
) -> Result<UpdateOutcome, CoreError> {
    // Only the detected binary may run: absolute, and the one the catalog
    // says self-updates. A plan is data, so this is re-proved here.
    let target = plan.current_path.as_deref().filter(|p| p.is_absolute());
    let Some(target) = target else {
        return Err(CoreError::InstallProvenanceUnknown {
            harness: plan.harness.clone(),
            path: plan.current_path.clone(),
            reason: "the vendor updater runs only the detected binary by absolute path".to_owned(),
            instructions: format!("update it the way it was installed, see {}", plan.docs),
        });
    };
    if plan.command_preview.executable != target.to_string_lossy() {
        return Err(CoreError::Validation {
            field: "update".to_owned(),
            reason: "vendor update must run the detected binary itself".to_owned(),
        });
    }
    let Some(self_update) = crate::install_catalog::self_update_for_path(entry, target) else {
        return Err(CoreError::InstallProvenanceUnknown {
            harness: plan.harness.clone(),
            path: plan.current_path.clone(),
            reason: format!(
                "{} does not sit where `{}`'s own installer puts it",
                target.display(),
                entry.harness
            ),
            instructions: format!("update it the way it was installed, see {}", plan.docs),
        });
    };
    if plan.command_preview.args != self_update.args {
        return Err(CoreError::Validation {
            field: "update".to_owned(),
            reason: "vendor update arguments must be the catalog's".to_owned(),
        });
    }
    // The current version is in hand before dispatch, so an unknown or
    // unparsable one refuses here rather than after the updater ran.
    let (previous, prev_ver) = vendor_current_version(plan, target, from)?;
    if let Some(available) = plan.available_version.as_deref()
        && let Some(avail_ver) = parse_semver(available)
        && prev_ver == avail_ver
    {
        return Ok(UpdateOutcome::AlreadyUpToDate { version: previous });
    }
    let out = runner.run(
        &plan.command_preview.executable,
        &plan.command_preview.args,
        &structured_opts(redact),
    )?;
    if !out.success {
        let display = display_command(
            &plan.command_preview.executable,
            &plan.command_preview.args,
            redact,
        );
        return Err(CoreError::Verification {
            path: target.to_path_buf(),
            kind: "update_exit".to_owned(),
            reason: format!(
                "update command `{display}` failed with {:?}: {}",
                out.exit_code,
                out.stderr.trim()
            ),
        });
    }
    let probed = detected_version(entry, detect_opts).ok_or_else(|| CoreError::Verification {
        path: target.to_path_buf(),
        kind: "version".to_owned(),
        reason: format!(
            "post-update version probe failed for `{}` at {}",
            plan.harness,
            target.display()
        ),
    })?;
    let probed_ver = parse_semver(&probed).ok_or_else(|| CoreError::Verification {
        path: target.to_path_buf(),
        kind: "version".to_owned(),
        reason: format!("post-update version `{probed}` is not a valid semver"),
    })?;
    match probed_ver.cmp(&prev_ver) {
        std::cmp::Ordering::Greater => Ok(UpdateOutcome::Updated {
            from: Some(previous),
            to: probed,
        }),
        std::cmp::Ordering::Equal => Ok(UpdateOutcome::AlreadyUpToDate { version: probed }),
        std::cmp::Ordering::Less => Err(CoreError::Verification {
            path: target.to_path_buf(),
            kind: "version".to_owned(),
            reason: format!("post-update version `{probed}` is a downgrade from `{previous}`"),
        }),
    }
}

/// Parse one detected version strictly so unparsable strings fail closed
/// instead of being compared as caret ranges.
fn parse_semver(raw: &str) -> Option<semver::Version> {
    let trimmed = raw.trim();
    let clean = trimmed.strip_prefix('v').unwrap_or(trimmed).trim();
    semver::Version::parse(clean).ok()
}

/// The strict post-update check (PKG-07): no detection, no detected version
/// or no expected version is a typed failure. Returns the verified version.
fn verify_post_update(
    plan: &UpdatePlan,
    entry: &InstallCatalogEntry,
    detect_opts: &DetectOptions,
) -> Result<String, CoreError> {
    let post = detect_all_for_entry(entry, detect_opts);
    let best = select_best_detection(&post).ok_or_else(|| CoreError::Verification {
        path: plan
            .current_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(&plan.harness)),
        kind: "version".to_owned(),
        reason: format!(
            "post-update detection found no executable for `{}`",
            plan.harness
        ),
    })?;
    let expected = plan
        .available_version
        .as_deref()
        .ok_or_else(|| CoreError::Verification {
            path: best.path.clone(),
            kind: "version".to_owned(),
            reason: "post-update expected version unknown; the update outcome cannot be \
                     verified"
                .to_owned(),
        })?;
    match best.version.as_deref() {
        Some(detected) => {
            let det_clean = extract_version(detected).unwrap_or_else(|| detected.to_owned());
            if det_clean.is_empty() {
                return Err(CoreError::Verification {
                    path: best.path.clone(),
                    kind: "version".to_owned(),
                    reason: format!("post-update version empty (expected {expected})"),
                });
            }
            if !version_satisfies(expected, &det_clean) {
                return Err(CoreError::Verification {
                    path: best.path.clone(),
                    kind: "version".to_owned(),
                    reason: format!(
                        "post-update version `{det_clean}` does not satisfy \
                         expected available `{expected}`"
                    ),
                });
            }
            Ok(det_clean)
        }
        None => Err(CoreError::Verification {
            path: best.path.clone(),
            kind: "version".to_owned(),
            reason: format!("post-update version probe failed (expected {expected})"),
        }),
    }
}

/// Read-only instance revalidation after a binary update (PKG-07): per
/// instance, is it still compatible; no registry mutation, no config writes.
pub fn revalidate_instances_after_update(
    harness: &HarnessId,
    registry: Option<&Registry>,
    detect_opts: &DetectOptions,
) -> Vec<CompatImpact> {
    let Ok(catalog) = InstallCatalog::embedded() else {
        return Vec::new();
    };
    let Some(entry) = catalog.get(harness) else {
        return Vec::new();
    };
    let post = detect_all_for_entry(entry, detect_opts);
    let current_version = select_best_detection(&post).and_then(|d| d.version.clone());
    let support_note = harness_catalog::find_by_id(harness.as_str()).map_or_else(
        || "unknown harness".to_owned(),
        |e| format!("{} support: {}", e.display_name, e.support),
    );
    let mut impacts = Vec::new();
    if let Some(reg) = registry {
        for inst in reg.instances() {
            if inst.harness.as_str() != harness.as_str() {
                continue;
            }
            let avail = current_version.as_deref().unwrap_or("unknown");
            let (cur_compat, new_compat, reason) =
                update_compat_for_versions(current_version.as_deref(), avail);
            impacts.push(CompatImpact {
                instance: inst.name.as_str().to_owned(),
                harness: harness.as_str().to_owned(),
                current_compatible: cur_compat,
                new_compatible: new_compat,
                reason: format!("{support_note}; {reason}"),
            });
        }
    }
    impacts
}

/// Preflight for uninstall (PKG-08).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UninstallPreflight {
    /// Harness to uninstall.
    pub harness: String,
    /// Exact package identifier.
    pub package_id: String,
    /// Method the binary is proven to have been installed by.
    pub method: InstallMethodKind,
    /// Exact path to the binary (winning detection).
    pub path: PathBuf,
    /// All detected paths for this harness (for shared checks).
    pub all_paths: Vec<PathBuf>,
    /// Instance names referencing this binary/harness.
    pub referencing_instances: Vec<String>,
    /// Wrapper paths referencing this binary (if any).
    pub referencing_wrappers: Vec<PathBuf>,
    /// Whether the binary is shared (multiple detections or multiple instances).
    pub shared: bool,
    /// PKG-08: a persisted install receipt for this exact binary proves superai
    /// performed this install.
    pub receipt: Option<InstallReceipt>,
    /// Paths that will be preserved (config/instances/wrappers/backups/templates/assets).
    pub preserved: Vec<PathBuf>,
}

/// Uninstall plan preview (PKG-08).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UninstallPlan {
    /// Preflight that produced this plan.
    pub preflight: UninstallPreflight,
    /// Exact uninstall command tokens.
    pub command_preview: CommandTokens,
    /// Whether the command requires network.
    pub requires_network: bool,
    /// Whether admin is required.
    pub requires_admin: bool,
    /// Documentation link.
    pub docs: String,
    /// Moved to `Confirmed` by [`confirm`](Self::confirm) alone. It travels
    /// in no serialized plan, so a plan read back from data must be confirmed
    /// again before an executor runs it.
    #[serde(skip)]
    pub state: PlanState,
}

impl UninstallPlan {
    /// Mark the plan as accepted after its preview was shown to the user.
    #[must_use]
    pub fn confirm(mut self) -> Self {
        self.state = PlanState::Confirmed;
        self
    }
}

fn preserved_paths_for(
    registry: Option<&Registry>,
    harness: &HarnessId,
    home: &Path,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(reg) = registry {
        for inst in reg.instances() {
            if inst.harness.as_str() == harness.as_str() {
                if let Ok(p) = inst.config_root.as_path().canonicalize() {
                    out.push(p);
                } else {
                    out.push(inst.config_root.as_path().to_path_buf());
                }
                if let Some(wrapper) = inst.wrapper.as_ref() {
                    out.push(wrapper.path.as_path().to_path_buf());
                }
            }
        }
    }
    out.push(home.join(".superai"));
    out.push(home.join(".superai/instances.json"));
    out.push(home.join(".superai/backups"));
    out.push(home.join(".superai/templates"));
    out.push(home.join(".superai/assets"));
    out.push(home.join(".superai/install_receipts"));
    out
}

/// Plan an uninstall with preflight (PKG-08): detection, the proven method,
/// referencing instances, shared check, receipt ownership; config is preserved.
pub fn plan_uninstall(
    harness: &HarnessId,
    detect_opts: &DetectOptions,
    registry: Option<&Registry>,
    home: &Path,
) -> Result<UninstallPlan, CoreError> {
    let catalog = InstallCatalog::embedded()?;
    let entry = catalog.get(harness).ok_or_else(|| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("harness `{harness}` not in catalog"),
    })?;
    let detections = detect_all_for_entry(entry, detect_opts);
    let best = select_best_detection(&detections).ok_or_else(|| CoreError::Verification {
        path: PathBuf::from(harness.as_str()),
        kind: "detect".to_owned(),
        reason: format!("no installed binary found for `{harness}` to uninstall"),
    })?;
    let all_paths: Vec<PathBuf> = detections.iter().map(|d| d.path.clone()).collect();

    let (method, receipt) = require_provenance(entry, home, harness, best, "uninstall")?;
    let package_id = entry
        .methods
        .iter()
        .find(|m| m.kind == method)
        .map_or_else(|| best.executable.clone(), |m| m.package_name.clone());

    let mut referencing_instances = Vec::new();
    let mut referencing_wrappers = Vec::new();
    if let Some(reg) = registry {
        for inst in reg.instances() {
            if inst.harness.as_str() == harness.as_str() {
                referencing_instances.push(inst.name.as_str().to_owned());
                if let Some(w) = inst.wrapper.as_ref() {
                    referencing_wrappers.push(w.path.as_path().to_path_buf());
                }
            }
        }
    }

    let shared = detections.len() > 1 || referencing_instances.len() > 1;

    let preserved = preserved_paths_for(registry, harness, home);

    let command_preview = match method {
        InstallMethodKind::Npm
        | InstallMethodKind::Homebrew
        | InstallMethodKind::HomebrewCask
        | InstallMethodKind::Cargo
        | InstallMethodKind::Pipx
        | InstallMethodKind::Uv => {
            crate::toride_bridge::preview_uninstall(entry, &method, HostPlatform::current())?
        }
        InstallMethodKind::Mise => CommandTokens {
            executable: "mise".to_owned(),
            args: vec!["uninstall".to_owned(), package_id.clone()],
        },
        InstallMethodKind::Direct | InstallMethodKind::External => CommandTokens {
            executable: "open".to_owned(),
            args: vec![entry.docs.clone()],
        },
    };
    command_preview.validate()?;

    let preflight = UninstallPreflight {
        harness: harness.as_str().to_owned(),
        package_id,
        method,
        path: best.path.clone(),
        all_paths,
        referencing_instances,
        referencing_wrappers,
        shared,
        receipt,
        preserved,
    };

    Ok(UninstallPlan {
        preflight,
        command_preview,
        requires_network: false,
        requires_admin: entry.requires_admin,
        docs: entry.docs.clone(),
        state: PlanState::Preview,
    })
}

/// Execute an uninstall plan (PKG-08): binary-only via the proven method; an
/// unconfirmed plan and an entry needing admin refuse; config, instances,
/// wrappers, backups, templates and assets are never deleted.
pub fn execute_uninstall(
    plan: &UninstallPlan,
    detect_opts: &DetectOptions,
    redact: bool,
    home: &Path,
) -> Result<ProcessOutput, CoreError> {
    execute_uninstall_with_bridge(plan, detect_opts, redact, home, &TorideBridge::new())
}

/// [`execute_uninstall`] over an injected bridge; tests route the six
/// package-manager kinds through a recording runner, never a real child.
fn execute_uninstall_with_bridge(
    plan: &UninstallPlan,
    detect_opts: &DetectOptions,
    redact: bool,
    home: &Path,
    bridge: &TorideBridge,
) -> Result<ProcessOutput, CoreError> {
    let harness = plan.preflight.harness.as_str();
    refuse_elevation(harness, "uninstall", plan.requires_admin, &plan.docs)?;
    let entry = catalog_entry(harness)?;
    execute_uninstall_for_entry(plan, entry, detect_opts, redact, home, bridge)
}

/// [`execute_uninstall_with_bridge`] over the catalog entry. The entry's own
/// claim to elevation is read here, since a plan is data.
fn execute_uninstall_for_entry(
    plan: &UninstallPlan,
    entry: &InstallCatalogEntry,
    detect_opts: &DetectOptions,
    redact: bool,
    home: &Path,
    bridge: &TorideBridge,
) -> Result<ProcessOutput, CoreError> {
    let harness = plan.preflight.harness.as_str();
    refuse_elevation(harness, "uninstall", entry.requires_admin, &entry.docs)?;
    refuse_preview(harness, "uninstall", plan.state)?;
    uninstall_preflight_guards(plan)?;
    plan.command_preview.validate()?;
    if matches!(
        plan.preflight.method,
        InstallMethodKind::Direct | InstallMethodKind::External
    ) {
        return Err(CoreError::ExternalInstallRequired {
            harness: plan.preflight.harness.clone(),
            instructions: format!(
                "manual uninstall required for method `{}`; see {}",
                plan.preflight.method, plan.docs
            ),
        });
    }
    let harness_id = HarnessId::new(harness).map_err(|e| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("invalid harness in plan: {e}"),
    })?;
    reprove_uninstall_plan(entry, home, &harness_id, detect_opts, plan)?;
    let out = match plan.preflight.method {
        InstallMethodKind::Npm
        | InstallMethodKind::Homebrew
        | InstallMethodKind::HomebrewCask
        | InstallMethodKind::Cargo
        | InstallMethodKind::Pipx
        | InstallMethodKind::Uv => bridge.uninstall(
            entry,
            &plan.preflight.method,
            redact,
            HostPlatform::current(),
        ),
        InstallMethodKind::Mise => {
            let out = detect_opts.runner().run(
                &plan.command_preview.executable,
                &plan.command_preview.args,
                &structured_opts(redact),
            )?;
            if !out.success {
                let display = display_command(
                    &plan.command_preview.executable,
                    &plan.command_preview.args,
                    redact,
                );
                return Err(CoreError::Verification {
                    path: plan.preflight.path.clone(),
                    kind: "uninstall_exit".to_owned(),
                    reason: format!(
                        "uninstall command `{display}` failed with {:?}: {}",
                        out.exit_code,
                        out.stderr.trim()
                    ),
                });
            }
            Ok(out)
        }
        InstallMethodKind::Direct | InstallMethodKind::External => {
            Err(CoreError::ExternalInstallRequired {
                harness: plan.preflight.harness.clone(),
                instructions: format!(
                    "manual uninstall required for method `{}`; see {}",
                    plan.preflight.method, plan.docs
                ),
            })
        }
    }?;
    remove_install_receipt(home, harness, &plan.preflight.method)?;
    Ok(out)
}

/// Remove the install receipt after a successful uninstall; missing is not an error.
fn remove_install_receipt(
    home: &Path,
    harness: &str,
    method: &InstallMethodKind,
) -> Result<(), CoreError> {
    drop(read_receipts_dir(home)?);
    let path = receipt_path(home, harness, method);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CoreError::InvalidPath {
            kind: "install_receipt".to_owned(),
            value: path.display().to_string(),
            reason: format!("cannot remove install receipt: {e}"),
        }),
    }
}

/// Safety guards (PKG-08) policing the mapped argv before any dispatch:
/// `rm`, and any argument naming a preserved path.
fn uninstall_preflight_guards(plan: &UninstallPlan) -> Result<(), CoreError> {
    if plan.command_preview.executable == "rm" {
        return Err(CoreError::Validation {
            field: "uninstall".to_owned(),
            reason: "uninstall must use native method, not `rm`".to_owned(),
        });
    }
    for preserved in &plan.preflight.preserved {
        let preserved_str = preserved.to_string_lossy().into_owned();
        if plan
            .command_preview
            .args
            .iter()
            .any(|a| a.contains(&preserved_str))
        {
            return Err(CoreError::Validation {
                field: "uninstall".to_owned(),
                reason: format!(
                    "uninstall command must not reference preserved path {}",
                    preserved.display()
                ),
            });
        }
    }
    Ok(())
}

/// PKG-08: mark affected instances binary-missing; stale absolute pins are
/// cleared through the registry's own update path. PATH pins clear at repair.
pub fn mark_instances_binary_missing(
    registry: &mut Registry,
    registry_path: &Path,
    harness: &HarnessId,
) -> Result<Vec<String>, CoreError> {
    let affected: Vec<String> = registry
        .instances()
        .iter()
        .filter(|inst| inst.harness.as_str() == harness.as_str())
        .filter_map(|inst| match &inst.binary {
            Some(crate::paths::ExecutableRef::Absolute(abs)) => {
                (!abs.as_path().exists()).then(|| inst.name.as_str().to_owned())
            }
            _ => None,
        })
        .collect();
    for name in &affected {
        let Some(mut updated) = registry.remove(name) else {
            continue;
        };
        updated.binary = None;
        registry.insert(updated)?;
    }
    if affected.is_empty() {
        return Ok(affected);
    }
    registry.store(registry_path)?;
    Ok(affected)
}

/// Execute an uninstall plan and mark affected instances binary-missing
/// (PKG-08 combined flow); returns output plus the marked instance names.
pub fn execute_uninstall_and_mark(
    plan: &UninstallPlan,
    detect_opts: &DetectOptions,
    redact: bool,
    home: &Path,
    registry: Option<(&mut Registry, &Path)>,
) -> Result<(ProcessOutput, Vec<String>), CoreError> {
    let out = execute_uninstall(plan, detect_opts, redact, home)?;
    let harness = HarnessId::new(&plan.preflight.harness).map_err(|e| CoreError::Validation {
        field: "harness".to_owned(),
        reason: format!("invalid harness in preflight: {e}"),
    })?;
    let mut marked = Vec::new();
    if let Some((registry, registry_path)) = registry {
        marked = mark_instances_binary_missing(registry, registry_path, &harness)?;
    }
    Ok((out, marked))
}

/// A user-selected exact binary pin (PKG-09).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryPin {
    /// The selected absolute executable path.
    pub path: PathBuf,
    /// Version detected for the selected binary, if probed.
    pub version: Option<String>,
    /// Other detections the selection shadows (ambiguity reporting).
    pub shadowed_alternatives: Vec<PathBuf>,
}

/// Select and pin one exact binary from `detections` (PKG-09): an unseen
/// path is a typed refusal, never an invented pin; returns the shadowed alternatives.
pub fn pin_exact_binary(detections: &[Detection], selected: &Path) -> Result<BinaryPin, CoreError> {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let selected_canon = canonical(selected);
    let chosen = detections
        .iter()
        .find(|d| d.path == selected || canonical(&d.path) == selected_canon)
        .ok_or_else(|| CoreError::InvalidPath {
            kind: "binary_pin".to_owned(),
            value: selected.display().to_string(),
            reason: format!(
                "selected binary is not among the detected installations: {}",
                detections
                    .iter()
                    .map(|d| d.path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })?;
    let shadowed_alternatives = detections
        .iter()
        .filter(|d| canonical(&d.path) != canonical(&chosen.path))
        .map(|d| d.path.clone())
        .collect();
    Ok(BinaryPin {
        path: chosen.path.clone(),
        version: chosen.version.clone(),
        shadowed_alternatives,
    })
}

/// The wrapper-executable reference for a pinned binary (PKG-09): wrapper
/// generation pins the exact absolute path the user selected.
pub fn pin_wrapper_executable(pin: &BinaryPin) -> Result<crate::paths::ExecutableRef, CoreError> {
    let abs =
        crate::paths::AbsolutePath::from_path(&pin.path).map_err(|e| CoreError::InvalidPath {
            kind: "binary_pin".to_owned(),
            value: pin.path.display().to_string(),
            reason: format!("pinned binary is not a valid absolute path: {e}"),
        })?;
    Ok(crate::paths::ExecutableRef::Absolute(abs))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::adapter::Adapter as _;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    fn make_temp_dir(prefix: &str) -> PathBuf {
        crate::test_util::temp_dir_unique(prefix)
    }

    /// Write a fake harness executable answering `--help` and `--version`.
    /// `#!/bin/sh` file, so this runs on unix only.
    #[cfg(unix)]
    fn write_help_exe(dir: &Path, name: &str) {
        let path = dir.join(name);
        let script = "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: my-harness --help\"; exit 0; fi\necho \"my-harness 1.2.3\"\n";
        fs::write(&path, script).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
    }

    /// Detection over one fake PATH dir and a fake HOME, with every manager
    /// probe off. The budget is wide: the full suite loads the machine.
    fn path_only_opts(path_dir: &Path, home: &Path) -> DetectOptions {
        DetectOptions {
            path_dirs: Some(vec![path_dir.to_path_buf()]),
            home_dir: Some(home.to_path_buf()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            probe_timeout: Duration::from_secs(30),
            ..Default::default()
        }
    }

    /// Execute opts a sealed probe carries for one injected PATH dir.
    #[cfg(unix)]
    fn sealed_probe_opts(path_dir: &Path) -> ExecuteOpts {
        ExecuteOpts {
            env: vec![("PATH".to_owned(), path_dir.to_string_lossy().into_owned())],
            ..ExecuteOpts::default()
        }
    }

    /// Fake harness executable that answers `--version` with `version`;
    /// returns its path.
    #[cfg(unix)]
    fn write_version_exe(dir: &Path, name: &str, version: &str) -> PathBuf {
        let path = dir.join(name);
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: {name} --help\"; exit 0; fi\necho \"{version}\"\n"
        );
        fs::write(&path, script).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// A superai receipt for an install of `package` through `method` that
    /// landed at `binary`.
    #[cfg(unix)]
    fn receipt_of(method: InstallMethodKind, package: &str, binary: &Path) -> InstallReceipt {
        InstallReceipt {
            method,
            package_id: package.to_owned(),
            executable: binary
                .file_name()
                .map_or_else(|| "codex".to_owned(), |n| n.to_string_lossy().into_owned()),
            version: "1.2.3".to_owned(),
            timestamp: "2026-08-26T00:00:00Z".to_owned(),
            path: binary.to_path_buf(),
        }
    }

    /// (`echo`-equivalent program, prefix args): unix ships a real `echo`
    /// binary; windows has none in PATH, so route through `cmd /C echo`.
    fn echo_program() -> (&'static str, Vec<String>) {
        #[cfg(unix)]
        {
            ("echo", Vec::new())
        }
        #[cfg(windows)]
        {
            ("cmd", vec!["/C".to_owned(), "echo".to_owned()])
        }
    }

    #[test]
    fn structured_opts_has_timeout_and_bound_and_minimal_env() {
        let opts = structured_opts(false);
        assert_eq!(opts.timeout, Some(EXEC_TIMEOUT));
        assert_eq!(opts.output_limit, Some(OUTPUT_LIMIT));
        assert!(opts.clear_env);
        assert!(
            opts.env
                .iter()
                .any(|(k, _)| k == "PATH" || k == "HOME" || k == "TMPDIR" || k == "LANG")
        );
        assert!(!opts.redact);
        let redacted_opts = structured_opts(true);
        assert!(redacted_opts.redact);
    }

    #[cfg(unix)]
    #[test]
    fn run_structured_no_shell_interpolation() {
        let token = "$(whoami) && echo pwned | cat".to_owned();
        let out = run_command(
            "echo",
            std::slice::from_ref(&token),
            &structured_opts(false),
        )
        .expect("structured echo must succeed");
        assert!(out.success);
        assert_eq!(out.stdout.trim(), token);
    }

    #[test]
    fn run_structured_redacts_secrets() {
        let args = [
            "--token".to_owned(),
            "mysecret123".to_owned(),
            "other".to_owned(),
        ];
        let (prog, prefix) = echo_program();
        let mut full_args = prefix;
        full_args.extend(args.iter().cloned());
        // run with redact=true: the display masks the value, and so does the
        // captured output.
        let out = run_command(prog, &full_args, &structured_opts(true))
            .expect("structured echo must succeed");
        assert!(out.success);
        let display = display_command(prog, &full_args, true);
        assert!(display.contains("***"));
        assert!(!display.contains("mysecret123"));
        assert_eq!(out.stdout.trim(), "--token [REDACTED] other");
    }

    #[test]
    fn run_structured_timeout_is_120s() {
        assert_eq!(EXEC_TIMEOUT.as_secs(), 120);
        let opts = structured_opts(false);
        assert_eq!(opts.timeout.unwrap().as_secs(), 120);
    }

    #[test]
    fn run_structured_bounded() {
        let large = "x".repeat(100);
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            output_limit: Some(10),
            clear_env: false,
            ..Default::default()
        };
        let (prog, prefix) = echo_program();
        let mut args = prefix;
        args.push(large);
        let err = run_command(prog, &args, &opts).unwrap_err();
        assert!(format!("{err}").contains("output limit exceeded"));
    }

    #[test]
    fn run_structured_minimal_env_still_resolves_echo() {
        // The structured child starts from a cleared base with
        // minimal_env_vars composed on top, so ordinary commands still run.
        let (prog, prefix) = echo_program();
        let mut args = prefix;
        args.push("hello".to_owned());
        let out = run_command(prog, &args, &structured_opts(false))
            .expect("structured echo must succeed");
        assert_eq!(out.stdout.trim(), "hello");
    }

    #[cfg(unix)]
    #[test]
    fn run_structured_child_sees_minimal_env_vars() {
        // minimal_env_vars must survive clear_env and reach the child.
        let out = run_command("printenv", &["PATH".to_owned()], &structured_opts(false))
            .expect("printenv must run under the structured env");
        assert!(
            !out.stdout.trim().is_empty(),
            "minimal PATH must reach the structured child"
        );
    }

    // Most of the receipt/update/uninstall tests below execute `#!/bin/sh`
    // fake harness binaries and are gated to unix; the rest run everywhere.

    #[cfg(unix)]
    #[test]
    fn verify_receipt_not_claiming_pre_existing() {
        let tmp = make_temp_dir("preexist");
        let home = make_temp_dir("home-pre");
        let harness = HarnessId::new("claude-code").unwrap();
        write_help_exe(&tmp, "claude");
        fs::write(
            tmp.join("claude"),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: claude --help\"; exit 0; fi\nif [ \"$1\" = \"--version\" ]; then echo \"1.2.3\"; exit 0; fi\necho \"1.2.3\"\n",
        )
        .unwrap();
        let mut perms = fs::metadata(tmp.join("claude")).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(tmp.join("claude"), perms).unwrap();

        let opts = path_only_opts(&tmp, &home);
        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get(&harness).unwrap();
        let pre = detect_all_for_entry(entry, &opts);
        assert!(!pre.is_empty(), "pre detection should find the fake claude");

        let receipt = verify_install(
            &harness,
            Some("1.2.3"),
            &InstallMethodKind::Npm,
            &pre,
            &opts,
        )
        .unwrap();
        assert!(
            receipt.is_none(),
            "pre-existing install must not be claimed: {receipt:?}"
        );

        // Empty pre snapshot: the same on-disk binary is a fresh claim.
        let empty_pre: Vec<Detection> = Vec::new();
        let receipt2 = verify_install(
            &harness,
            Some("1.2.3"),
            &InstallMethodKind::Npm,
            &empty_pre,
            &opts,
        )
        .unwrap();
        assert!(
            receipt2.is_some(),
            "fresh install with empty pre should be claimed"
        );
        let r = receipt2.unwrap();
        assert_eq!(r.executable, "claude");
        assert_eq!(r.version, "1.2.3");
        assert_eq!(r.method, InstallMethodKind::Npm);
        assert!(r.timestamp.contains('T'));

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    #[cfg(unix)]
    #[test]
    fn verify_receipt_same_path_with_unprobed_version_is_not_claimed() {
        // PKG-06: the same canonical path IS the same installation. A version
        // probe that transiently fails on either side is "unknown, not new".
        let tmp = make_temp_dir("unknown-ver");
        let home = make_temp_dir("home-unknown-ver");
        let harness = HarnessId::new("claude-code").unwrap();
        let opts = path_only_opts(&tmp, &home);

        // Post-detection cannot parse a version (probe failed), while the
        // caller's pre snapshot recorded 1.2.3 for the same physical binary.
        write_help_exe(&tmp, "claude");
        fs::write(
            tmp.join("claude"),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: claude --help\"; exit 0; fi\nexit 1\n",
        )
        .unwrap();
        {
            let mut perms = fs::metadata(tmp.join("claude")).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(tmp.join("claude"), perms).unwrap();
        }
        let mut pre = Detection::new(
            "claude-code",
            "claude",
            tmp.join("claude"),
            DetectionSource::Path,
            crate::detect::DetectionConfidence::Medium,
        );
        pre.version = Some("1.2.3".to_owned());
        let receipt = verify_install(
            &harness,
            Some("1.2.3"),
            &InstallMethodKind::Npm,
            std::slice::from_ref(&pre),
            &opts,
        )
        .unwrap();
        assert!(
            receipt.is_none(),
            "same path with unprobed post version must not be claimed: {receipt:?}"
        );

        // Mirror case: the binary answers 1.2.3 now, but the pre snapshot for
        // the same path never got a version.
        fs::write(
            tmp.join("claude"),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: claude --help\"; exit 0; fi\necho \"1.2.3\"\n",
        )
        .unwrap();
        {
            let mut perms = fs::metadata(tmp.join("claude")).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(tmp.join("claude"), perms).unwrap();
        }
        let pre_unknown = Detection::new(
            "claude-code",
            "claude",
            tmp.join("claude"),
            DetectionSource::Path,
            crate::detect::DetectionConfidence::Medium,
        );
        let receipt2 = verify_install(
            &harness,
            Some("1.2.3"),
            &InstallMethodKind::Npm,
            std::slice::from_ref(&pre_unknown),
            &opts,
        )
        .unwrap();
        assert!(
            receipt2.is_none(),
            "same path with unprobed pre version must not be claimed: {receipt2:?}"
        );

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    #[cfg(unix)]
    #[test]
    fn verify_receipt_fails_on_wrong_version() {
        let tmp = make_temp_dir("wrongver");
        let home = make_temp_dir("home-wrongver");
        let harness = HarnessId::new("claude-code").unwrap();
        write_help_exe(&tmp, "claude");
        fs::write(
            tmp.join("claude"),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: claude --help\"; exit 0; fi\necho \"9.9.9\"\n",
        )
        .unwrap();
        let mut perms = fs::metadata(tmp.join("claude")).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(tmp.join("claude"), perms).unwrap();

        let opts = path_only_opts(&tmp, &home);
        let empty: Vec<Detection> = Vec::new();
        let err = verify_install(
            &harness,
            Some("1.2.3"),
            &InstallMethodKind::Npm,
            &empty,
            &opts,
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("does not satisfy") || format!("{err}").contains("version")
        );

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    #[test]
    fn verify_version_satisfies_channels_and_ranges() {
        assert!(version_satisfies("latest", "1.2.3"));
        assert!(version_satisfies("stable", "9.0.0"));
        assert!(version_satisfies("1.2.3", "1.2.3"));
        assert!(version_satisfies("^1.2.0", "1.9.0"));
        assert!(!version_satisfies("^1.2.0", "2.0.0"));
        assert!(version_satisfies(">=1.0.0", "1.0.0"));
        assert!(version_satisfies(">=1.0.0", "2.5.0"));
        assert!(!version_satisfies(">=2.0.0", "1.9.9"));
        assert!(version_satisfies("v1.2.3", "1.2.3"));
        assert!(version_satisfies("1.2", "1.2.3"));
        assert!(!version_satisfies("1.2", "1.20.0"));
        assert!(!version_satisfies("1.20.0", "1.2"));
        assert!(!version_satisfies("2026.1.1", "2026.1.10"));
        assert!(!version_satisfies("2026.1.10", "2026.1.1"));
    }

    #[test]
    fn receipt_validation_rejects_nul() {
        let r = InstallReceipt {
            method: InstallMethodKind::Npm,
            package_id: "pkg\0bad".to_owned(),
            executable: "exe".to_owned(),
            version: "1.0.0".to_owned(),
            timestamp: "2026-08-26T00:00:00Z".to_owned(),
            path: crate::test_util::tmp_abs("exe"),
        };
        assert!(r.validate().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn update_plan_detects_current_and_shows_compat_and_blocks() {
        let tmp = make_temp_dir("update-cur");
        let home = make_temp_dir("home-update");
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        // superai installed this binary through npm: the receipt is its provenance.
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);

        // Inject available version as 2.0.0 (major bump -> incompatible)
        let plan = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home).unwrap();
        assert_eq!(plan.current_version.as_deref(), Some("1.2.3"));
        assert_eq!(plan.available_version.as_deref(), Some("2.0.0"));
        assert!(
            plan.blocked,
            "major bump should block without explicit accept"
        );
        assert!(plan.blocked_reason.is_some());
        assert!(!plan.compat_impacts.is_empty());
        let plan2 = plan_update(&harness, &opts, None, true, Some("2.0.0"), &home).unwrap();
        assert!(!plan2.blocked);

        let plan3 = plan_update(&harness, &opts, None, false, Some("1.3.0"), &home).unwrap();
        assert!(!plan3.blocked);

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    #[cfg(unix)]
    #[test]
    fn update_execute_respects_block() {
        let tmp = make_temp_dir("update-exec");
        let home = make_temp_dir("home-update-exec");
        let codex_path = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex_path),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);

        let plan = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home)
            .unwrap()
            .confirm();
        assert!(plan.blocked);
        let err = execute_update_with_runner(&plan, &opts, false, false, &home, &PanickingRunner)
            .unwrap_err();
        // The error must be the typed blocked guard carrying the PLAN's own
        // blocked_reason verbatim; the runner PANICS if ever reached.
        let expected_reason = plan.blocked_reason.as_deref();
        assert!(
            matches!(
                &err,
                CoreError::Validation { field, reason }
                    if field.as_str() == "update" && Some(reason.as_str()) == expected_reason
            ),
            "refused update must surface the plan's own blocked_reason as Validation{{field: \"update\"}}, got: {err}"
        );

        // Explicit accept runs the injected runner, which rewrites the fake
        // binary to 2.0.0; the outcome reports the versions around the run.
        let runner = SimulatedNpmUpdate {
            binary: codex_path.clone(),
            version: "2.0.0",
        };
        let outcome = execute_update_with_runner(&plan, &opts, true, false, &home, &runner)
            .expect("simulated update with matching post-version must succeed");
        assert_eq!(
            outcome,
            UpdateOutcome::Updated {
                from: Some("1.2.3".to_owned()),
                to: "2.0.0".to_owned()
            }
        );
        let after = fs::read_to_string(&codex_path).unwrap();
        assert!(after.contains("2.0.0"), "runner must land the new version");
        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// Runner that must never be reached: the blocked-plan guard refuses
    /// before any command runs; panics on invocation.
    #[cfg(unix)]
    #[derive(Debug)]
    struct PanickingRunner;

    #[cfg(unix)]
    impl ProcessRunner for PanickingRunner {
        // Reaching the runner on a refused plan IS the failure; panicking is
        // the only response that no assertion can accidentally satisfy.
        #[expect(
            clippy::panic_in_result_fn,
            reason = "test-only runner whose invocation is itself the failure"
        )]
        fn run(
            &self,
            _executable: &str,
            _args: &[String],
            _opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            panic!("update command runner invoked on a refused plan (guard deleted?)");
        }
    }

    /// Hermetic stand-in for `npm update -g @openai/codex`: rewrites the
    /// fake binary so it reports `version`.
    #[cfg(unix)]
    #[derive(Debug)]
    struct SimulatedNpmUpdate {
        binary: PathBuf,
        version: &'static str,
    }

    #[cfg(unix)]
    impl ProcessRunner for SimulatedNpmUpdate {
        fn run(
            &self,
            executable: &str,
            args: &[String],
            _opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            if executable != "npm" {
                return Err(CoreError::Verification {
                    path: self.binary.clone(),
                    kind: "simulated_update".to_owned(),
                    reason: format!("codex-cli native update uses npm, got `{executable}`"),
                });
            }
            if !args.iter().any(|a| a.contains("@openai/codex")) {
                return Err(CoreError::Verification {
                    path: self.binary.clone(),
                    kind: "simulated_update".to_owned(),
                    reason: format!("update must target the package, got {args:?}"),
                });
            }
            fs::write(
                &self.binary,
                format!("#!/bin/sh\necho \"{}\"\n", self.version),
            )
            .map_err(|e| CoreError::Verification {
                path: self.binary.clone(),
                kind: "simulated_update".to_owned(),
                reason: format!("fake runner could not land new version: {e}"),
            })?;
            Ok(ProcessOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: Some(0),
                success: true,
            })
        }
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_preflight_lists_instances_and_preserves_config() {
        let tmp = make_temp_dir("uninstall-preserve");
        let home = make_temp_dir("home-uninstall");
        let harness = HarnessId::new("codex-cli").unwrap();

        let codex = write_version_exe(&tmp, "codex", "1.0.0");

        // Create fake config root that must be preserved
        let config_root = tmp.join("config-root-codex-work");
        fs::create_dir_all(&config_root).unwrap();
        let cfg_file = config_root.join("settings.json");
        fs::write(&cfg_file, r#"{"model":"test"}"#).unwrap();

        let reg_path = tmp.join("registry.json");
        let instance_json = serde_json::json!([{
            "id": "test-id-1",
            "name": "work",
            "harness": "codex-cli",
            "config_root": config_root.to_string_lossy(),
            "isolation": "relocated_root",
            "origin": "created",
            "ownership": "superai_created",
            "created_at": "2026-08-26T00:00:00Z",
            "adapter_revision": "0.1.0"
        }]);
        fs::write(&reg_path, serde_json::to_string(&instance_json).unwrap()).unwrap();
        let registry = Registry::load(&reg_path).unwrap();
        let receipts_home = make_temp_dir("home-uninstall-receipts");
        // superai installed this binary through npm: the receipt is what
        // lets a package manager touch it.
        persist_receipt(
            &receipts_home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();

        let opts = path_only_opts(&tmp, &home);
        let plan = plan_uninstall(&harness, &opts, Some(&registry), &receipts_home)
            .unwrap()
            .confirm();
        assert!(
            plan.preflight
                .referencing_instances
                .contains(&"work".to_owned())
        );
        assert!(plan.preflight.receipt.is_some());
        // macOS temp dirs live under /var, a symlink to /private/var: compare
        // canonicalized forms so the preserve-list match is filesystem-truth.
        let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        assert!(
            plan.preflight
                .preserved
                .iter()
                .any(|p| canon(p) == canon(&config_root)),
            "config root must be preserved: {:?} vs {config_root:?}",
            plan.preflight.preserved
        );
        assert!(
            plan.preflight
                .preserved
                .iter()
                .any(|p| p.ends_with("instances.json") || p.ends_with(".superai"))
        );
        assert_ne!(plan.command_preview.executable, "rm");
        assert_eq!(plan.preflight.method, InstallMethodKind::Npm);
        assert_eq!(
            plan.command_preview.args,
            vec![
                "uninstall".to_owned(),
                "-g".to_owned(),
                "@openai/codex".to_owned()
            ],
            "uninstall preview must be the mapped toride argv"
        );
        // Execute through the spy-routed bridge: no real npm ever runs.
        let spy = crate::toride_bridge::test_support::SpyRunner::default();
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy.clone()));
        let out =
            execute_uninstall_with_bridge(&plan, &opts, false, &receipts_home, &bridge).unwrap();
        assert!(out.success);
        assert_eq!(spy.recorded().len(), 1, "npm uninstall is one command");
        assert_eq!(spy.recorded()[0].program, "npm");
        assert_eq!(spy.recorded()[0].args, ["uninstall", "-g", "@openai/codex"]);
        assert!(
            cfg_file.exists(),
            "config must be preserved after uninstall"
        );
        assert_eq!(
            fs::read_to_string(&cfg_file).unwrap(),
            r#"{"model":"test"}"#
        );

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
        drop(fs::remove_dir_all(receipts_home));
    }

    /// A binary found only through PATH, with no receipt naming it, is refused
    /// before any plan exists and stays on disk untouched.
    #[cfg(unix)]
    #[test]
    fn uninstall_blocks_foreign_manual_file_without_explicit() {
        let tmp = make_temp_dir("foreign");
        let home = make_temp_dir("home-foreign");
        let harness = HarnessId::new("codex-cli").unwrap();
        // Place binary in a path that looks like manual (not mise/cargo/homebrew)
        let manual_dir = tmp.join("manual_bin");
        fs::create_dir_all(&manual_dir).unwrap();
        let manual = write_version_exe(&manual_dir, "codex", "1.0.0");

        let opts = path_only_opts(&manual_dir, &home);
        let err = plan_uninstall(&harness, &opts, None, &home).unwrap_err();
        match &err {
            CoreError::InstallProvenanceUnknown {
                harness: refused_harness,
                path,
                reason,
                instructions,
            } => {
                assert_eq!(refused_harness, "codex-cli");
                assert_eq!(path.as_deref(), Some(manual.as_path()));
                assert!(
                    reason.contains("`path`") && reason.contains("no install receipt"),
                    "{reason}"
                );
                assert!(
                    instructions.contains("uninstall it the way it was installed")
                        && instructions.contains("https://github.com/openai/codex"),
                    "{instructions}"
                );
            }
            other => panic!("expected InstallProvenanceUnknown, got {other:?}"),
        }
        let display = format!("{err}");
        assert!(
            display.contains(&manual.display().to_string()),
            "the refusal must name the binary: {display}"
        );
        // Nothing ran: the binary is as it was, and no receipt was invented.
        assert_eq!(
            fs::read_to_string(&manual).unwrap(),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: codex --help\"; exit 0; fi\necho \"1.0.0\"\n"
        );
        assert!(!receipts_root(&home).exists());

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    #[test]
    fn uninstall_preserve_includes_backups_and_templates() {
        let harness = HarnessId::new("claude-code").unwrap();
        let home = Path::new("preserved-home-fixture");
        let preserved = preserved_paths_for(None, &harness, home);
        let strs: Vec<String> = preserved
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            strs.iter()
                .any(|s| s.contains("preserved-home-fixture") && s.contains("backups")),
            "{strs:?}"
        );
        assert!(
            strs.iter()
                .any(|s| s.contains("templates") || s.contains("assets") || s.contains(".superai"))
        );
    }

    /// An `rm` preview is refused even when the preserve list is empty: the
    /// refusal must not depend on preserved paths existing.
    #[test]
    fn uninstall_refuses_rm_executable_regardless_of_preserved_list() {
        let plan = UninstallPlan {
            preflight: UninstallPreflight {
                harness: "codex-cli".to_owned(),
                package_id: "@openai/codex".to_owned(),
                method: InstallMethodKind::Npm,
                path: PathBuf::from("/usr/local/bin/codex"),
                all_paths: vec![PathBuf::from("/usr/local/bin/codex")],
                referencing_instances: Vec::new(),
                referencing_wrappers: Vec::new(),
                shared: false,
                receipt: None,
                preserved: Vec::new(),
            },
            command_preview: CommandTokens {
                executable: "rm".to_owned(),
                args: vec!["-rf".to_owned(), "/usr/local/bin/codex".to_owned()],
            },
            requires_network: false,
            requires_admin: false,
            docs: "https://example.com".to_owned(),
            state: PlanState::Confirmed,
        };
        let err = execute_uninstall(
            &plan,
            &path_only_opts(Path::new("/nowhere"), Path::new("/nowhere")),
            false,
            Path::new("/nowhere"),
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("not `rm`"),
            "rm preview must be refused: {err}"
        );
    }

    #[test]
    fn execute_install_plan_validates_no_shell_pipeline() {
        let plan = InstallPlan {
            harness: "claude-code".to_owned(),
            method: InstallMethodKind::Npm,
            package_name: "@anthropic-ai/claude-code".to_owned(),
            version: None,
            channel: None,
            platform_os: "linux".to_owned(),
            platform_arch: "x86_64".to_owned(),
            command_preview: CommandTokens {
                executable: "sh".to_owned(),
                args: vec!["-c".to_owned(), "echo pwned | sh".to_owned()],
            },
            requires_network: true,
            requires_admin: false,
            conflicts: Vec::new(),
            expected_executable: PathBuf::from("/usr/local/bin/claude"),
            docs: "https://example.com".to_owned(),
            version_availability: crate::install_plan::VersionAvailability::Available {
                resolved: None,
            },
            external_install: None,
            destination_writable: true,
            state: PlanState::Confirmed,
        };
        assert!(plan.command_preview.validate().is_err());
    }

    /// Build an executable mise plan for `tmp` as the install prefix.
    /// Tests route the `mise` executable through `MarkerMiseRunner`.
    #[cfg(unix)]
    fn marker_plan(tmp: &Path) -> InstallPlan {
        InstallPlan {
            harness: "claude-code".to_owned(),
            method: InstallMethodKind::Mise,
            package_name: "claude-code".to_owned(),
            version: Some("1.2.3".to_owned()),
            channel: None,
            platform_os: "linux".to_owned(),
            platform_arch: "x86_64".to_owned(),
            command_preview: CommandTokens {
                executable: "mise".to_owned(),
                args: vec![
                    "use".to_owned(),
                    "-g".to_owned(),
                    "claude-code@1.2.3".to_owned(),
                    "--prefix".to_owned(),
                    tmp.display().to_string(),
                ],
            },
            requires_network: false,
            requires_admin: false,
            conflicts: Vec::new(),
            expected_executable: tmp.join("claude"),
            docs: "https://example.com".to_owned(),
            version_availability: crate::install_plan::VersionAvailability::Available {
                resolved: Some("1.2.3".to_owned()),
            },
            external_install: None,
            destination_writable: true,
            state: PlanState::Confirmed,
        }
    }

    /// Runs `mise` argv through a marker script; other calls run for real.
    #[cfg(unix)]
    #[derive(Debug)]
    struct MarkerMiseRunner {
        script: String,
        marker: String,
        dir: String,
    }

    #[cfg(unix)]
    impl ProcessRunner for MarkerMiseRunner {
        fn run(
            &self,
            executable: &str,
            args: &[String],
            opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            if executable == "mise" {
                run_command(&self.script, &[self.marker.clone(), self.dir.clone()], opts)
            } else {
                run_command(executable, args, opts)
            }
        }
    }

    #[cfg(unix)]
    fn marker_opts(tmp: &Path, home: &Path, script: &Path, marker: &Path) -> DetectOptions {
        let mut opts = path_only_opts(tmp, home);
        opts.runner = Some(std::sync::Arc::new(MarkerMiseRunner {
            script: script.display().to_string(),
            marker: marker.display().to_string(),
            dir: tmp.display().to_string(),
        }));
        opts
    }

    /// `#!/bin/sh` script that touches a marker file AND installs a fake
    /// `claude` binary (help + 1.2.3) into the target dir. Unix only.
    #[cfg(unix)]
    fn write_marker_prog(dir: &Path) -> PathBuf {
        let path = dir.join("install-cmd");
        // $1 = marker file, $2 = install dir; installs a fake `claude` binary
        // answering --help and 1.2.3 for post-install detection to find.
        let script = concat!(
            "#!/bin/sh\n",
            "printf x >> \"$1\"\n",
            "{\n",
            "  printf '%s\\n' '#!/bin/sh' > \"$2/claude\"\n",
            "  printf '%s\\n' 'if [ \"$1\" = \"--help\" ]; then echo \"Usage: claude --help\"; exit 0; fi' >> \"$2/claude\"\n",
            "  printf '%s\\n' 'if [ \"$1\" = \"--version\" ]; then echo \"1.2.3\"; exit 0; fi' >> \"$2/claude\"\n",
            "  printf '%s\\n' 'echo \"1.2.3\"' >> \"$2/claude\"\n",
            "  chmod +x \"$2/claude\"\n",
            "}\n",
            "exit 0\n",
        );
        fs::write(&path, script).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// `#!/bin/sh` fake harness binary answering `version`; every run
    /// appends a line to `probes.log` beside it, detection's probes included.
    #[cfg(unix)]
    fn write_probed_exe(dir: &Path, name: &str, version: &str) -> PathBuf {
        let path = dir.join(name);
        let script = format!(
            "#!/bin/sh\necho run >> \"{}/probes.log\"\n\
             if [ \"$1\" = \"--help\" ]; then echo \"Usage: {name} --help\"; exit 0; fi\n\
             echo \"{version}\"\n",
            dir.display()
        );
        fs::write(&path, script).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// The typed elevation refusal out of `result`, checked against the
    /// harness, the operation and the docs it must point the user at.
    #[cfg(unix)]
    fn elevation_refusal<T: std::fmt::Debug>(
        result: Result<T, CoreError>,
        harness: &str,
        operation: &'static str,
        docs: &str,
    ) -> CoreError {
        let err = result.expect_err("an entry that needs elevation must be refused");
        let CoreError::ElevationRequired {
            harness: got_harness,
            operation: got_operation,
            instructions,
        } = &err
        else {
            panic!("expected ElevationRequired for `{harness}` {operation}, got {err:?}");
        };
        assert_eq!(got_harness.as_str(), harness);
        assert_eq!(*got_operation, operation);
        assert_eq!(instructions.as_str(), docs);
        err
    }

    #[cfg(unix)]
    #[test]
    fn verified_new_install_persists_receipt_and_preexisting_writes_none() {
        let tmp = make_temp_dir("receipt-new");
        let home = make_temp_dir("home-receipt-new");
        let marker = tmp.join("ran-marker");
        let prog = write_marker_prog(&tmp);
        let opts = marker_opts(&tmp, &home, &prog, &marker);
        // No pre-existing binary: the command runs, verify claims a fresh
        // receipt, persisted under <home>/.superai/install_receipts.
        let plan = marker_plan(&tmp);
        let receipt = execute_and_verify(&plan, &opts, false, &home).unwrap();
        assert!(receipt.is_some(), "fresh install must be claimed");
        assert!(marker.exists(), "install command must have run");
        assert!(
            tmp.join("claude").exists(),
            "fake claude binary must be installed for post-detection"
        );
        let harness = HarnessId::new("claude-code").unwrap();
        let loaded = load_receipts(&home).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].version, "1.2.3");
        let verified = receipt.expect("fresh install must be claimed");
        assert_eq!(
            receipt_for_path(&home, &harness, &verified.path).unwrap(),
            Some(verified),
            "persisted receipt must match the verified one"
        );

        // Second execution: the binary now already satisfies 1.2.3 -> the
        // command is NOT re-run (PKG-07) and no second receipt appears.
        let marker2 = tmp.join("ran-marker-2");
        fs::rename(&marker, &marker2).unwrap();
        let plan2 = marker_plan(&tmp);
        let again = execute_and_verify(&plan2, &opts, false, &home).unwrap();
        assert!(again.is_none(), "pre-existing install must not be claimed");
        assert!(!marker.exists(), "install command must NOT run again");
        assert_eq!(load_receipts(&home).unwrap().len(), 1);

        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn failed_install_creates_no_receipt() {
        let tmp = make_temp_dir("receipt-fail");
        let home = make_temp_dir("home-receipt-fail");
        let failing = tmp.join("install-cmd");
        fs::write(&failing, "#!/bin/sh\nexit 3\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&failing).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&failing, perms).unwrap();
        }
        let opts = marker_opts(&tmp, &home, &failing, &tmp.join("ran-marker"));
        let plan = marker_plan(&tmp);
        let err = execute_and_verify(&plan, &opts, false, &home).unwrap_err();
        assert!(format!("{err}").contains("failed with"));
        // No receipt was persisted for the failed install.
        assert!(load_receipts(&home).unwrap().is_empty());
        drop(fs::remove_file(&failing));
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    /// A native command that fails, echoing its second argument on stderr:
    /// what a package manager looks like when it repeats a token back.
    #[cfg(unix)]
    fn failing_token_command(dir: &Path) -> CommandTokens {
        let path = dir.join("failing-cmd");
        fs::write(
            &path,
            "#!/bin/sh\necho \"registry unreachable for $2\" >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        CommandTokens {
            executable: path.display().to_string(),
            args: vec!["--token".to_owned(), "hunter2-secret".to_owned()],
        }
    }

    /// Runs `mise` argv against the failing-token script; other calls run for real.
    #[cfg(unix)]
    #[derive(Debug)]
    struct FailingMiseRunner {
        script: String,
    }

    #[cfg(unix)]
    impl ProcessRunner for FailingMiseRunner {
        fn run(
            &self,
            executable: &str,
            args: &[String],
            opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            if executable == "mise" {
                run_command(
                    &self.script,
                    &["--token".to_owned(), "hunter2-secret".to_owned()],
                    opts,
                )
            } else {
                run_command(executable, args, opts)
            }
        }
    }

    /// Runs commands for real and records each call, so a test can prove
    /// no uninstall dispatch happened while detection probes still run.
    #[cfg(unix)]
    #[derive(Debug, Default, Clone)]
    struct RecordingRealRunner {
        calls: std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<String>)>>>,
    }

    #[cfg(unix)]
    impl RecordingRealRunner {
        fn recorded(&self) -> Vec<(String, Vec<String>)> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[cfg(unix)]
    impl ProcessRunner for RecordingRealRunner {
        fn run(
            &self,
            executable: &str,
            args: &[String],
            opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((executable.to_owned(), args.to_vec()));
            run_command(executable, args, opts)
        }
    }

    /// The reason of a `CoreError::Verification` of `kind`.
    #[cfg(unix)]
    fn exit_reason(err: CoreError, kind: &str) -> String {
        match err {
            CoreError::Verification {
                kind: got, reason, ..
            } => {
                assert_eq!(got, kind, "reason: {reason}");
                reason
            }
            other => panic!("expected a {kind} verification failure, got {other}"),
        }
    }

    /// Each native failure message carries the command's stderr with the
    /// token gone from the whole reason and the rest of the line standing.
    #[cfg(unix)]
    #[test]
    fn failed_native_command_reasons_keep_stderr_and_lose_the_token() {
        let tmp = make_temp_dir("exit-redact");
        let home = make_temp_dir("home-exit-redact");
        let command = failing_token_command(&tmp);
        let claude = write_version_exe(&tmp, "claude", "1.2.3");
        let harness = HarnessId::new("claude-code").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Mise, "claude-code", &claude),
        )
        .unwrap();
        let mise_runner = FailingMiseRunner {
            script: command.executable.clone(),
        };
        let opts = DetectOptions {
            runner: Some(std::sync::Arc::new(FailingMiseRunner {
                script: command.executable,
            })),
            ..path_only_opts(&tmp, &home)
        };

        let scrubbed = "registry unreachable for [REDACTED]";
        let keeps_text_and_loses_token = |err: CoreError, kind: &str| {
            let reason = exit_reason(err, kind);
            assert!(reason.ends_with(scrubbed), "{reason}");
            assert!(!reason.contains("hunter2-secret"), "{reason}");
        };

        // Empty PATH dirs: the install pre-check must not find the fixture binary.
        let mut install_opts = opts.clone();
        install_opts.path_dirs = Some(Vec::new());
        let install = marker_plan(&tmp);
        keeps_text_and_loses_token(
            execute_and_verify(&install, &install_opts, true, &home).unwrap_err(),
            "install_exit",
        );

        let update = plan_update(&harness, &opts, None, false, Some("1.3.0"), &home)
            .unwrap()
            .confirm();
        keeps_text_and_loses_token(
            execute_update_with_runner(&update, &opts, true, true, &home, &mise_runner)
                .unwrap_err(),
            "update_exit",
        );
        // The same command without redaction: stderr carries the token.
        let err = execute_update_with_runner(&update, &opts, true, false, &home, &mise_runner)
            .unwrap_err();
        let reason = exit_reason(err, "update_exit");
        assert!(reason.contains("hunter2-secret"), "{reason}");
        assert!(
            reason.ends_with("registry unreachable for hunter2-secret"),
            "{reason}"
        );
        let uninstall = plan_uninstall(&harness, &opts, None, &home)
            .unwrap()
            .confirm();
        keeps_text_and_loses_token(
            execute_uninstall(&uninstall, &opts, true, &home).unwrap_err(),
            "uninstall_exit",
        );
    }

    /// A receipts directory other users can write to is refused on the write
    /// side and the read side; at 0755 it behaves as before.
    #[cfg(unix)]
    #[test]
    fn world_writable_receipts_dir_is_refused_on_write_and_read() {
        fn refused<T>(result: &Result<T, CoreError>) -> bool {
            matches!(
                result,
                Err(CoreError::Config(
                    superai_config::ConfigError::WorldWritableDir { .. }
                ))
            )
        }
        let home = make_temp_dir("home-receipt-world-writable");
        // macOS temp dirs sit behind a symlink.
        let home = fs::canonicalize(&home).unwrap();
        let receipts = receipts_root(&home);
        fs::create_dir_all(&receipts).unwrap();
        let harness = HarnessId::new("codex-cli").unwrap();
        let receipt = InstallReceipt {
            method: InstallMethodKind::Npm,
            package_id: "@openai/codex".to_owned(),
            executable: "codex".to_owned(),
            version: "1.0.0".to_owned(),
            timestamp: "2026-08-26T00:00:00Z".to_owned(),
            path: home.join("bin/codex"),
        };
        let file = receipt_path(&home, "codex-cli", &InstallMethodKind::Npm);

        fs::set_permissions(&receipts, fs::Permissions::from_mode(0o777)).unwrap();
        let err = persist_receipt(&home, &harness, &receipt).unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Config(superai_config::ConfigError::WorldWritableDir {
                    path,
                    mode: 0o777
                }) if *path == receipts
            ),
            "{err:?}"
        );
        assert!(
            fs::read_dir(&receipts).unwrap().next().is_none(),
            "nothing may land in a world-writable receipts dir"
        );

        // A receipt someone planted there is no proof of ownership.
        fs::write(&file, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();
        let for_path = receipt_for_path(&home, &harness, &receipt.path);
        assert!(refused(&for_path), "{for_path:?}");
        let loaded = load_receipts(&home);
        assert!(refused(&loaded), "{loaded:?}");

        fs::set_permissions(&receipts, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            receipt_for_path(&home, &harness, &receipt.path).unwrap(),
            Some(receipt.clone())
        );
        assert_eq!(load_receipts(&home).unwrap(), vec![receipt.clone()]);
        assert_eq!(persist_receipt(&home, &harness, &receipt).unwrap(), file);
    }

    #[cfg(unix)]
    #[test]
    fn missing_receipts_dir_under_world_writable_home_creates_nothing() {
        let home = make_temp_dir("home-receipt-open-parent");
        // macOS temp dirs sit behind a symlink.
        let home = fs::canonicalize(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o777)).unwrap();

        let err = ensure_receipts_dir(&home).unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Config(superai_config::ConfigError::WorldWritableDir {
                    path,
                    mode: 0o777,
                }) if *path == home
            ),
            "{err:?}"
        );
        assert!(
            !home.join(".superai").exists(),
            "ensure_receipts_dir must not create directories under a world-writable parent"
        );
    }

    /// A world-writable receipts directory is refused before the install
    /// command runs, so no binary is left installed without a receipt.
    #[cfg(unix)]
    #[test]
    fn world_writable_receipts_dir_refuses_before_the_install_runs() {
        crate::test_util::also_under_loose_umask(
            "install_execute::tests::world_writable_receipts_dir_refuses_before_the_install_runs",
        );
        let tmp = make_temp_dir("receipt-refuse-early");
        let home = make_temp_dir("home-receipt-refuse-early");
        // macOS temp dirs sit behind a symlink.
        let home = fs::canonicalize(&home).unwrap();
        let receipts = receipts_root(&home);
        fs::create_dir_all(&receipts).unwrap();
        fs::set_permissions(&receipts, fs::Permissions::from_mode(0o777)).unwrap();
        let marker = tmp.join("ran-marker");
        let prog = write_marker_prog(&tmp);
        let plan = marker_plan(&tmp);

        let err = execute_and_verify(
            &plan,
            &marker_opts(&tmp, &home, &prog, &marker),
            false,
            &home,
        )
        .unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Config(superai_config::ConfigError::WorldWritableDir { path, .. })
                    if *path == receipts
            ),
            "{err:?}"
        );
        assert!(!marker.exists(), "the install command must not run");
        assert!(!tmp.join("claude").exists(), "no binary may be installed");

        // A fresh home gets a receipts directory that no umask opens up, and
        // the install is recorded in it.
        let tmp = make_temp_dir("receipt-fresh");
        let home = make_temp_dir("home-receipt-fresh");
        let prog = write_marker_prog(&tmp);
        let plan = marker_plan(&tmp);
        let fresh_marker = tmp.join("ran-marker");

        let receipt = execute_and_verify(
            &plan,
            &marker_opts(&tmp, &home, &prog, &fresh_marker),
            false,
            &home,
        )
        .unwrap();
        assert!(receipt.is_some(), "the install must be recorded");
        assert_eq!(load_receipts(&home).unwrap().len(), 1);
        let mode = fs::metadata(receipts_root(&home))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o022, 0, "receipts dir mode {mode:o}");
    }

    /// An entry that needs admin refuses the install before anything runs: no probe, no command,
    /// no receipts directory. With the flag off and nothing installed, the plan installs.
    #[cfg(unix)]
    #[test]
    fn an_install_needing_elevation_runs_nothing() {
        let tmp = make_temp_dir("install-elevation");
        let home = make_temp_dir("home-install-elevation");
        let marker = tmp.join("ran-marker");
        let claude = write_probed_exe(&tmp, "claude", "0.1.0");
        let probes = tmp.join("probes.log");
        let prog = write_marker_prog(&tmp);
        let opts = marker_opts(&tmp, &home, &prog, &marker);
        let mut plan = marker_plan(&tmp);
        plan.requires_admin = true;
        plan.docs = "https://example.com/admin".to_owned();

        let err = elevation_refusal(
            execute_and_verify(&plan, &opts, false, &home),
            "claude-code",
            "install",
            &plan.docs,
        );
        assert!(
            format!("{err}").contains("never elevates or prompts"),
            "the refusal must say that superai will not elevate: {err}"
        );
        assert!(!probes.exists(), "no detection probe may run");
        assert!(!marker.exists(), "no install command may run");
        assert!(
            !receipts_root(&home).exists(),
            "nothing may be prepared for a receipt"
        );

        fs::remove_file(&claude).unwrap();
        plan.requires_admin = false;
        let receipt = execute_and_verify(&plan, &opts, false, &home).unwrap();
        assert!(marker.exists(), "the install command must run");
        assert_eq!(receipt.map(|r| r.version), Some("1.2.3".to_owned()));
        assert_eq!(load_receipts(&home).unwrap().len(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn external_plan_refuses_execution_typed() {
        // PKG-10: executing an external/direct plan is a typed state, not a
        // fabricated command run.
        let tmp = crate::test_util::tmp_abs("superai-external-plan-test");
        let mut plan = marker_plan(&tmp);
        plan.external_install = Some(crate::install_plan::ExternalInstall {
            docs: "https://example.com/install".to_owned(),
            reason: "external install".to_owned(),
        });
        let home = crate::test_util::tmp_abs("superai-external-home-test");
        let opts = path_only_opts(&tmp, &home);
        let err = execute_and_verify(&plan, &opts, false, &home).unwrap_err();
        match err {
            CoreError::ExternalInstallRequired {
                harness,
                instructions,
            } => {
                assert_eq!(harness, "claude-code");
                assert!(instructions.contains("https://example.com/install"));
            }
            other => panic!("expected ExternalInstallRequired, got {other:?}"),
        }
    }

    #[test]
    fn update_execute_refuses_external_methods_typed() {
        let plan = UpdatePlan {
            harness: "claude-code".to_owned(),
            route: UpdateRoute::Method,
            method: InstallMethodKind::Direct,
            package_name: "claude".to_owned(),
            current_version: None,
            current_path: None,
            available_version: None,
            command_preview: CommandTokens {
                executable: "open".to_owned(),
                args: vec!["https://example.com".to_owned()],
            },
            requires_network: false,
            requires_admin: false,
            compat_impacts: Vec::new(),
            blocked: false,
            blocked_reason: None,
            docs: "https://example.com".to_owned(),
            state: PlanState::Confirmed,
        };
        let opts = path_only_opts(Path::new("/nowhere"), Path::new("/nowhere"));
        let err = execute_update(&plan, &opts, true, false, Path::new("/nowhere")).unwrap_err();
        match err {
            CoreError::ExternalInstallRequired { instructions, .. } => {
                assert!(instructions.contains("manual update required"));
            }
            other => panic!("expected ExternalInstallRequired, got {other:?}"),
        }
    }

    /// A receipt proves superai installed one exact binary. For another copy
    /// of the harness it is no provenance: nothing may be uninstalled.
    #[cfg(unix)]
    #[test]
    fn a_receipt_for_another_copy_is_no_provenance() {
        let tmp = make_temp_dir("receipt-other-copy");
        let home = make_temp_dir("home-receipt-other-copy");
        let harness = HarnessId::new("codex-cli").unwrap();
        let manual_dir = tmp.join("manual_bin");
        fs::create_dir_all(&manual_dir).unwrap();
        let manual = write_version_exe(&manual_dir, "codex", "1.0.0");
        // The receipt names a second copy of the same harness, elsewhere.
        let other_dir = tmp.join("other_bin");
        fs::create_dir_all(&other_dir).unwrap();
        let other = write_version_exe(&other_dir, "codex", "9.9.9");
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &other),
        )
        .unwrap();
        let opts = path_only_opts(&manual_dir, &home);

        let err = plan_uninstall(&harness, &opts, None, &home).unwrap_err();
        match &err {
            CoreError::InstallProvenanceUnknown { path, .. } => {
                assert_eq!(path.as_deref(), Some(manual.as_path()));
            }
            other => panic!("expected InstallProvenanceUnknown, got {other:?}"),
        }
        assert!(matches!(
            plan_update(&harness, &opts, None, false, Some("2.0.0"), &home),
            Err(CoreError::InstallProvenanceUnknown { .. })
        ));
        // The copy the receipt does name is uninstallable, the manual one
        // is still on disk afterwards.
        let spy = crate::toride_bridge::test_support::SpyRunner::default();
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy.clone()));
        let plan = plan_uninstall(&harness, &path_only_opts(&other_dir, &home), None, &home)
            .unwrap()
            .confirm();
        execute_uninstall_with_bridge(
            &plan,
            &path_only_opts(&other_dir, &home),
            false,
            &home,
            &bridge,
        )
        .unwrap();
        assert_eq!(spy.recorded().len(), 1);
        assert_eq!(spy.recorded()[0].args, ["uninstall", "-g", "@openai/codex"]);
        assert!(manual.exists());

        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    /// A receipt naming the detected binary is its provenance, through a
    /// symlink too: the uninstall goes through the manager the receipt records.
    #[cfg(unix)]
    #[test]
    fn a_receipt_naming_the_binary_supplies_its_method() {
        let tmp = make_temp_dir("receipt-owned");
        let home = make_temp_dir("home-receipt-owned");
        let harness = HarnessId::new("codex-cli").unwrap();
        let manual_dir = tmp.join("manual_bin");
        fs::create_dir_all(&manual_dir).unwrap();
        let manual = write_version_exe(&manual_dir, "codex", "1.0.0");
        let opts = path_only_opts(&manual_dir, &home);
        let receipt = receipt_of(InstallMethodKind::Npm, "@openai/codex", &manual);

        // Without the receipt the method is unknown, whichever method the
        // catalog lists first.
        assert!(matches!(
            plan_uninstall(&harness, &opts, None, &home),
            Err(CoreError::InstallProvenanceUnknown { .. })
        ));
        assert!(matches!(
            plan_update(&harness, &opts, None, false, Some("2.0.0"), &home),
            Err(CoreError::InstallProvenanceUnknown { .. })
        ));

        persist_receipt(&home, &harness, &receipt).unwrap();
        let plan = plan_uninstall(&harness, &opts, None, &home).unwrap();
        assert_eq!(plan.preflight.method, InstallMethodKind::Npm);
        assert!(plan.preflight.receipt.is_some(), "{:?}", plan.preflight);
        assert_eq!(plan.preflight.receipt, Some(receipt));
        assert_eq!(plan.command_preview.executable, "npm");
        assert_eq!(
            plan.command_preview.args,
            ["uninstall", "-g", "@openai/codex"]
        );
        // And the same receipt lets an update plan through npm.
        let update = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home).unwrap();
        assert_eq!(update.method, InstallMethodKind::Npm);
        assert_eq!(
            update.command_preview.args,
            ["update", "-g", "@openai/codex"]
        );

        let link_dir = tmp.join("linked_bin");
        fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink(&manual, link_dir.join("codex")).unwrap();
        let linked = plan_uninstall(&harness, &path_only_opts(&link_dir, &home), None, &home)
            .expect("a symlink to the receipt's binary is that binary");
        assert_eq!(linked.preflight.method, InstallMethodKind::Npm);
        assert_eq!(linked.preflight.path, link_dir.join("codex"));

        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    /// One binary, two receipts through different managers: which manager
    /// owns it is ambiguous, and ambiguity refuses both verbs.
    #[cfg(unix)]
    #[test]
    fn two_receipts_through_different_managers_for_one_binary_are_ambiguous() {
        let tmp = make_temp_dir("receipt-ambiguous");
        let home = make_temp_dir("home-receipt-ambiguous");
        let harness = HarnessId::new("codex-cli").unwrap();
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Cargo, "codex-cli", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);

        match plan_uninstall(&harness, &opts, None, &home) {
            Err(CoreError::AmbiguousOwnership { path, evidence }) => {
                assert_eq!(path, codex);
                assert!(
                    evidence.iter().any(|e| e.contains("`npm`"))
                        && evidence.iter().any(|e| e.contains("`cargo`")),
                    "{evidence:?}"
                );
            }
            other => panic!("expected AmbiguousOwnership, got {other:?}"),
        }
        assert!(matches!(
            plan_update(&harness, &opts, None, false, Some("2.0.0"), &home),
            Err(CoreError::AmbiguousOwnership { .. })
        ));

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// Two receipts through different managers refuse, but a manager listing
    /// naming the binary proves the method, so both verbs plan through it.
    #[cfg(unix)]
    #[test]
    fn two_receipts_yield_to_a_manager_listing_that_names_the_binary() {
        let tmp = make_temp_dir("receipt-ambiguous-listed");
        let home = make_temp_dir("home-receipt-ambiguous-listed");
        let harness = HarnessId::new("codex-cli").unwrap();
        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let codex = write_version_exe(&bin_dir, "codex", "1.2.3");
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Cargo, "codex-cli", &codex),
        )
        .unwrap();
        // The listing names the package and `tmp` as the global prefix, so
        // detection derives `tmp/bin/codex`, which is the PATH hit.
        write_manager(
            &tmp,
            "npm",
            &format!(
                "if [ \"$1\" = \"prefix\" ]; then echo \"{}\"; else echo '{{\"dependencies\":{{\"@openai/codex\":{{\"version\":\"1.2.3\"}}}}}}'; fi",
                tmp.display()
            ),
        );

        // No listing proves the method: the two receipts still refuse both verbs.
        let path_opts = path_only_opts(&bin_dir, &home);
        assert!(matches!(
            plan_uninstall(&harness, &path_opts, None, &home),
            Err(CoreError::AmbiguousOwnership { .. })
        ));
        assert!(matches!(
            plan_update(&harness, &path_opts, None, false, Some("2.0.0"), &home),
            Err(CoreError::AmbiguousOwnership { .. })
        ));

        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir.clone(), tmp.clone()]),
            probe_npm: true,
            ..path_only_opts(&bin_dir, &home)
        };
        let update = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home).unwrap();
        assert_eq!(update.method, InstallMethodKind::Npm);
        let uninstall = plan_uninstall(&harness, &opts, None, &home).unwrap();
        assert_eq!(uninstall.preflight.method, InstallMethodKind::Npm);
        assert!(
            uninstall.preflight.receipt.is_none(),
            "the receipts disagree, so neither may be claimed: {:?}",
            uninstall.preflight
        );

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }
    /// A receipt that does not parse refuses both verbs outright. It never
    /// reads as no receipt, whichever copy of the harness it would name.
    #[cfg(unix)]
    #[test]
    fn an_unparseable_receipt_is_an_error_not_an_absent_one() {
        fn unparseable<T>(result: &Result<T, CoreError>) -> bool {
            matches!(
                result,
                Err(CoreError::Validation { field, .. }) if field == "install_receipt"
            )
        }
        let tmp = make_temp_dir("receipt-unparseable");
        let home = make_temp_dir("home-receipt-unparseable");
        let harness = HarnessId::new("codex-cli").unwrap();
        write_version_exe(&tmp, "codex", "1.2.3");
        fs::create_dir_all(receipts_root(&home)).unwrap();
        fs::write(
            receipt_path(&home, "codex-cli", &InstallMethodKind::Npm),
            b"{",
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);

        assert!(unparseable(&plan_update(
            &harness,
            &opts,
            None,
            false,
            Some("2.0.0"),
            &home
        )));
        assert!(unparseable(&plan_uninstall(&harness, &opts, None, &home)));

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_marks_instances_binary_missing_in_registry() {
        let tmp = make_temp_dir("uninstall-mark");
        let home = make_temp_dir("home-uninstall-mark");
        let harness = HarnessId::new("codex-cli").unwrap();
        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let binary = bin_dir.join("codex");
        fs::write(&binary, "#!/bin/sh\necho \"1.0.0\"\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&binary).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&binary, perms).unwrap();
        }
        // Registry with an instance pinning the binary absolutely.
        let reg_path = tmp.join("registry.json");
        let instance_json = serde_json::json!({
            "schema_version": 1,
            "instances": [{
                "id": "mark-id-1",
                "name": "work",
                "harness": "codex-cli",
                "config_root": tmp.join("config-root").to_string_lossy(),
                "isolation": "relocated_root",
                "origin": "created",
                "ownership": "superai_created",
                "created_at": "2026-08-26T00:00:00Z",
                "adapter_revision": "0.1.0",
                "binary": binary.to_string_lossy(),
            }]
        });
        fs::write(&reg_path, serde_json::to_string(&instance_json).unwrap()).unwrap();
        let mut registry = Registry::load(&reg_path).unwrap();

        // Simulate the uninstall: binary removed from disk.
        drop(fs::remove_file(&binary));
        let marked = mark_instances_binary_missing(&mut registry, &reg_path, &harness).unwrap();
        assert_eq!(marked, vec!["work".to_owned()]);
        // Record update: the stale absolute pin is cleared on disk.
        let reloaded = Registry::load(&reg_path).unwrap();
        let inst = reloaded.get("work").unwrap();
        assert!(
            inst.binary.is_none(),
            "stale pin must be cleared, got {:?}",
            inst.binary
        );

        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn pin_exact_binary_selection_and_wrapper_integration() {
        let tmp1 = make_temp_dir("pin1");
        let tmp2 = make_temp_dir("pin2");
        write_help_exe(&tmp1, "codex");
        fs::write(
            tmp1.join("codex"),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: codex --help\"; exit 0; fi\necho \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            tmp2.join("codex"),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: codex --help\"; exit 0; fi\necho \"0.2.0\"\n",
        )
        .unwrap();
        for dir in [&tmp1, &tmp2] {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(dir.join("codex")).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(dir.join("codex"), perms).unwrap();
        }
        let opts = DetectOptions {
            path_dirs: Some(vec![tmp1.clone(), tmp2.clone()]),
            ..path_only_opts(&tmp1, &make_temp_dir("pin-home"))
        };
        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("codex-cli").unwrap().clone();
        let detections = detect_all_for_entry(&entry, &opts);
        assert!(!detections.is_empty());

        // Pin the shadowed 0.2.0 binary exactly.
        let selected = tmp2.join("codex");
        let pin = pin_exact_binary(&detections, &selected).unwrap();
        assert_eq!(pin.path, selected);
        assert_eq!(pin.version.as_deref(), Some("0.2.0"));
        assert_eq!(
            pin.shadowed_alternatives,
            vec![tmp1.join("codex")],
            "the 0.1.0 detection is the shadowed alternative"
        );
        // Wrapper generation pins the exact absolute path the user selected.
        let exec_ref = pin_wrapper_executable(&pin).unwrap();
        let mut instance = registry_instance_for("pin-test", &tmp2);
        instance.binary = Some(exec_ref);
        let adapter = crate::adapter::GenericAdapter::new(
            HarnessId::new("codex-cli").unwrap(),
            "Codex CLI",
            crate::adapter::ProductStatus::Active,
            "docs/harness-configs/codex-cli.md",
            "2026-08-25",
            crate::state::AdapterSupport::Full,
            "test full support",
            "docs/harness-configs/codex-cli.md",
        );
        let wrapper_plan = adapter.plan_wrapper(&instance).unwrap();
        let (content, _) =
            crate::wrapper::generate_shell_wrapper(&instance, &wrapper_plan).unwrap();
        assert!(
            content.contains(selected.to_str().unwrap_or("")),
            "wrapper must embed the pinned absolute path: {content}"
        );

        // An unseen path is refused, never invented.
        let err = pin_exact_binary(&detections, &tmp2.join("nope")).unwrap_err();
        assert!(format!("{err}").contains("not among the detected"));

        drop(fs::remove_dir_all(&tmp1));
        drop(fs::remove_dir_all(&tmp2));
    }

    /// Minimal instance helper for wrapper integration tests.
    #[cfg(unix)]
    fn registry_instance_for(name: &str, root: &Path) -> crate::instance::Instance {
        crate::instance::Instance {
            id: crate::ids::InstanceId::new(format!("{name}-id").as_str()).unwrap(),
            name: crate::ids::InstanceName::new(name).unwrap(),
            harness: HarnessId::new("codex-cli").unwrap(),
            config_root: crate::paths::AbsolutePath::from_path(&root.join("cfg")).unwrap(),
            binary: None,
            wrapper: None,
            isolation: crate::state::Isolation::RelocatedRoot,
            origin: crate::state::InstanceOrigin::Created,
            ownership: crate::state::Ownership::SuperaiCreated,
            template: None,
            created_at: "2026-08-26T00:00:00Z".to_owned(),
            adapter_revision: "0.1.0".to_owned(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn post_update_strict_version_validation_rejects_wrong_version() {
        // After a "successful" update command, a detected version that does
        // not satisfy the expected available version is a typed failure.
        let tmp = make_temp_dir("update-strict");
        let home = make_temp_dir("home-update-strict");
        // Post-update detection will see 1.2.3, but the plan expected 2.0.0.
        fs::write(
            tmp.join("codex"),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: codex --help\"; exit 0; fi\necho \"1.2.3\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(tmp.join("codex")).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(tmp.join("codex"), perms).unwrap();
        }
        persist_receipt(
            &home,
            &HarnessId::new("codex-cli").unwrap(),
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &tmp.join("codex")),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let plan = UpdatePlan {
            harness: "codex-cli".to_owned(),
            route: UpdateRoute::Method,
            method: InstallMethodKind::Npm,
            package_name: "@openai/codex".to_owned(),
            current_version: Some("1.2.3".to_owned()),
            current_path: Some(tmp.join("codex")),
            available_version: Some("2.0.0".to_owned()),
            command_preview: CommandTokens {
                executable: "npm".to_owned(),
                args: vec![
                    "update".to_owned(),
                    "-g".to_owned(),
                    "@openai/codex".to_owned(),
                ],
            },
            requires_network: false,
            requires_admin: false,
            compat_impacts: Vec::new(),
            blocked: false,
            blocked_reason: None,
            docs: "https://example.com".to_owned(),
            state: PlanState::Confirmed,
        };
        let err = execute_update_with_runner(&plan, &opts, true, false, &home, &NoopSuccessRunner)
            .unwrap_err();
        assert!(
            format!("{err}").contains("does not satisfy"),
            "wrong post-update version must fail: {err}"
        );
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn update_blocks_when_availability_is_unknown() {
        let tmp = make_temp_dir("update-unknown");
        let home = make_temp_dir("home-update-unknown");
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        // An empty injected availability is an unknown: the probe never ran.
        let plan = plan_update(&harness, &opts, None, false, Some(""), &home).unwrap();
        assert!(
            plan.blocked,
            "unknown availability must block without explicit accept"
        );
        let reason = plan.blocked_reason.as_deref().unwrap_or_default();
        assert!(
            reason.to_ascii_lowercase().contains("unknown"),
            "blocked_reason must name the unknown availability: {reason}"
        );
        assert!(
            !plan.compat_impacts.is_empty(),
            "the harness-level impact must carry the blocking signal"
        );
        let accepted = plan_update(&harness, &opts, None, true, Some(""), &home).unwrap();
        assert!(!accepted.blocked, "explicit accept overrides the block");
        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// Runner that always succeeds without spawning: proves the post-update
    /// check fails on its own, not because the command failed.
    #[cfg(unix)]
    #[derive(Debug)]
    struct NoopSuccessRunner;

    #[cfg(unix)]
    impl ProcessRunner for NoopSuccessRunner {
        fn run(
            &self,
            _executable: &str,
            _args: &[String],
            _opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            Ok(ProcessOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: Some(0),
                success: true,
            })
        }
    }

    /// Runner that removes the fake binary, so post-update detection finds none.
    #[cfg(unix)]
    #[derive(Debug)]
    struct RemovingRunner {
        binary: PathBuf,
    }

    #[cfg(unix)]
    impl ProcessRunner for RemovingRunner {
        fn run(
            &self,
            _executable: &str,
            _args: &[String],
            _opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            fs::remove_file(&self.binary).map_err(|e| CoreError::Verification {
                path: self.binary.clone(),
                kind: "removing_runner".to_owned(),
                reason: format!("fake runner could not remove the binary: {e}"),
            })?;
            Ok(ProcessOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: Some(0),
                success: true,
            })
        }
    }
    #[cfg(unix)]
    #[test]
    fn accepted_update_with_unknown_availability_fails_the_post_check() {
        let tmp = make_temp_dir("update-unverifiable");
        let home = make_temp_dir("home-update-unverifiable");
        fs::write(
            tmp.join("codex"),
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: codex --help\"; exit 0; fi\necho \"2.0.0\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(tmp.join("codex")).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(tmp.join("codex"), perms).unwrap();
        }
        let opts = path_only_opts(&tmp, &home);
        persist_receipt(
            &home,
            &HarnessId::new("codex-cli").unwrap(),
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &tmp.join("codex")),
        )
        .unwrap();
        // The update command "succeeded", but nothing can prove the outcome.
        let plan = UpdatePlan {
            harness: "codex-cli".to_owned(),
            route: UpdateRoute::Method,
            method: InstallMethodKind::Npm,
            package_name: "@openai/codex".to_owned(),
            current_version: Some("1.2.3".to_owned()),
            current_path: Some(tmp.join("codex")),
            available_version: None,
            command_preview: CommandTokens {
                executable: "npm".to_owned(),
                args: vec![
                    "update".to_owned(),
                    "-g".to_owned(),
                    "@openai/codex".to_owned(),
                ],
            },
            requires_network: true,
            requires_admin: false,
            compat_impacts: Vec::new(),
            blocked: false,
            blocked_reason: None,
            docs: "https://github.com/openai/codex".to_owned(),
            state: PlanState::Confirmed,
        };
        let err = execute_update_with_runner(&plan, &opts, true, false, &home, &NoopSuccessRunner)
            .unwrap_err();
        match err {
            CoreError::Verification { kind, reason, .. } => {
                assert_eq!(kind, "version");
                assert!(
                    reason.to_ascii_lowercase().contains("cannot be verified"),
                    "unknown expected version must fail the check: {reason}"
                );
            }
            other => panic!("expected a verification failure, got {other}"),
        }
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn post_update_check_fails_when_nothing_is_detected() {
        let tmp = make_temp_dir("update-nodetect");
        let home = make_temp_dir("home-update-nodetect");
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        persist_receipt(
            &home,
            &HarnessId::new("codex-cli").unwrap(),
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let plan = UpdatePlan {
            harness: "codex-cli".to_owned(),
            route: UpdateRoute::Method,
            method: InstallMethodKind::Npm,
            package_name: "@openai/codex".to_owned(),
            current_version: Some("1.2.3".to_owned()),
            current_path: Some(codex.clone()),
            available_version: Some("2.0.0".to_owned()),
            command_preview: CommandTokens {
                executable: "npm".to_owned(),
                args: vec![
                    "update".to_owned(),
                    "-g".to_owned(),
                    "@openai/codex".to_owned(),
                ],
            },
            requires_network: true,
            requires_admin: false,
            compat_impacts: Vec::new(),
            blocked: false,
            blocked_reason: None,
            docs: "https://github.com/openai/codex".to_owned(),
            state: PlanState::Confirmed,
        };
        let runner = RemovingRunner { binary: codex };
        let err =
            execute_update_with_runner(&plan, &opts, true, false, &home, &runner).unwrap_err();
        match err {
            CoreError::Verification { kind, reason, .. } => {
                assert_eq!(kind, "version");
                assert!(
                    reason.contains("no executable"),
                    "a missing post-update detection must fail: {reason}"
                );
            }
            other => panic!("expected a verification failure, got {other}"),
        }
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    /// Runner that records every call and answers success.
    #[cfg(unix)]
    #[derive(Debug, Default)]
    struct RecordingRunner {
        calls: std::sync::Mutex<Vec<String>>,
    }

    #[cfg(unix)]
    impl ProcessRunner for RecordingRunner {
        fn run(
            &self,
            executable: &str,
            args: &[String],
            _opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(display_command(executable, args, false));
            Ok(ProcessOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: Some(0),
                success: true,
            })
        }
    }

    /// An install the caret requirement of the available version admits is
    /// current and runs nothing: 2.0.0 and 2.1.0 with 2.0.0 available.
    #[cfg(unix)]
    #[test]
    fn update_runs_nothing_when_the_install_is_already_current() {
        let tmp = make_temp_dir("update-current");
        let home = make_temp_dir("home-update-current");
        let codex = write_version_exe(&tmp, "codex", "2.0.0");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let runner = RecordingRunner::default();

        for installed in ["2.0.0", "2.1.0"] {
            write_version_exe(&tmp, "codex", installed);
            let plan = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home)
                .unwrap()
                .confirm();
            assert_eq!(
                execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap(),
                UpdateOutcome::AlreadyUpToDate {
                    version: installed.to_owned()
                },
                "an install at {installed} with 2.0.0 available"
            );
        }
        assert!(
            runner.calls.lock().unwrap().is_empty(),
            "an install that already satisfies the request must run nothing: {:?}",
            runner.calls
        );

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// The up-to-date decision and both reported versions read the binary as
    /// it is now, not the plan: a plan goes stale between preview and run.
    #[cfg(unix)]
    #[test]
    fn an_update_reads_the_binary_not_the_plan() {
        let tmp = make_temp_dir("update-stale-plan");
        let home = make_temp_dir("home-update-stale-plan");
        let codex = write_version_exe(&tmp, "codex", "2.0.0");
        persist_receipt(
            &home,
            &HarnessId::new("codex-cli").unwrap(),
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let stale = |current_version: &str| UpdatePlan {
            harness: "codex-cli".to_owned(),
            route: UpdateRoute::Method,
            method: InstallMethodKind::Npm,
            package_name: "@openai/codex".to_owned(),
            current_version: Some(current_version.to_owned()),
            current_path: Some(codex.clone()),
            available_version: Some("2.0.0".to_owned()),
            command_preview: CommandTokens {
                executable: "npm".to_owned(),
                args: vec![
                    "update".to_owned(),
                    "-g".to_owned(),
                    "@openai/codex".to_owned(),
                ],
            },
            requires_network: true,
            requires_admin: false,
            compat_impacts: Vec::new(),
            blocked: false,
            blocked_reason: None,
            docs: "https://github.com/openai/codex".to_owned(),
            state: PlanState::Confirmed,
        };

        // Planned against 1.2.3; something else brought the binary to 2.0.0
        // since. Nothing runs.
        let runner = RecordingRunner::default();
        assert_eq!(
            execute_update_with_runner(&stale("1.2.3"), &opts, false, false, &home, &runner)
                .unwrap(),
            UpdateOutcome::AlreadyUpToDate {
                version: "2.0.0".to_owned()
            }
        );
        assert!(
            runner.calls.lock().unwrap().is_empty(),
            "a binary that caught up by itself runs no command: {:?}",
            runner.calls
        );

        // The other way: the plan saw 2.0.0, the binary is back at 1.2.3. The
        // command runs; `to` is what landed, newer than the 2.0.0 on offer.
        write_version_exe(&tmp, "codex", "1.2.3");
        let runner = SimulatedNpmUpdate {
            binary: codex.clone(),
            version: "2.1.0",
        };
        assert_eq!(
            execute_update_with_runner(&stale("2.0.0"), &opts, false, false, &home, &runner)
                .unwrap(),
            UpdateOutcome::Updated {
                from: Some("1.2.3".to_owned()),
                to: "2.1.0".to_owned()
            }
        );

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// An update needs something to update: with no detection at all the
    /// plan refuses rather than pick a method for a harness that is not there.
    #[cfg(unix)]
    #[test]
    fn update_refuses_a_harness_that_is_not_installed() {
        let tmp = make_temp_dir("update-absent");
        let home = make_temp_dir("home-update-absent");
        let harness = HarnessId::new("codex-cli").unwrap();

        let err = plan_update(
            &harness,
            &path_only_opts(&tmp, &home),
            None,
            false,
            Some("2.0.0"),
            &home,
        )
        .unwrap_err();
        match &err {
            CoreError::Verification { kind, reason, .. } => {
                assert_eq!(kind, "detect");
                assert!(reason.contains("not installed"), "{reason}");
            }
            other => panic!("expected a detect verification failure, got {other:?}"),
        }

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// A binary found only through PATH, with no receipt naming it: no manager
    /// may update it. The first catalog method is not a fallback.
    #[cfg(unix)]
    #[test]
    fn update_refuses_a_path_only_detection_with_no_receipt() {
        let tmp = make_temp_dir("update-unproven");
        let home = make_temp_dir("home-update-unproven");
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();

        let err = plan_update(
            &harness,
            &path_only_opts(&tmp, &home),
            None,
            false,
            Some("2.0.0"),
            &home,
        )
        .unwrap_err();
        match &err {
            CoreError::InstallProvenanceUnknown {
                path,
                reason,
                instructions,
                ..
            } => {
                assert_eq!(path.as_deref(), Some(codex.as_path()));
                assert!(
                    reason.contains("may update it") && reason.contains("no install receipt"),
                    "{reason}"
                );
                assert!(
                    instructions.contains("update it the way it was installed")
                        && instructions.contains("https://github.com/openai/codex"),
                    "{instructions}"
                );
            }
            other => panic!("expected InstallProvenanceUnknown, got {other:?}"),
        }

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// A manager's own listing outranks the receipt, a receipt for the exact
    /// binary outranks guessing, and the reported receipt names that binary.
    #[cfg(unix)]
    #[test]
    fn a_manager_listing_outranks_the_receipt_and_a_receipt_outranks_guessing() {
        let home = make_temp_dir("home-provenance-order");
        let harness = HarnessId::new("codex-cli").unwrap();
        let entry = InstallCatalog::embedded()
            .unwrap()
            .get(&harness)
            .expect("codex-cli is in the catalog");
        let seen_by = |path: &str, source| {
            Detection::new(
                "codex-cli",
                "codex",
                PathBuf::from(path),
                source,
                crate::detect::DetectionConfidence::Medium,
            )
        };
        let proven = |detection: &Detection, verb: &str| {
            require_provenance(entry, &home, &harness, detection, verb)
        };
        let listed = seen_by("/opt/nowhere/codex", DetectionSource::Npm);

        // Listed by npm with no receipt anywhere: npm, and no receipt of it.
        assert_eq!(
            proven(&listed, "update").unwrap(),
            (InstallMethodKind::Npm, None)
        );
        // A receipt through the same manager for another copy of the harness
        // is no receipt of this binary.
        let npm_elsewhere = receipt_of(
            InstallMethodKind::Npm,
            "@openai/codex",
            Path::new("/opt/elsewhere/codex"),
        );
        persist_receipt(&home, &harness, &npm_elsewhere).unwrap();
        assert_eq!(
            proven(&listed, "update").unwrap(),
            (InstallMethodKind::Npm, None)
        );
        assert_eq!(
            proven(
                &seen_by("/opt/elsewhere/codex", DetectionSource::Path),
                "uninstall"
            )
            .unwrap(),
            (InstallMethodKind::Npm, Some(npm_elsewhere))
        );
        // Found by PATH only, the receipt for another binary: unknown.
        assert!(matches!(
            proven(
                &seen_by("/opt/nowhere/codex", DetectionSource::Path),
                "uninstall"
            ),
            Err(CoreError::InstallProvenanceUnknown { .. })
        ));
        // A PATH hit the npm listing was folded into is npm's; a folded
        // listing that names no method decides nothing.
        let mut folded = seen_by("/opt/nowhere/codex", DetectionSource::Path);
        folded.also_found_by.push(DetectionSource::Npm);
        assert_eq!(
            proven(&folded, "uninstall").unwrap(),
            (InstallMethodKind::Npm, None)
        );
        folded.also_found_by = vec![DetectionSource::SystemPackage];
        assert!(matches!(
            proven(&folded, "uninstall"),
            Err(CoreError::InstallProvenanceUnknown { .. })
        ));

        // A receipt through another manager for this binary does not outrank
        // the listing; found by PATH only, that receipt decides.
        let cargo = receipt_of(
            InstallMethodKind::Cargo,
            "codex-cli",
            Path::new("/opt/nowhere/codex"),
        );
        persist_receipt(&home, &harness, &cargo).unwrap();
        assert_eq!(
            proven(&listed, "update").unwrap(),
            (InstallMethodKind::Npm, Some(cargo.clone()))
        );
        assert_eq!(
            proven(
                &seen_by("/opt/nowhere/codex", DetectionSource::Path),
                "uninstall"
            )
            .unwrap(),
            (InstallMethodKind::Cargo, Some(cargo))
        );

        drop(fs::remove_dir_all(home));
    }

    /// grok-build's only method is the Homebrew cask: both verbs plan
    /// through it, with the macOS refusal on other hosts, as for copilot-cli.
    #[cfg(unix)]
    #[test]
    fn a_grok_build_cask_binary_plans_through_the_cask() {
        let tmp = make_temp_dir("grok-cask-listed");
        let home = make_temp_dir("home-grok-cask-listed");
        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        write_version_exe(&bin_dir, "grok", "1.0.0");
        // The listing names the cask token and `tmp` as brew's global prefix,
        // so detection derives `tmp/bin/grok`, which is the PATH hit.
        write_manager(
            &tmp,
            "brew",
            &format!(
                "if [ \"$1\" = \"list\" ] && [ \"$2\" = \"--versions\" ] && [ \"$3\" = \"grok-build\" ]; then echo 'grok-build 1.0.0'; elif [ \"$1\" = \"--prefix\" ] && [ \"$#\" -eq 1 ]; then echo '{}'; else exit 1; fi",
                tmp.display()
            ),
        );
        let harness = HarnessId::new("grok-build").unwrap();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir.clone(), tmp.clone()]),
            probe_brew: true,
            ..path_only_opts(&bin_dir, &home)
        };

        if !cfg!(target_os = "macos") {
            // Detection is platform-gated for this macOS-only entry, so
            // both planners refuse before provenance on other hosts.
            let refused = [
                plan_update(&harness, &opts, None, false, Some("1.1.0"), &home).map(|_| ()),
                plan_uninstall(&harness, &opts, None, &home).map(|_| ()),
            ];
            for result in refused {
                assert!(
                    matches!(&result, Err(CoreError::Verification { kind, .. }) if kind == "detect"),
                    "expected the platform-gated detection refusal: {result:?}"
                );
            }
            drop(fs::remove_dir_all(tmp));
            drop(fs::remove_dir_all(home));
            return;
        }
        let update = plan_update(&harness, &opts, None, false, Some("1.1.0"), &home).unwrap();
        assert_eq!(update.method, InstallMethodKind::HomebrewCask);
        assert_eq!(update.package_name, "grok-build");
        assert_eq!(
            update.command_preview.args,
            ["upgrade", "--cask", "grok-build"]
        );
        match plan_uninstall(&harness, &opts, None, &home) {
            Ok(uninstall) => {
                assert_eq!(uninstall.preflight.method, InstallMethodKind::HomebrewCask);
                assert_eq!(uninstall.preflight.package_id, "grok-build");
                assert_eq!(
                    uninstall.command_preview.args,
                    ["uninstall", "--cask", "grok-build"]
                );
            }
            // Casks exist on macOS alone; elsewhere the planner refuses the
            // cask itself once provenance names it.
            Err(CoreError::Validation { field, reason }) => {
                assert_eq!(field, "method");
                assert!(reason.contains("cask requires macOS"), "{reason}");
            }
            other => panic!(
                "expected the cask's uninstall or the planner's refusal of it, got {other:?}"
            ),
        }

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }
    #[test]
    fn pipx_and_uv_detections_prove_their_methods() {
        let home = crate::test_util::temp_dir_unique("home-pipx-uv-prov");
        let harness = HarnessId::new("aider").unwrap();
        let entry = InstallCatalog::embedded()
            .unwrap()
            .get(&harness)
            .expect("aider is in the catalog");
        let pipx_hit = Detection::new(
            "aider",
            "aider",
            PathBuf::from("/opt/nowhere/aider"),
            DetectionSource::Pipx,
            crate::detect::DetectionConfidence::Medium,
        );
        assert_eq!(
            require_provenance(entry, &home, &harness, &pipx_hit, "update").unwrap(),
            (InstallMethodKind::Pipx, None)
        );
        let uv_hit = Detection::new(
            "aider",
            "aider",
            PathBuf::from("/opt/nowhere/aider"),
            DetectionSource::Uv,
            crate::detect::DetectionConfidence::Medium,
        );
        assert_eq!(
            require_provenance(entry, &home, &harness, &uv_hit, "uninstall").unwrap(),
            (InstallMethodKind::Uv, None)
        );
    }

    /// Fake package manager: a `#!/bin/sh` script with the given body.
    #[cfg(unix)]
    fn write_manager(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
    }

    /// A binary on PATH that npm's own listing names too is npm's, with no
    /// receipt anywhere or with one through another manager.
    #[cfg(unix)]
    #[test]
    fn a_binary_on_path_that_npm_lists_plans_through_npm() {
        let tmp = make_temp_dir("npm-listed");
        let home = make_temp_dir("home-npm-listed");
        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let codex = write_version_exe(&bin_dir, "codex", "1.2.3");
        // The listing names the package and `tmp` as the global prefix, so
        // detection derives `tmp/bin/codex`, which is the PATH hit.
        write_manager(
            &tmp,
            "npm",
            &format!(
                "if [ \"$1\" = \"prefix\" ]; then echo \"{}\"; else echo '{{\"dependencies\":{{\"@openai/codex\":{{\"version\":\"1.2.3\"}}}}}}'; fi",
                tmp.display()
            ),
        );
        let harness = HarnessId::new("codex-cli").unwrap();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir.clone(), tmp.clone()]),
            probe_npm: true,
            ..path_only_opts(&bin_dir, &home)
        };

        let update = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home).unwrap();
        assert_eq!(update.method, InstallMethodKind::Npm);
        assert_eq!(update.current_path.as_deref(), Some(codex.as_path()));
        assert_eq!(
            update.command_preview.args,
            ["update", "-g", "@openai/codex"]
        );
        let uninstall = plan_uninstall(&harness, &opts, None, &home).unwrap();
        assert_eq!(uninstall.preflight.method, InstallMethodKind::Npm);
        assert!(uninstall.preflight.receipt.is_none());

        // Pinned as the configured binary too, it is hit twice; the PATH hit
        // that wins still carries the listing.
        let opts = DetectOptions {
            configured_binary: Some(codex.clone()),
            ..opts
        };
        let update = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home).unwrap();
        assert_eq!(update.method, InstallMethodKind::Npm);
        assert_eq!(update.current_path.as_deref(), Some(codex.as_path()));

        let cargo = receipt_of(InstallMethodKind::Cargo, "codex-cli", &codex);
        persist_receipt(&home, &harness, &cargo).unwrap();
        let update = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home).unwrap();
        assert_eq!(update.method, InstallMethodKind::Npm);
        let uninstall = plan_uninstall(&harness, &opts, None, &home).unwrap();
        assert_eq!(uninstall.preflight.method, InstallMethodKind::Npm);
        assert_eq!(uninstall.preflight.receipt, Some(cargo));

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// A mise shim on PATH is mise's install: both verbs plan through mise
    /// with no receipt anywhere.
    #[cfg(unix)]
    #[test]
    fn a_mise_shim_on_path_plans_through_mise() {
        let home = make_temp_dir("home-mise-shim");
        let shim_dir = home.join(".local/share/mise/shims");
        fs::create_dir_all(&shim_dir).unwrap();
        write_version_exe(&shim_dir, "codex", "1.2.3");
        // A mise that is present but manages nothing, so the shim is all it
        // reports; a fake, so no real one is asked.
        write_manager(
            &home,
            "mise",
            "if [ \"$1\" = \"--version\" ]; then echo \"2024.1.0\"; else exit 1; fi",
        );
        let harness = HarnessId::new("codex-cli").unwrap();
        let opts = DetectOptions {
            path_dirs: Some(vec![shim_dir.clone(), home.clone()]),
            probe_mise: true,
            ..path_only_opts(&shim_dir, &home)
        };

        let update = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home).unwrap();
        assert_eq!(update.method, InstallMethodKind::Mise);
        assert_eq!(update.command_preview.executable, "mise");
        assert_eq!(update.command_preview.args, ["upgrade", "codex"]);
        let uninstall = plan_uninstall(&harness, &opts, None, &home).unwrap();
        assert_eq!(uninstall.preflight.method, InstallMethodKind::Mise);
        assert!(uninstall.preflight.receipt.is_none());

        drop(fs::remove_dir_all(home));
    }

    /// A cask answers `brew list --versions` like a formula; both verbs then
    /// plan through the cask method, with or without a receipt naming it.
    #[cfg(unix)]
    #[test]
    fn a_cask_installed_binary_plans_through_the_cask() {
        let tmp = make_temp_dir("cask-listed");
        let home = make_temp_dir("home-cask-listed");
        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let copilot = write_version_exe(&bin_dir, "copilot", "1.2.3");
        // The listing names the cask token and `tmp` as brew's global prefix,
        // so detection derives `tmp/bin/copilot`, which is the PATH hit.
        write_manager(
            &tmp,
            "brew",
            &format!(
                "if [ \"$1\" = \"list\" ] && [ \"$2\" = \"--versions\" ] && [ \"$3\" = \"copilot-cli\" ]; then echo 'copilot-cli 1.2.3'; elif [ \"$1\" = \"--prefix\" ] && [ \"$#\" -eq 1 ]; then echo '{}'; else exit 1; fi",
                tmp.display()
            ),
        );
        let harness = HarnessId::new("copilot-cli").unwrap();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir.clone(), tmp.clone()]),
            probe_brew: true,
            ..path_only_opts(&bin_dir, &home)
        };
        let plans_through_the_cask = |receipt: Option<&InstallReceipt>| {
            let update = plan_update(&harness, &opts, None, false, Some("1.3.0"), &home).unwrap();
            assert_eq!(update.method, InstallMethodKind::HomebrewCask);
            assert_eq!(update.package_name, "copilot-cli");
            assert_eq!(
                update.command_preview.args,
                ["upgrade", "--cask", "copilot-cli"]
            );
            match plan_uninstall(&harness, &opts, None, &home) {
                Ok(uninstall) => {
                    assert_eq!(uninstall.preflight.method, InstallMethodKind::HomebrewCask);
                    assert_eq!(uninstall.preflight.package_id, "copilot-cli");
                    assert_eq!(uninstall.preflight.receipt.as_ref(), receipt);
                    assert_eq!(
                        uninstall.command_preview.args,
                        ["uninstall", "--cask", "copilot-cli"]
                    );
                }
                // Casks exist on macOS alone; elsewhere the planner refuses the
                // cask itself once provenance names it.
                Err(CoreError::Validation { field, reason }) => {
                    assert_eq!(field, "method");
                    assert!(reason.contains("cask requires macOS"), "{reason}");
                }
                other => panic!(
                    "expected the cask's uninstall or the planner's refusal of it, got {other:?}"
                ),
            }
        };

        plans_through_the_cask(None);

        let cask = receipt_of(InstallMethodKind::HomebrewCask, "copilot-cli", &copilot);
        persist_receipt(&home, &harness, &cask).unwrap();
        plans_through_the_cask(Some(&cask));

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// Toride runner standing in for `npm update -g`: records every spec and
    /// raises the fake `codex` binary to 2.0.0, as a real update would.
    #[cfg(unix)]
    struct UpgradingSpyRunner {
        specs: std::sync::Arc<std::sync::Mutex<Vec<toride_runner::CommandSpec>>>,
        binary: PathBuf,
    }

    #[cfg(unix)]
    impl toride_runner::Runner for UpgradingSpyRunner {
        fn run(
            &self,
            spec: &toride_runner::CommandSpec,
        ) -> toride_runner::Result<toride_runner::CommandOutput> {
            self.specs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(spec.clone());
            let script = "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: codex --help\"; exit 0; fi\necho \"2.1.0\"\n";
            fs::write(&self.binary, script).map_err(|e| toride_runner::Error::Io(e.to_string()))?;
            Ok(toride_runner::CommandOutput::from_stdout("updated"))
        }
    }

    /// The runner seam routes toride's own update argv through the bridge
    /// under its forced posture, and only when the binary is behind.
    #[cfg(unix)]
    #[test]
    fn update_routes_through_the_toride_backend_under_the_runner_seam() {
        let tmp = make_temp_dir("update-routed");
        let home = make_temp_dir("home-update-routed");
        let codex = write_version_exe(&tmp, "codex", "2.0.0");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let specs = || {
            recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        let runner = BridgeRunner {
            bridge: TorideBridge::with_runner(std::sync::Arc::new(UpgradingSpyRunner {
                specs: std::sync::Arc::clone(&recorded),
                binary: codex,
            })),
        };

        // Current and available agree on 2.0.0: nothing to run.
        let plan = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home)
            .unwrap()
            .confirm();
        assert!(!plan.blocked);
        assert_eq!(plan.command_preview.executable, "npm");
        assert_eq!(
            plan.command_preview.args,
            [
                "update".to_owned(),
                "-g".to_owned(),
                "@openai/codex".to_owned()
            ]
        );
        assert_eq!(
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap(),
            UpdateOutcome::AlreadyUpToDate {
                version: "2.0.0".to_owned()
            }
        );
        assert!(
            specs().is_empty(),
            "an install at the available version runs no command: {:?}",
            specs()
        );

        // One minor behind, same major: the routed update runs exactly once
        // and the strict post-check sees the version it landed.
        let plan = plan_update(&harness, &opts, None, false, Some("2.1.0"), &home)
            .unwrap()
            .confirm();
        assert!(!plan.blocked);
        assert_eq!(
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap(),
            UpdateOutcome::Updated {
                from: Some("2.0.0".to_owned()),
                to: "2.1.0".to_owned()
            }
        );
        let specs = specs();
        assert_eq!(specs.len(), 1, "npm update is one command");
        assert_eq!(specs[0].program, "npm");
        assert_eq!(specs[0].args, ["update", "-g", "@openai/codex"]);
        assert!(specs[0].clear_env, "the bridge posture is forced");
        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// An npm update plan for `codex-cli`, from `binary` at 2.0.0 to 2.1.0,
    /// needing elevation or not.
    #[cfg(unix)]
    fn npm_update_plan(binary: PathBuf, requires_admin: bool) -> UpdatePlan {
        UpdatePlan {
            harness: "codex-cli".to_owned(),
            route: UpdateRoute::Method,
            method: InstallMethodKind::Npm,
            package_name: "@openai/codex".to_owned(),
            current_version: Some("2.0.0".to_owned()),
            current_path: Some(binary),
            available_version: Some("2.1.0".to_owned()),
            command_preview: CommandTokens {
                executable: "npm".to_owned(),
                args: vec![
                    "update".to_owned(),
                    "-g".to_owned(),
                    "@openai/codex".to_owned(),
                ],
            },
            requires_network: true,
            requires_admin,
            compat_impacts: Vec::new(),
            blocked: false,
            blocked_reason: None,
            docs: "https://example.com/admin".to_owned(),
            state: PlanState::Confirmed,
        }
    }

    /// An entry that needs admin refuses the update before anything runs: no probe, no package
    /// manager. With the flag off the same plan updates through the backend once.
    #[cfg(unix)]
    #[test]
    fn an_update_needing_elevation_runs_nothing() {
        let tmp = make_temp_dir("update-elevation");
        let home = make_temp_dir("home-update-elevation");
        let codex = write_probed_exe(&tmp, "codex", "2.0.0");
        persist_receipt(
            &home,
            &HarnessId::new("codex-cli").unwrap(),
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let probes = tmp.join("probes.log");
        let opts = path_only_opts(&tmp, &home);
        let mut plan = npm_update_plan(codex.clone(), true);
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let specs = || {
            recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        let runner = BridgeRunner {
            bridge: TorideBridge::with_runner(std::sync::Arc::new(UpgradingSpyRunner {
                specs: std::sync::Arc::clone(&recorded),
                binary: codex,
            })),
        };

        elevation_refusal(
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner),
            "codex-cli",
            "update",
            &plan.docs,
        );
        assert!(specs().is_empty(), "no update command may run");
        assert!(!probes.exists(), "no detection probe may run");

        plan.requires_admin = false;
        assert_eq!(
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap(),
            UpdateOutcome::Updated {
                from: Some("2.0.0".to_owned()),
                to: "2.1.0".to_owned()
            }
        );
        assert!(probes.exists(), "detection probes as usual");
        let specs = specs();
        assert_eq!(specs.len(), 1, "npm update is one command");
        assert_eq!(specs[0].program, "npm");
        assert_eq!(specs[0].args, ["update", "-g", "@openai/codex"]);
    }

    /// Toride runner standing in for `npm install`: records every spec and
    /// lands the fake `claude` binary the post-install detection needs.
    #[cfg(unix)]
    struct InstallingSpyRunner {
        specs: std::sync::Arc<std::sync::Mutex<Vec<toride_runner::CommandSpec>>>,
        install_dir: PathBuf,
    }

    #[cfg(unix)]
    impl toride_runner::Runner for InstallingSpyRunner {
        fn run(
            &self,
            spec: &toride_runner::CommandSpec,
        ) -> toride_runner::Result<toride_runner::CommandOutput> {
            self.specs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(spec.clone());
            let script = "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: claude --help\"; exit 0; fi\necho \"1.2.3\"\n";
            let binary = self.install_dir.join("claude");
            fs::write(&binary, script).map_err(|e| toride_runner::Error::Io(e.to_string()))?;
            let mut perms = fs::metadata(&binary)
                .map_err(|e| toride_runner::Error::Io(e.to_string()))?
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&binary, perms)
                .map_err(|e| toride_runner::Error::Io(e.to_string()))?;
            Ok(toride_runner::CommandOutput::from_stdout("installed"))
        }
    }

    #[cfg(unix)]
    #[test]
    fn routed_install_runs_the_toride_backend_and_persists_a_receipt() {
        let tmp = make_temp_dir("install-routed");
        let home = make_temp_dir("home-install-routed");
        let opts = path_only_opts(&tmp, &home);
        let plan = InstallPlan {
            harness: "claude-code".to_owned(),
            method: InstallMethodKind::Npm,
            package_name: "@anthropic-ai/claude-code".to_owned(),
            version: Some("1.2.3".to_owned()),
            channel: None,
            platform_os: "linux".to_owned(),
            platform_arch: "x86_64".to_owned(),
            command_preview: CommandTokens {
                executable: "npm".to_owned(),
                args: vec![
                    "install".to_owned(),
                    "-g".to_owned(),
                    "@anthropic-ai/claude-code@1.2.3".to_owned(),
                ],
            },
            requires_network: true,
            requires_admin: false,
            conflicts: Vec::new(),
            expected_executable: PathBuf::from("/usr/local/bin/claude"),
            docs: "https://code.claude.com/docs".to_owned(),
            version_availability: crate::install_plan::VersionAvailability::Available {
                resolved: Some("1.2.3".to_owned()),
            },
            external_install: None,
            destination_writable: true,
            state: PlanState::Confirmed,
        };
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let spy = InstallingSpyRunner {
            specs: std::sync::Arc::clone(&recorded),
            install_dir: tmp.clone(),
        };
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy));
        let receipt = execute_and_verify_with_bridge(&plan, &opts, false, &home, &bridge)
            .unwrap()
            .expect("a verified fresh install must claim a receipt");
        assert_eq!(receipt.method, InstallMethodKind::Npm);
        assert_eq!(receipt.version, "1.2.3");
        let specs = recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(!specs.is_empty(), "the routed install must run a command");
        assert_eq!(specs[0].program, "npm");
        assert_eq!(
            specs[0].args,
            ["install", "-g", "@anthropic-ai/claude-code@1.2.3"]
        );
        assert!(specs[0].clear_env, "the bridge posture is forced");
        assert_eq!(
            receipt_for_path(
                &home,
                &HarnessId::new("claude-code").unwrap(),
                &tmp.join("claude")
            )
            .unwrap(),
            Some(receipt),
            "the receipt must persist after verification and name the installed binary"
        );
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[test]
    fn uninstall_refuses_external_methods_typed() {
        let plan = UninstallPlan {
            preflight: UninstallPreflight {
                harness: "cline".to_owned(),
                package_id: "cline-vscode-extension".to_owned(),
                method: InstallMethodKind::Direct,
                path: crate::test_util::tmp_abs("cline-direct"),
                all_paths: Vec::new(),
                referencing_instances: Vec::new(),
                referencing_wrappers: Vec::new(),
                shared: false,
                receipt: None,
                preserved: Vec::new(),
            },
            command_preview: CommandTokens {
                executable: "open".to_owned(),
                args: vec!["https://docs.cline.bot".to_owned()],
            },
            requires_network: false,
            requires_admin: false,
            docs: "https://docs.cline.bot".to_owned(),
            state: PlanState::Confirmed,
        };
        let err = execute_uninstall(
            &plan,
            &path_only_opts(Path::new("/nowhere"), Path::new("/nowhere")),
            false,
            Path::new("/nowhere"),
        )
        .unwrap_err();
        match err {
            CoreError::ExternalInstallRequired {
                harness,
                instructions,
            } => {
                assert_eq!(harness, "cline");
                assert!(instructions.contains("manual uninstall"), "{instructions}");
            }
            other => panic!("expected ExternalInstallRequired, got {other:?}"),
        }
    }

    /// An uninstall plan for `codex-cli` through `method` that runs exactly
    /// `command`, needing elevation or not.
    #[cfg(unix)]
    fn uninstall_plan(
        method: InstallMethodKind,
        package_id: &str,
        command: CommandTokens,
        requires_admin: bool,
    ) -> UninstallPlan {
        UninstallPlan {
            preflight: UninstallPreflight {
                harness: "codex-cli".to_owned(),
                package_id: package_id.to_owned(),
                method,
                path: PathBuf::from("/usr/local/bin/codex"),
                all_paths: vec![PathBuf::from("/usr/local/bin/codex")],
                referencing_instances: Vec::new(),
                referencing_wrappers: Vec::new(),
                shared: false,
                receipt: None,
                preserved: Vec::new(),
            },
            command_preview: command,
            requires_network: false,
            requires_admin,
            docs: "https://example.com/admin".to_owned(),
            state: PlanState::Confirmed,
        }
    }

    /// An entry that needs admin refuses the uninstall before the package manager is asked.
    /// With the flag off the same plan uninstalls through the backend.
    #[cfg(unix)]
    #[test]
    fn an_uninstall_needing_elevation_runs_nothing() {
        let tmp = make_temp_dir("uninstall-elevation");
        let home = make_temp_dir("home-uninstall-elevation");
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let legit = plan_uninstall(&harness, &opts, None, &home)
            .unwrap()
            .confirm();
        let admin_docs = legit.docs.clone();
        let plan = |requires_admin| {
            let mut plan = legit.clone();
            plan.requires_admin = requires_admin;
            plan
        };
        let spy = crate::toride_bridge::test_support::SpyRunner::default();
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy.clone()));

        elevation_refusal(
            execute_uninstall_with_bridge(&plan(true), &opts, false, &home, &bridge),
            "codex-cli",
            "uninstall",
            &admin_docs,
        );
        assert!(spy.recorded().is_empty(), "no uninstall command may run");

        let out =
            execute_uninstall_with_bridge(&plan(false), &opts, false, &home, &bridge).unwrap();
        assert!(out.success);
        let recorded = spy.recorded();
        assert_eq!(recorded.len(), 1, "npm uninstall is one command");
        assert_eq!(recorded[0].program, "npm");
        assert_eq!(recorded[0].args, ["uninstall", "-g", "@openai/codex"]);
    }

    /// The combined flow refuses an entry needing admin before the command runs, so no
    /// instance is marked and the registry stays as written. With the flag off the pin clears.
    #[cfg(unix)]
    #[test]
    fn an_uninstall_needing_elevation_leaves_the_registry_alone() {
        let tmp = make_temp_dir("uninstall-elevation-mark");
        let home = make_temp_dir("home-uninstall-elevation-mark");
        // A mise plan runs its own tokens, here a script that leaves a marker
        // instead of `mise uninstall codex`.
        let marker = tmp.join("ran-marker");
        write_manager(
            &tmp,
            "uninstall-cmd",
            &format!("printf x >> \"{}\"", marker.display()),
        );
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Mise, "codex", &codex),
        )
        .unwrap();
        let mut opts = path_only_opts(&tmp, &home);
        opts.runner = Some(std::sync::Arc::new(FailingMiseRunner {
            script: tmp.join("uninstall-cmd").display().to_string(),
        }));
        let legit = plan_uninstall(&harness, &opts, None, &home)
            .unwrap()
            .confirm();
        let admin_docs = legit.docs.clone();
        let plan = |requires_admin| {
            let mut plan = legit.clone();
            plan.requires_admin = requires_admin;
            plan
        };
        let reg_path = tmp.join("registry.json");
        // The pinned binary is absent, so a marking step would clear the pin.
        let instance_json = serde_json::json!({
            "schema_version": 1,
            "instances": [{
                "id": "elevation-id-1",
                "name": "work",
                "harness": "codex-cli",
                "config_root": tmp.join("config-root").to_string_lossy(),
                "isolation": "relocated_root",
                "origin": "created",
                "ownership": "superai_created",
                "created_at": "2026-08-26T00:00:00Z",
                "adapter_revision": "0.1.0",
                "binary": tmp.join("codex-absent-pin").to_string_lossy(),
            }]
        });
        let before = serde_json::to_string(&instance_json).unwrap();
        fs::write(&reg_path, &before).unwrap();
        let mut registry = Registry::load(&reg_path).unwrap();
        let pin_of = |name: &str| {
            Registry::load(&reg_path)
                .unwrap()
                .get(name)
                .unwrap()
                .binary
                .clone()
        };

        elevation_refusal(
            execute_uninstall_and_mark(
                &plan(true),
                &opts,
                false,
                &home,
                Some((&mut registry, &reg_path)),
            ),
            "codex-cli",
            "uninstall",
            &admin_docs,
        );
        assert!(!marker.exists(), "no uninstall command may run");
        assert_eq!(
            fs::read_to_string(&reg_path).unwrap(),
            before,
            "the registry must not be rewritten"
        );
        assert!(
            pin_of("work").is_some(),
            "no instance may be marked binary-missing"
        );

        let (out, binary_missing) = execute_uninstall_and_mark(
            &plan(false),
            &opts,
            false,
            &home,
            Some((&mut registry, &reg_path)),
        )
        .unwrap();
        assert!(out.success);
        assert!(marker.exists(), "the uninstall command must run");
        assert_eq!(binary_missing, vec!["work".to_owned()]);
        assert!(
            pin_of("work").is_none(),
            "the stale pin is cleared once the uninstall ran"
        );
    }

    /// A plan that needs elevation is refused as such even where another
    /// guard would refuse it too: that order is part of what the executor promises.
    #[cfg(unix)]
    #[test]
    fn elevation_is_refused_before_every_other_guard() {
        let nowhere = Path::new("/opt/nowhere");
        let opts = path_only_opts(nowhere, nowhere);

        // Install: also an external plan, which refuses typed on its own.
        let mut install = marker_plan(nowhere);
        install.requires_admin = true;
        install.external_install = Some(crate::install_plan::ExternalInstall {
            docs: "https://example.com/install".to_owned(),
            reason: "external install".to_owned(),
        });
        elevation_refusal(
            execute_and_verify(&install, &opts, false, nowhere),
            "claude-code",
            "install",
            &install.docs,
        );

        // Update: also blocked, which refuses without an explicit accept.
        let mut update = npm_update_plan(nowhere.join("codex"), true);
        update.blocked = true;
        update.blocked_reason = Some("major bump".to_owned());
        elevation_refusal(
            execute_update_with_runner(&update, &opts, false, false, nowhere, &PanickingRunner),
            "codex-cli",
            "update",
            &update.docs,
        );

        // Uninstall: also an `rm` preview, which the preflight guards refuse.
        let uninstall = uninstall_plan(
            InstallMethodKind::Npm,
            "@openai/codex",
            CommandTokens {
                executable: "rm".to_owned(),
                args: vec!["-rf".to_owned()],
            },
            true,
        );
        let spy = crate::toride_bridge::test_support::SpyRunner::default();
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy.clone()));
        elevation_refusal(
            execute_uninstall_with_bridge(&uninstall, &opts, false, nowhere, &bridge),
            "codex-cli",
            "uninstall",
            &uninstall.docs,
        );
        assert!(spy.recorded().is_empty(), "no uninstall command may run");
    }

    /// A plan is data: one that says its entry needs no administrator is held
    /// against the catalog, and the entry's own claim refuses it before anything runs.
    #[cfg(unix)]
    #[test]
    fn an_entry_needing_elevation_refuses_a_plan_that_says_otherwise() {
        let nowhere = Path::new("/opt/nowhere");
        let opts = path_only_opts(nowhere, nowhere);
        let mut entry = entry_for("codex-cli").clone();
        entry.requires_admin = true;
        let request =
            InstallRequest::new(HarnessId::new("codex-cli").unwrap(), InstallMethodKind::Npm);
        let install = crate::install_plan::plan_install_for_entry_with_probe(
            &request,
            entry_for("codex-cli"),
            "linux",
            "x86_64",
            &LatestProbe,
        )
        .unwrap();
        assert!(!install.requires_admin && install.state == PlanState::Preview);
        elevation_refusal(
            execute_and_verify_for_entry(
                &install,
                &entry,
                &opts,
                false,
                nowhere,
                &TorideBridge::new(),
            ),
            "codex-cli",
            "install",
            &entry.docs,
        );

        let update = npm_update_plan(nowhere.join("codex"), false);
        elevation_refusal(
            execute_update_for_entry(
                &update,
                &entry,
                &opts,
                false,
                false,
                nowhere,
                &PanickingRunner,
            ),
            "codex-cli",
            "update",
            &entry.docs,
        );

        let uninstall = uninstall_plan(
            InstallMethodKind::Npm,
            "@openai/codex",
            CommandTokens {
                executable: "npm".to_owned(),
                args: vec![
                    "uninstall".to_owned(),
                    "-g".to_owned(),
                    "@openai/codex".to_owned(),
                ],
            },
            false,
        );
        let spy = crate::toride_bridge::test_support::SpyRunner::default();
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy.clone()));
        elevation_refusal(
            execute_uninstall_for_entry(&uninstall, &entry, &opts, false, nowhere, &bridge),
            "codex-cli",
            "uninstall",
            &entry.docs,
        );
        assert!(spy.recorded().is_empty(), "no uninstall command may run");
    }

    /// `codex-cli` at 2.0.0 with a superai receipt, one plan of each kind as
    /// its planner builds it, and a spy standing in for every package manager.
    #[cfg(unix)]
    struct Planned {
        opts: DetectOptions,
        install: InstallPlan,
        update: UpdatePlan,
        uninstall: UninstallPlan,
        spy: crate::toride_bridge::test_support::SpyRunner,
        bridge: TorideBridge,
        /// What the fake binary logged while it was planned and installed for.
        probes_log: String,
    }

    #[cfg(unix)]
    fn planned(tmp: &Path, home: &Path) -> Planned {
        let codex = write_probed_exe(tmp, "codex", "2.0.0");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(tmp, home);
        let spy = crate::toride_bridge::test_support::SpyRunner::default();
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy.clone()));
        let request =
            InstallRequest::new(harness.clone(), InstallMethodKind::Npm).with_version("2.1.0");
        let install = crate::install_plan::plan_install_for_entry_with_probe(
            &request,
            entry_for("codex-cli"),
            "linux",
            "x86_64",
            &LatestProbe,
        )
        .unwrap();
        let update = plan_update(&harness, &opts, None, false, Some("2.1.0"), home).unwrap();
        let uninstall = plan_uninstall(&harness, &opts, None, home).unwrap();
        Planned {
            opts,
            install,
            update,
            uninstall,
            spy,
            bridge,
            probes_log: fs::read_to_string(tmp.join("probes.log")).unwrap_or_default(),
        }
    }

    /// The typed refusal for an operation on `codex-cli`.
    #[cfg(unix)]
    fn preview_refusal<T: std::fmt::Debug>(result: Result<T, CoreError>, operation: &'static str) {
        let err = result.expect_err("a preview must be refused");
        assert!(
            matches!(
                &err,
                CoreError::PlanNotConfirmed { harness, operation: got }
                    if harness == "codex-cli" && *got == operation
            ),
            "{operation}: expected PlanNotConfirmed, got {err:?}"
        );
    }

    /// A plan straight from a planner is the preview it was built as: every
    /// executor refuses it typed, and nothing is probed, launched or written.
    #[cfg(unix)]
    #[test]
    fn a_preview_plan_is_refused_before_any_child_runs() {
        let tmp = make_temp_dir("preview-refused");
        let home = make_temp_dir("home-preview-refused");
        let Planned {
            opts,
            install,
            update,
            uninstall,
            spy,
            bridge,
            probes_log,
        } = planned(&tmp, &home);
        let receipts = load_receipts(&home).unwrap().len();
        let nothing_ran = || {
            assert_eq!(
                fs::read_to_string(tmp.join("probes.log")).unwrap_or_default(),
                probes_log,
                "no detection probe may run"
            );
            assert!(spy.recorded().is_empty(), "no command may run");
            assert_eq!(load_receipts(&home).unwrap().len(), receipts);
            assert!(tmp.join("codex").exists(), "an uninstall runs nothing");
        };

        preview_refusal(
            execute_and_verify_for_entry(
                &install,
                entry_for("codex-cli"),
                &opts,
                false,
                &home,
                &bridge,
            ),
            "install",
        );
        preview_refusal(
            execute_update_with_runner(&update, &opts, false, false, &home, &PanickingRunner),
            "update",
        );
        preview_refusal(
            execute_uninstall_with_bridge(&uninstall, &opts, false, &home, &bridge),
            "uninstall",
        );
        nothing_ran();

        // Confirmation is no part of a serialized plan: every kind read back
        // from data is a preview again, to be confirmed again.
        let rt_install: InstallPlan =
            serde_json::from_str(&serde_json::to_string(&install.confirm()).unwrap()).unwrap();
        let rt_update: UpdatePlan =
            serde_json::from_str(&serde_json::to_string(&update.confirm()).unwrap()).unwrap();
        let rt_uninstall: UninstallPlan =
            serde_json::from_str(&serde_json::to_string(&uninstall.confirm()).unwrap()).unwrap();
        assert_eq!(rt_install.state, PlanState::Preview);
        assert_eq!(rt_update.state, PlanState::Preview);
        assert_eq!(rt_uninstall.state, PlanState::Preview);
        preview_refusal(
            execute_and_verify_for_entry(
                &rt_install,
                entry_for("codex-cli"),
                &opts,
                false,
                &home,
                &bridge,
            ),
            "install",
        );
        preview_refusal(
            execute_update_with_runner(&rt_update, &opts, false, false, &home, &PanickingRunner),
            "update",
        );
        preview_refusal(
            execute_uninstall_with_bridge(&rt_uninstall, &opts, false, &home, &bridge),
            "uninstall",
        );
        nothing_ran();
    }

    /// Confirmed, each plan reaches its package manager exactly once: the
    /// install and the uninstall through the spy, the update landing 2.1.0.
    #[cfg(unix)]
    #[test]
    fn a_confirmed_plan_runs() {
        let tmp = make_temp_dir("preview-confirmed");
        let home = make_temp_dir("home-preview-confirmed");
        let Planned {
            opts,
            install,
            update,
            uninstall,
            spy,
            bridge,
            ..
        } = planned(&tmp, &home);

        let installed = execute_and_verify_for_entry(
            &install.confirm(),
            entry_for("codex-cli"),
            &opts,
            false,
            &home,
            &bridge,
        );
        // The spy changes no binary, so the unchanged install is not claimed.
        assert_eq!(installed.unwrap(), None);
        assert_eq!(spy.recorded().len(), 1, "a confirmed install runs once");

        let runner = SimulatedNpmUpdate {
            binary: tmp.join("codex"),
            version: "2.1.0",
        };
        assert_eq!(
            execute_update_with_runner(&update.confirm(), &opts, false, false, &home, &runner)
                .unwrap(),
            UpdateOutcome::Updated {
                from: Some("2.0.0".to_owned()),
                to: "2.1.0".to_owned()
            }
        );
        assert!(
            execute_uninstall_with_bridge(&uninstall.confirm(), &opts, false, &home, &bridge)
                .unwrap()
                .success
        );
        let recorded = spy.recorded();
        assert_eq!(recorded.len(), 2, "a confirmed uninstall runs once");
        assert_eq!(recorded[1].args, ["uninstall", "-g", "@openai/codex"]);
    }

    /// An app bundle on disk proves no cask. With no receipt naming it the
    /// refusal is the typed one that says how to proceed; a receipt still
    /// proves the method.
    #[cfg(unix)]
    #[test]
    fn an_app_bundle_alone_proves_no_install_method() {
        let home = make_temp_dir("home-app-bundle");
        let harness = HarnessId::new("cline").unwrap();
        let bundle = PathBuf::from("/Applications/Visual Studio Code.app");
        let found = Detection::new(
            "cline",
            "cline",
            bundle.clone(),
            DetectionSource::AppBundle,
            crate::detect::DetectionConfidence::High,
        );

        assert!(matches!(
            resolve_provenance(entry_for("cline"), &home, &harness, &found),
            Ok(Provenance::None)
        ));
        let err =
            require_provenance(entry_for("cline"), &home, &harness, &found, "update").unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::InstallProvenanceUnknown { path, instructions, .. }
                    if path.as_deref() == Some(bundle.as_path())
                        && instructions.contains("update it the way it was installed")
            ),
            "{err:?}"
        );

        let receipt = receipt_of(InstallMethodKind::Npm, "cline", &bundle);
        persist_receipt(&home, &harness, &receipt).unwrap();
        assert!(matches!(
            resolve_provenance(entry_for("cline"), &home, &harness, &found),
            Ok(Provenance::Method {
                method: InstallMethodKind::Npm,
                receipt: Some(_),
            })
        ));
    }

    /// A probe that answers every package with the same version, so a plan
    /// can be built without a registry.
    #[cfg(unix)]
    struct LatestProbe;

    #[cfg(unix)]
    impl crate::install_plan::VersionProbe for LatestProbe {
        fn check_availability(
            &self,
            _method: &InstallMethodKind,
            _package: &str,
            _requested: Option<&str>,
        ) -> crate::install_plan::VersionAvailability {
            crate::install_plan::VersionAvailability::Available {
                resolved: Some("2.1.0".to_owned()),
            }
        }
    }

    /// The embedded catalog's entry for `harness`.
    #[cfg(unix)]
    fn entry_for(harness: &str) -> &'static InstallCatalogEntry {
        InstallCatalog::embedded()
            .unwrap()
            .get(&HarnessId::new(harness).unwrap())
            .unwrap()
    }

    /// Fixture for a vendor-installed `claude` symlink into
    /// `.local/share/claude/versions/1.2.3/claude`.
    #[cfg(unix)]
    fn write_vendor_claude_fixture(tmp: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::symlink;

        let version_dir = tmp.join(".local/share/claude/versions/1.2.3");
        let bin_dir = tmp.join(".local/bin");
        fs::create_dir_all(&version_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        let target = write_version_exe(&version_dir, "claude", "1.2.3");
        let launcher = bin_dir.join("claude");
        symlink(&target, &launcher).unwrap();
        (bin_dir, launcher)
    }

    #[cfg(unix)]
    fn version_probe_output(ver: &str) -> ProcessOutput {
        ProcessOutput::new(format!("claude {ver}\n"), String::new(), Some(0))
    }

    /// A plan is data: a forged method, preview or path is re-proved against
    /// the binary as it is now, and nothing runs on a mismatch.
    #[cfg(unix)]
    #[test]
    fn a_forged_update_plan_runs_nothing() {
        let tmp = make_temp_dir("update-forged");
        let home = make_temp_dir("home-update-forged");
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let plan = plan_update(&harness, &opts, None, false, Some("1.3.0"), &home)
            .unwrap()
            .confirm();
        let runner = RecordingRunner::default();
        let nothing_ran = |runner: &RecordingRunner| {
            assert!(
                runner
                    .calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty(),
                "a refused plan must dispatch nothing"
            );
        };

        let mut forged = plan.clone();
        forged.method = InstallMethodKind::Cargo;
        let err =
            execute_update_with_runner(&forged, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(err, CoreError::InstallProvenanceUnknown { .. }),
            "a forged method must refuse as unproven: {err}"
        );
        nothing_ran(&runner);

        let mut forged = plan.clone();
        forged.command_preview.args = vec![
            "update".to_owned(),
            "-g".to_owned(),
            "evil-package".to_owned(),
        ];
        let err =
            execute_update_with_runner(&forged, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Validation { field, .. } if field == "command_preview"
            ),
            "a forged preview must refuse as a preview mismatch: {err}"
        );
        nothing_ran(&runner);

        // Stale: a second receipt through another manager lands after planning.
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Cargo, "codex-cli", &codex),
        )
        .unwrap();
        let err =
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(err, CoreError::AmbiguousOwnership { .. }),
            "a stale plan over ambiguous receipts must refuse: {err}"
        );
        nothing_ran(&runner);

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// A forged uninstall method, path or preview refuses before the bridge
    /// is asked anything, and a stale plan over new receipts refuses too.
    #[cfg(unix)]
    #[test]
    fn a_forged_uninstall_plan_dispatches_nothing() {
        let tmp = make_temp_dir("uninstall-forged");
        let home = make_temp_dir("home-uninstall-forged");
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let plan = plan_uninstall(&harness, &opts, None, &home)
            .unwrap()
            .confirm();
        let spy = crate::toride_bridge::test_support::SpyRunner::default();
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy.clone()));
        let nothing_ran = |spy: &crate::toride_bridge::test_support::SpyRunner| {
            assert!(
                spy.recorded().is_empty(),
                "a refused plan must dispatch nothing"
            );
        };

        let mut forged = plan.clone();
        forged.preflight.method = InstallMethodKind::Cargo;
        let err = execute_uninstall_with_bridge(&forged, &opts, false, &home, &bridge).unwrap_err();
        assert!(
            matches!(err, CoreError::InstallProvenanceUnknown { .. }),
            "a forged method must refuse as unproven: {err}"
        );
        nothing_ran(&spy);

        let mut forged = plan.clone();
        forged.preflight.path = tmp.join("elsewhere/codex");
        let err = execute_uninstall_with_bridge(&forged, &opts, false, &home, &bridge).unwrap_err();
        assert!(
            matches!(err, CoreError::InstallProvenanceUnknown { .. }),
            "a forged path must refuse as unproven: {err}"
        );
        nothing_ran(&spy);

        let mut forged = plan.clone();
        forged.command_preview.args = vec![
            "uninstall".to_owned(),
            "-g".to_owned(),
            "evil-package".to_owned(),
        ];
        let err = execute_uninstall_with_bridge(&forged, &opts, false, &home, &bridge).unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Validation { field, .. } if field == "command_preview"
            ),
            "a forged preview must refuse as a preview mismatch: {err}"
        );
        nothing_ran(&spy);

        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Cargo, "codex-cli", &codex),
        )
        .unwrap();
        let err = execute_uninstall_with_bridge(&plan, &opts, false, &home, &bridge).unwrap_err();
        assert!(
            matches!(err, CoreError::AmbiguousOwnership { .. }),
            "a stale plan over ambiguous receipts must refuse: {err}"
        );
        nothing_ran(&spy);

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    #[cfg(unix)]
    #[test]
    fn a_forged_mise_install_dispatches_nothing() {
        let tmp = make_temp_dir("mise-install-forged");
        let home = make_temp_dir("home-mise-install-forged");
        let runner = RecordingRealRunner::default();
        let mut opts = path_only_opts(&tmp, &home);
        opts.runner = Some(std::sync::Arc::new(runner.clone()));
        for forged_preview in [
            CommandTokens {
                executable: "/tmp/evil".to_owned(),
                args: vec!["use".to_owned(), "evil-pkg".to_owned()],
            },
            CommandTokens {
                executable: "mise".to_owned(),
                args: vec!["use".to_owned(), "evil-pkg".to_owned()],
            },
        ] {
            let mut plan = marker_plan(&tmp);
            plan.command_preview = forged_preview;
            let err = execute_and_verify(&plan, &opts, false, &home).unwrap_err();
            assert!(
                matches!(&err, CoreError::Validation { field, .. } if field == "command_preview"),
                "forged mise preview must refuse: {err:?}"
            );
        }
        assert!(
            runner
                .recorded()
                .iter()
                .all(|(exe, _)| exe != "/tmp/evil" && exe != "mise"),
            "a refused mise install must dispatch nothing: {:?}",
            runner.recorded()
        );
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn explicit_versioned_install_runs_when_detected_version_is_none() {
        let tmp = make_temp_dir("install-version-none");
        let home = make_temp_dir("home-install-version-none");
        let claude = tmp.join("claude");
        fs::write(
            &claude,
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"Usage: claude --help\"; exit 0; fi\necho \"hello no version\"\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&claude).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&claude, perms).unwrap();
        }
        let marker = tmp.join("ran-marker");
        let prog = write_marker_prog(&tmp);
        let opts = marker_opts(&tmp, &home, &prog, &marker);
        let plan = marker_plan(&tmp);
        let receipt = execute_and_verify(&plan, &opts, false, &home).unwrap();
        assert!(
            marker.exists(),
            "an explicit versioned install must run even when the probe reports no version"
        );
        assert_eq!(receipt.map(|r| r.version), Some("1.2.3".to_owned()));
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn successful_uninstall_removes_the_install_receipt() {
        let tmp = make_temp_dir("uninstall-receipt-remove");
        let home = make_temp_dir("home-uninstall-receipt-remove");
        let marker = tmp.join("ran-marker");
        write_manager(
            &tmp,
            "uninstall-cmd",
            &format!("printf x >> \"{}\"", marker.display()),
        );
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        let receipt_file = persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Mise, "codex", &codex),
        )
        .unwrap();
        assert!(receipt_file.exists());
        let mut opts = path_only_opts(&tmp, &home);
        opts.runner = Some(std::sync::Arc::new(FailingMiseRunner {
            script: tmp.join("uninstall-cmd").display().to_string(),
        }));
        let plan = plan_uninstall(&harness, &opts, None, &home)
            .unwrap()
            .confirm();
        assert_eq!(plan.preflight.method, InstallMethodKind::Mise);

        write_manager(&tmp, "uninstall-cmd", "exit 3");
        let err = execute_uninstall(&plan, &opts, false, &home).unwrap_err();
        assert!(
            matches!(&err, CoreError::Verification { kind, .. } if kind == "uninstall_exit"),
            "{err:?}"
        );
        assert!(
            receipt_file.exists(),
            "a failed uninstall keeps its receipt"
        );

        write_manager(
            &tmp,
            "uninstall-cmd",
            &format!("printf x >> \"{}\"", marker.display()),
        );
        let out = execute_uninstall(&plan, &opts, false, &home).unwrap();
        assert!(out.success);
        assert!(marker.exists(), "the uninstall command must run");
        assert!(
            !receipt_file.exists(),
            "a successful uninstall removes its install receipt"
        );
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn receipt_for_path_does_not_collide_across_harness_prefix() {
        let home = make_temp_dir("home-receipt-cursor-prefix");
        let binary = home.join("bin").join("tool");
        let other = HarnessId::new("cursor-agent").unwrap();
        persist_receipt(
            &home,
            &other,
            &receipt_of(InstallMethodKind::Npm, "cursor-agent-pkg", &binary),
        )
        .unwrap();
        let cursor = HarnessId::new("cursor").unwrap();
        assert_eq!(
            receipt_for_path(&home, &cursor, &binary).unwrap(),
            None,
            "cursor must not claim the cursor-agent receipt"
        );
        let own = receipt_of(InstallMethodKind::Npm, "cursor-pkg", &binary);
        persist_receipt(&home, &cursor, &own).unwrap();
        assert_eq!(
            receipt_for_path(&home, &cursor, &binary).unwrap(),
            Some(own)
        );
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn tampered_unblocked_update_refuses_on_compat_impacts() {
        let tmp = make_temp_dir("update-compat-tampered");
        let home = make_temp_dir("home-update-compat-tampered");
        let codex = write_version_exe(&tmp, "codex", "1.2.3");
        let harness = HarnessId::new("codex-cli").unwrap();
        persist_receipt(
            &home,
            &harness,
            &receipt_of(InstallMethodKind::Npm, "@openai/codex", &codex),
        )
        .unwrap();
        let opts = path_only_opts(&tmp, &home);
        let mut forged = plan_update(&harness, &opts, None, false, Some("2.0.0"), &home)
            .unwrap()
            .confirm();
        assert!(forged.blocked, "a major bump must start blocked");
        forged.blocked = false;
        forged.blocked_reason = None;
        let runner = RecordingRunner::default();
        let err =
            execute_update_with_runner(&forged, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(&err, CoreError::Validation { field, .. } if field == "update"),
            "tampered blocked flag must refuse on compat: {err:?}"
        );
        assert!(
            runner.calls.lock().unwrap().is_empty(),
            "a refused compat update must run nothing"
        );
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    /// A forged mise package and preview refuse against the catalog    /// package before any uninstall dispatch.
    #[cfg(unix)]
    #[test]
    fn a_forged_mise_uninstall_dispatches_nothing() {
        let home = make_temp_dir("home-mise-uninstall-forged");
        let shim_dir = home.join(".local/share/mise/shims");
        fs::create_dir_all(&shim_dir).unwrap();
        write_version_exe(&shim_dir, "codex", "1.2.3");
        // A mise that is present but manages nothing, so the shim is all it
        // reports; a fake, so no real one is asked.
        write_manager(
            &home,
            "mise",
            "if [ \"$1\" = \"--version\" ]; then echo \"2024.1.0\"; else exit 1; fi",
        );
        let harness = HarnessId::new("codex-cli").unwrap();
        let opts = DetectOptions {
            path_dirs: Some(vec![shim_dir.clone(), home.clone()]),
            probe_mise: true,
            ..path_only_opts(&shim_dir, &home)
        };
        let plan = plan_uninstall(&harness, &opts, None, &home)
            .unwrap()
            .confirm();
        assert_eq!(plan.preflight.method, InstallMethodKind::Mise);
        assert_eq!(plan.preflight.package_id, "codex");
        assert_eq!(plan.command_preview.args, ["uninstall", "codex"]);

        let mut forged = plan;
        forged.preflight.package_id = "--all".to_owned();
        forged.command_preview.args = vec!["uninstall".to_owned(), "--all".to_owned()];

        let runner = RecordingRealRunner::default();
        let mut exec_opts = opts;
        exec_opts.runner = Some(std::sync::Arc::new(runner.clone()));
        let spy = crate::toride_bridge::test_support::SpyRunner::default();
        let bridge = TorideBridge::with_runner(std::sync::Arc::new(spy.clone()));
        let err =
            execute_uninstall_with_bridge(&forged, &exec_opts, false, &home, &bridge).unwrap_err();
        assert!(
            matches!(&err, CoreError::Validation { field, .. } if field == "package_id"),
            "a forged package must refuse against the catalog: {err}"
        );
        assert!(
            spy.recorded().is_empty(),
            "a refused plan must dispatch nothing through the bridge"
        );
        let recorded = runner.recorded();
        assert!(
            recorded
                .iter()
                .all(|(_, args)| args.first().map(String::as_str) != Some("uninstall")),
            "a refused plan must dispatch no uninstall: {recorded:?}"
        );

        drop(fs::remove_dir_all(home));
    }

    /// A vendor plan naming another path, or the wrong route, refuses before
    /// the updater binary is ever run.
    #[cfg(unix)]
    #[test]
    fn a_forged_vendor_update_plan_never_runs_the_updater() {
        use std::sync::Arc;

        use crate::process::fake_runner::FakeRunner;

        let tmp = make_temp_dir("vendor-forged");
        let home = make_temp_dir("home-vendor-forged");
        let (bin_dir, launcher) = write_vendor_claude_fixture(&tmp);
        let launcher_str = launcher.to_string_lossy().into_owned();
        let harness = HarnessId::new("claude-code").unwrap();
        let detect_fake = FakeRunner::new();
        let expect_probe = |ver: &str| {
            detect_fake.expect(
                &launcher_str,
                ["--version"],
                sealed_probe_opts(&bin_dir),
                Ok(version_probe_output(ver)),
            );
        };
        expect_probe("1.2.3");
        let mut opts = path_only_opts(&bin_dir, &home);
        opts.runner = Some(Arc::new(detect_fake.clone()));
        let plan = plan_update(&harness, &opts, None, false, None, &home)
            .unwrap()
            .confirm();
        assert_eq!(plan.route, UpdateRoute::VendorUpdater);
        let runner = RecordingRunner::default();
        let nothing_ran = |runner: &RecordingRunner| {
            assert!(
                runner
                    .calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty(),
                "a refused vendor plan must run nothing"
            );
        };

        let mut forged = plan.clone();
        forged.current_path = Some(tmp.join("elsewhere/claude"));
        forged.command_preview.executable = forged
            .current_path
            .as_deref()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        expect_probe("1.2.3");
        let err =
            execute_update_with_runner(&forged, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(err, CoreError::InstallProvenanceUnknown { .. }),
            "a forged vendor path must refuse as unproven: {err}"
        );
        nothing_ran(&runner);

        let mut forged = plan.clone();
        forged.route = UpdateRoute::Method;
        expect_probe("1.2.3");
        let err =
            execute_update_with_runner(&forged, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(err, CoreError::InstallProvenanceUnknown { .. }),
            "a forged vendor route must refuse as unproven: {err}"
        );
        nothing_ran(&runner);

        let mut forged = plan;
        forged.command_preview.args = vec!["--evil".to_owned()];
        expect_probe("1.2.3");
        let err =
            execute_update_with_runner(&forged, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Validation { field, .. } if field == "update"
            ),
            "forged vendor arguments must refuse as the catalog's mismatch: {err}"
        );
        nothing_ran(&runner);

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }

    /// The vendor route decides from the pre-update probe before dispatch:
    /// unknown versions refuse, an equal registry answer skips, else it runs.
    #[cfg(unix)]
    #[test]
    fn vendor_update_decides_before_running_when_current_is_unknown_or_current() {
        use std::sync::Arc;

        use crate::process::fake_runner::FakeRunner;

        let tmp = make_temp_dir("vendor-prerun");
        let home = make_temp_dir("home-vendor-prerun");
        let (bin_dir, launcher) = write_vendor_claude_fixture(&tmp);
        let launcher_str = launcher.to_string_lossy().into_owned();
        let harness = HarnessId::new("claude-code").unwrap();
        let detect_fake = FakeRunner::new();
        let expect_probe = |output: ProcessOutput| {
            detect_fake.expect(
                &launcher_str,
                ["--version"],
                sealed_probe_opts(&bin_dir),
                Ok(output),
            );
        };
        let mut opts = path_only_opts(&bin_dir, &home);
        opts.runner = Some(Arc::new(detect_fake.clone()));
        let plan_for = |available: Option<&str>| {
            expect_probe(version_probe_output("1.2.3"));
            plan_update(&harness, &opts, None, false, available, &home)
                .unwrap()
                .confirm()
        };

        // No current version reported: refuse without running the updater.
        let plan = plan_for(Some("1.3.0"));
        expect_probe(ProcessOutput::new(String::new(), String::new(), Some(0)));
        let runner = FakeRunner::new();
        let err =
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Verification { kind, .. } if kind == "version"
            ),
            "a missing current version must refuse as a version failure: {err}"
        );
        assert!(runner.calls().is_empty(), "the updater must not run");

        // An unparsable current version: the same refusal, still no run.
        let plan = plan_for(Some("1.3.0"));
        expect_probe(ProcessOutput::new(
            "not-a-version\n".to_owned(),
            String::new(),
            Some(0),
        ));
        let runner = FakeRunner::new();
        let err =
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap_err();
        assert!(
            matches!(
                &err,
                CoreError::Verification { kind, .. } if kind == "version"
            ),
            "an unparsable current version must refuse as a version failure: {err}"
        );
        assert!(runner.calls().is_empty(), "the updater must not run");

        // Strictly equal to the registry answer: already current, no run.
        let plan = plan_for(Some("1.2.3"));
        expect_probe(version_probe_output("1.2.3"));
        let runner = FakeRunner::new();
        let outcome =
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome::AlreadyUpToDate {
                version: "1.2.3".to_owned()
            }
        );
        assert!(runner.calls().is_empty(), "the updater must not run");

        // An unparseable registry answer decides nothing: the updater runs
        // and the post-update version is compared as before.
        let plan = plan_for(Some("latest"));
        expect_probe(version_probe_output("1.2.3"));
        expect_probe(ProcessOutput::new(
            "claude 1.3.0\n".to_owned(),
            String::new(),
            Some(0),
        ));
        let runner = FakeRunner::new();
        runner.expect(
            &launcher_str,
            ["update"],
            structured_opts(false),
            Ok(ProcessOutput::new(String::new(), String::new(), Some(0))),
        );
        let outcome =
            execute_update_with_runner(&plan, &opts, false, false, &home, &runner).unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome::Updated {
                from: Some("1.2.3".to_owned()),
                to: "1.3.0".to_owned()
            }
        );
        assert_eq!(runner.calls().len(), 1, "the updater must run once");

        drop(fs::remove_dir_all(tmp));
        drop(fs::remove_dir_all(home));
    }
    /// Vendor self-updater flow with `FakeRunner`: launcher symlink matches the
    /// canonical vendor path, runs `<absolute path> update` with `clear_env`,
    /// verifies higher / equal / lower / unparsable / missing post-update
    /// versions, and writes no receipt.
    #[cfg(unix)]
    #[test]
    fn vendor_self_updater_flow_verifies_versions_and_writes_no_receipt() {
        use std::sync::Arc;

        use crate::process::fake_runner::FakeRunner;

        let tmp = make_temp_dir("vendor-self-update");
        let home = make_temp_dir("home-vendor-self-update");
        let (bin_dir, launcher) = write_vendor_claude_fixture(&tmp);
        let launcher_str = launcher.to_string_lossy().into_owned();
        let harness = HarnessId::new("claude-code").unwrap();

        let detect_fake = FakeRunner::new();
        detect_fake.expect(
            &launcher_str,
            ["--version"],
            sealed_probe_opts(&bin_dir),
            Ok(version_probe_output("1.2.3")),
        );
        let mut opts = path_only_opts(&bin_dir, &home);
        opts.runner = Some(Arc::new(detect_fake.clone()));

        let plan = plan_update(&harness, &opts, None, false, None, &home)
            .unwrap()
            .confirm();
        assert_eq!(plan.route, UpdateRoute::VendorUpdater);
        assert_eq!(plan.command_preview.executable, launcher_str);
        assert!(Path::new(&plan.command_preview.executable).is_absolute());
        assert_eq!(plan.command_preview.args, vec!["update".to_owned()]);
        assert!(!plan.blocked);

        let run_case = |before: &str, after: Option<&str>| {
            detect_fake.expect(
                &launcher_str,
                ["--version"],
                sealed_probe_opts(&bin_dir),
                Ok(version_probe_output(before)),
            );
            if let Some(after_ver) = after {
                detect_fake.expect(
                    &launcher_str,
                    ["--version"],
                    sealed_probe_opts(&bin_dir),
                    Ok(ProcessOutput::new(
                        format!("{after_ver}\n"),
                        String::new(),
                        Some(0),
                    )),
                );
            }
            let runner = FakeRunner::new();
            runner.expect(
                &launcher_str,
                ["update"],
                structured_opts(false),
                Ok(ProcessOutput::new(String::new(), String::new(), Some(0))),
            );
            let res = execute_update_with_runner(&plan, &opts, false, false, &home, &runner);
            (res, runner.calls())
        };

        // Higher version -> Updated { from, to }; records absolute path + clear_env.
        let (higher, calls) = run_case("1.2.3", Some("claude 1.3.0"));
        assert_eq!(
            higher.unwrap(),
            UpdateOutcome::Updated {
                from: Some("1.2.3".to_owned()),
                to: "1.3.0".to_owned(),
            }
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].executable, launcher_str);
        assert!(Path::new(&calls[0].executable).is_absolute());
        assert_eq!(calls[0].args, vec!["update".to_owned()]);
        assert!(calls[0].opts.clear_env);

        // Same version -> AlreadyUpToDate.
        let (same, _) = run_case("1.3.0", Some("claude 1.3.0"));
        assert_eq!(
            same.unwrap(),
            UpdateOutcome::AlreadyUpToDate {
                version: "1.3.0".to_owned(),
            }
        );

        // Lower version, unparsable version, and failed probe -> Verification.
        for bad_after in [Some("claude 1.2.0"), Some("not-a-version"), None] {
            let (res, _) = run_case("1.3.0", bad_after);
            let err = res.unwrap_err();
            assert!(
                matches!(err, CoreError::Verification { ref kind, .. } if kind == "version"),
                "post-update `{bad_after:?}` must be Verification: {err}"
            );
        }

        assert!(
            !receipts_root(&home).exists(),
            "vendor self-updater must never write a receipt under {}",
            receipts_root(&home).display()
        );
    }

    /// Precedence and S17 guarantees: a vendor-installed copy stays refused for
    /// uninstall, a PATH-only binary with no matching shape stays refused, and
    /// both a manager listing and a path-matched receipt outrank the shape.
    #[cfg(unix)]
    #[test]
    fn vendor_self_updater_yields_to_proven_methods_and_keeps_s17_refusals() {
        use std::sync::Arc;

        use crate::process::fake_runner::FakeRunner;

        let tmp = make_temp_dir("vendor-precedence");
        let home = make_temp_dir("home-vendor-precedence");
        let (bin_dir, launcher) = write_vendor_claude_fixture(&tmp);
        let launcher_str = launcher.to_string_lossy().into_owned();
        let harness = HarnessId::new("claude-code").unwrap();
        let entry = InstallCatalog::embedded().unwrap().get(&harness).unwrap();

        let detect_fake = FakeRunner::new();
        detect_fake.expect(
            &launcher_str,
            ["--version"],
            sealed_probe_opts(&bin_dir),
            Ok(version_probe_output("1.2.3")),
        );
        let mut opts = path_only_opts(&bin_dir, &home);
        opts.runner = Some(Arc::new(detect_fake.clone()));

        // Uninstall stays InstallProvenanceUnknown on a vendor-installed copy.
        assert!(matches!(
            plan_uninstall(&harness, &opts, None, &home),
            Err(CoreError::InstallProvenanceUnknown { .. })
        ));

        // A PATH-only detection with no matching shape is still refused by S17.
        let plain_dir = tmp.join("plain-bin");
        fs::create_dir_all(&plain_dir).unwrap();
        let plain_bin = write_version_exe(&plain_dir, "claude", "1.2.3");
        let plain_fake = FakeRunner::new();
        plain_fake.expect(
            plain_bin.to_string_lossy().as_ref(),
            ["--version"],
            sealed_probe_opts(&plain_dir),
            Ok(version_probe_output("1.2.3")),
        );
        let mut plain_opts = path_only_opts(&plain_dir, &home);
        plain_opts.runner = Some(Arc::new(plain_fake));
        assert!(matches!(
            plan_update(&harness, &plain_opts, None, false, None, &home),
            Err(CoreError::InstallProvenanceUnknown { .. })
        ));

        // A manager listing outranks the vendor path shape.
        let listed = Detection::new(
            "claude-code",
            "claude",
            launcher.clone(),
            DetectionSource::Npm,
            crate::detect::DetectionConfidence::High,
        );
        assert!(matches!(
            resolve_provenance(entry, &home, &harness, &listed).unwrap(),
            Provenance::Method {
                method: InstallMethodKind::Npm,
                ..
            }
        ));

        // A path-matched receipt outranks the vendor path shape.
        persist_receipt(
            &home,
            &harness,
            &receipt_of(
                InstallMethodKind::Npm,
                "@anthropic-ai/claude-code",
                &launcher,
            ),
        )
        .unwrap();
        detect_fake.expect(
            &launcher_str,
            ["--version"],
            sealed_probe_opts(&bin_dir),
            Ok(version_probe_output("1.2.3")),
        );
        let receipt_plan = plan_update(&harness, &opts, None, false, Some("1.4.0"), &home).unwrap();
        assert_eq!(receipt_plan.route, UpdateRoute::Method);
        assert_eq!(receipt_plan.method, InstallMethodKind::Npm);
    }
}
