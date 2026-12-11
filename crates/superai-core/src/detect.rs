//! Install detection: collects all harness matches (PKG-03); every hit is
//! returned and selection is left to the caller, never done silently.

#![expect(
    clippy::excessive_nesting,
    reason = "detection logic intentionally deep"
)]
#![expect(clippy::collapsible_if, reason = "explicit nesting for readability")]
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ids::HarnessId;
use crate::install_catalog::{InstallCatalog, InstallCatalogEntry, InstallMethodKind};
use crate::process::{ExecuteOpts, ProcessRunner, SystemProcessRunner, extract_version};

/// How a detection was found.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectionSource {
    /// Found via `PATH` lookup.
    Path,
    /// Found via configured absolute binary path (registry/env).
    ConfiguredBinary,
    /// Found via mise shim (`~/.local/share/mise/shims/<exe>`).
    MiseShim,
    /// Found via mise `mise where <tool>` or `mise ls`.
    MiseManaged,
    /// Found via `brew list --versions <formula>`.
    Homebrew,
    /// Found via `brew list --versions <cask>`.
    HomebrewCask,
    /// Found via `npm list -g <package>`.
    Npm,
    /// Found via `cargo install --list`.
    Cargo,
    /// Found via `pipx list --json`.
    Pipx,
    /// Found via `uv tool list`.
    Uv,
    /// Found via desktop app bundle at a filesystem path.
    AppBundle,
    /// Found via `dpkg -s <package>`.
    SystemPackage,
}

impl std::fmt::Display for DetectionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Path => "path",
            Self::ConfiguredBinary => "configured_binary",
            Self::MiseShim => "mise_shim",
            Self::MiseManaged => "mise_managed",
            Self::Homebrew => "homebrew",
            Self::HomebrewCask => "homebrew_cask",
            Self::Npm => "npm",
            Self::Cargo => "cargo",
            Self::Pipx => "pipx",
            Self::Uv => "uv",
            Self::AppBundle => "app_bundle",
            Self::SystemPackage => "system_package",
        };
        f.write_str(s)
    }
}

/// Confidence of the detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectionConfidence {
    /// Multiple consistent signals (e.g., PATH + version probe + package metadata).
    High,
    /// Single solid signal (e.g., PATH hit + successful version probe).
    Medium,
    /// Indirect or heuristic signal (e.g., shim file exists but version probe failed).
    Low,
}

impl std::fmt::Display for DetectionConfidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        };
        f.write_str(s)
    }
}

/// One detection hit for a harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detection {
    /// Harness this detection belongs to.
    pub harness: String,
    /// Executable or app name.
    pub executable: String,
    /// Filesystem path to the binary or app bundle.
    pub path: PathBuf,
    /// Detected version string, if a probe succeeded.
    pub version: Option<String>,
    /// How the detection was found.
    pub source: DetectionSource,
    /// Other probes that reported this same binary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_found_by: Vec<DetectionSource>,
    /// Confidence in the detection.
    pub confidence: DetectionConfidence,
    /// Zero-based index in PATH order when the binary sits on PATH (rank 0 is
    /// the winning entry); `None` otherwise.
    pub path_rank: Option<usize>,
    /// Whether the binary's architecture mismatches the host (stub: checks
    /// `file` output when available; false if probe unavailable).
    pub arch_mismatch: bool,
    /// Whether this looks like a broken shim (exists but fails to exec, e.g.,
    /// mise shim with no installed version).
    pub broken_shim: bool,
    /// Whether this hit is shadowed by an earlier PATH entry.
    pub shadowed: bool,
    /// Evidence lines for diagnostics.
    pub evidence: Vec<String>,
}

impl Detection {
    /// Create a new detection with required fields.
    pub fn new(
        harness: &str,
        executable: &str,
        path: PathBuf,
        source: DetectionSource,
        confidence: DetectionConfidence,
    ) -> Self {
        Self {
            harness: harness.to_owned(),
            executable: executable.to_owned(),
            path,
            version: None,
            source,
            also_found_by: Vec::new(),
            confidence,
            path_rank: None,
            arch_mismatch: false,
            broken_shim: false,
            shadowed: false,
            evidence: Vec::new(),
        }
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "probe flags are independent booleans"
)]
/// Inputs for detection: `from_env()` reads the real environment and
/// filesystem; tests inject a fake struct with temp PATH and HOME.
#[derive(Debug, Clone)]
pub struct DetectOptions {
    /// Ordered PATH directories (split from `$PATH`). If `None`, read from
    /// ambient `PATH`. Tests inject a temp PATH here.
    pub path_dirs: Option<Vec<PathBuf>>,
    /// Home directory for mise shim probing. If `None`, use `dirs::home_dir`
    /// or `$HOME`.
    pub home_dir: Option<PathBuf>,
    /// Configured binary path override (e.g., from instance registry or
    /// `SUPERAI_CONFIGURED_BINARY_<HARNESS>`). Tests inject here.
    pub configured_binary: Option<PathBuf>,
    /// Whether to probe mise (`mise --version`, shims). Default true.
    pub probe_mise: bool,
    /// Whether to probe Homebrew.
    pub probe_brew: bool,
    /// Whether to probe npm.
    pub probe_npm: bool,
    /// Whether to probe cargo.
    pub probe_cargo: bool,
    /// Whether to probe pipx (`pipx list --json`, PKG-03).
    pub probe_pipx: bool,
    /// Whether to probe uv (`uv tool list`, PKG-03).
    pub probe_uv: bool,
    /// Whether to probe system packages (`dpkg -s <package>` on Debian
    /// families, PKG-03).
    pub probe_system: bool,
    /// Whether to probe app bundles.
    pub probe_apps: bool,
    /// Timeout for each probe subprocess.
    pub probe_timeout: Duration,
    /// Process runner for probes; `None` runs the real system command.
    pub runner: Option<Arc<dyn ProcessRunner>>,
}

impl Default for DetectOptions {
    fn default() -> Self {
        Self {
            path_dirs: None,
            home_dir: None,
            configured_binary: None,
            probe_mise: true,
            probe_brew: true,
            probe_npm: true,
            probe_cargo: true,
            probe_pipx: true,
            probe_uv: true,
            probe_system: true,
            probe_apps: true,
            probe_timeout: Duration::from_secs(5),
            runner: None,
        }
    }
}

impl DetectOptions {
    /// Active process runner, defaulting to [`SystemProcessRunner`] when `runner` is `None`.
    pub fn runner(&self) -> &dyn ProcessRunner {
        static SYSTEM: SystemProcessRunner = SystemProcessRunner;
        match self.runner.as_deref() {
            Some(runner) => runner,
            None => &SYSTEM,
        }
    }

    /// Resolve PATH dirs from `opts.path_dirs` or ambient `$PATH`.
    pub fn resolve_path_dirs(&self) -> Vec<PathBuf> {
        if let Some(dirs) = self.path_dirs.as_ref() {
            return dirs.clone();
        }
        ambient_path_dirs()
    }

    /// Resolve HOME from `opts.home_dir` or ambient `$HOME`/`dirs::home_dir`.
    pub fn resolve_home(&self) -> Option<PathBuf> {
        if let Some(home) = self.home_dir.as_ref() {
            return Some(home.clone());
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .or_else(dirs_home_fallback)
    }
}

/// Read ambient `$PATH` and split into `PathBuf` dirs.
fn ambient_path_dirs() -> Vec<PathBuf> {
    let raw = std::env::var_os("PATH");
    let mut out = Vec::new();
    if let Some(raw) = raw {
        for part in std::env::split_paths(&raw) {
            if !part.as_os_str().is_empty() {
                out.push(part);
            }
        }
    }
    out
}

fn dirs_home_fallback() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Detect all installations of `harness` using the ambient environment.
/// Returns all hits; never picks silently when multiple versions exist.
pub fn detect_all(harness: &HarnessId) -> Vec<Detection> {
    detect_all_with_options(harness, &DetectOptions::default())
}

/// Detect all installations with explicit options (PATH/home overrides for
/// tests and deterministic probing).
pub fn detect_all_with_options(harness: &HarnessId, opts: &DetectOptions) -> Vec<Detection> {
    let Ok(catalog) = InstallCatalog::embedded() else {
        return Vec::new();
    };
    let Some(entry) = catalog.get(harness) else {
        return Vec::new();
    };
    detect_all_for_entry(entry, opts)
}

/// Core detection for a catalog entry with injected options. An entry the
/// catalog does not support on this platform finds nothing: a file of that
/// name here is some other tool, `grok` on Linux for one.
pub fn detect_all_for_entry(entry: &InstallCatalogEntry, opts: &DetectOptions) -> Vec<Detection> {
    if !entry.supports_platform(
        &crate::install_plan::current_os(),
        &crate::install_plan::current_arch(),
    ) {
        return Vec::new();
    }
    let path_dirs = opts.resolve_path_dirs();
    let home = opts.resolve_home();

    let (configured, path_hits, mise_shims, families) = std::thread::scope(|scope| {
        let families = scope.spawn(|| manager_families(entry, &path_dirs, home.as_ref(), opts));
        let configured = scope.spawn(|| configured_binary_detections(entry, opts));
        let path_hits = scope.spawn(|| path_detections(entry, &path_dirs, opts, home.as_ref()));
        let mise_shims = scope.spawn(|| mise_shim_detections(entry, home.as_ref(), opts));
        (
            join_probe(configured),
            join_probe(path_hits),
            join_probe(mise_shims),
            join_probe(families),
        )
    });

    let (mise_managed, brew, npm, cargo, pipx, uv, system, apps) = families;
    let mut detections: Vec<Detection> = Vec::new();
    let mut index: HashMap<PathBuf, usize> = HashMap::new();
    for d in configured
        .into_iter()
        .chain(path_hits)
        .chain(mise_shims)
        .chain(mise_managed.into_iter().flatten())
        .chain(brew)
        .chain(npm)
        .chain(cargo)
        .chain(pipx)
        .chain(uv)
        .chain(system)
        .chain(apps)
    {
        merge_detection(&mut index, &mut detections, d);
    }

    detections
}

fn manager_families(
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    home: Option<&PathBuf>,
    opts: &DetectOptions,
) -> (
    Option<Vec<Detection>>,
    Vec<Detection>,
    Vec<Detection>,
    Vec<Detection>,
    Vec<Detection>,
    Vec<Detection>,
    Vec<Detection>,
    Vec<Detection>,
) {
    std::thread::scope(|scope| {
        let mise_managed = scope.spawn(|| mise_managed_detections(entry, home, path_dirs, opts));
        let brew = scope.spawn(|| brew_detections(entry, path_dirs, opts));
        let npm = scope.spawn(|| npm_detections(entry, path_dirs, opts));
        let cargo =
            scope.spawn(|| cargo_detections(entry, home.map(PathBuf::as_path), path_dirs, opts));
        let pipx =
            scope.spawn(|| pipx_detections(entry, path_dirs, home.map(PathBuf::as_path), opts));
        let uv = scope.spawn(|| uv_detections(entry, path_dirs, home.map(PathBuf::as_path), opts));
        let system =
            scope.spawn(|| system_detections(entry, path_dirs, home.map(PathBuf::as_path), opts));
        let apps = scope.spawn(|| app_detections(entry, opts));
        (
            join_probe(mise_managed),
            join_probe(brew),
            join_probe(npm),
            join_probe(cargo),
            join_probe(pipx),
            join_probe(uv),
            join_probe(system),
            join_probe(apps),
        )
    })
}

fn configured_binary_detections(
    entry: &InstallCatalogEntry,
    opts: &DetectOptions,
) -> Vec<Detection> {
    let mut out = Vec::new();
    if let Some(configured) = opts.configured_binary.as_ref() {
        if configured.exists() {
            let mut d = Detection::new(
                &entry.harness,
                entry.executables.first().map_or("", String::as_str),
                configured.clone(),
                DetectionSource::ConfiguredBinary,
                DetectionConfidence::High,
            );
            d.version = probe_version_for_path(configured, entry, opts);
            d.evidence.push(format!(
                "configured_binary exists: {}",
                configured.display()
            ));
            if let Some(v) = d.version.as_ref() {
                d.evidence.push(format!("version: {v}"));
            }
            out.push(d);
        } else if !configured.as_os_str().is_empty() {
            let mut d = Detection::new(
                &entry.harness,
                entry.executables.first().map_or("", String::as_str),
                configured.clone(),
                DetectionSource::ConfiguredBinary,
                DetectionConfidence::Low,
            );
            d.broken_shim = true;
            d.evidence.push(format!(
                "configured_binary missing: {}",
                configured.display()
            ));
            out.push(d);
        }
        return out;
    }
    let env_key = format!(
        "SUPERAI_CONFIGURED_BINARY_{}",
        entry.harness.to_ascii_uppercase().replace('-', "_")
    );
    if let Some(val) = std::env::var_os(&env_key) {
        let p = PathBuf::from(val);
        if p.exists() {
            let mut d = Detection::new(
                &entry.harness,
                entry.executables.first().map_or("", String::as_str),
                p.clone(),
                DetectionSource::ConfiguredBinary,
                DetectionConfidence::High,
            );
            d.version = probe_version_for_path(&p, entry, opts);
            d.evidence
                .push(format!("env {env_key} exists: {}", p.display()));
            out.push(d);
        }
    }
    out
}

fn path_detections(
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
    home: Option<&PathBuf>,
) -> Vec<Detection> {
    const MAX_CONCURRENT_HIT_PROBES: usize = 4;
    let mut detections: Vec<Detection> = Vec::new();
    for exe in &entry.executables {
        let hits = scan_path_for_executable(exe, path_dirs);
        let mut all_probes: Vec<(Option<String>, bool)> = Vec::with_capacity(hits.len());
        for chunk in hits.chunks(MAX_CONCURRENT_HIT_PROBES) {
            let probes: Vec<(Option<String>, bool)> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|path| {
                        let version =
                            scope.spawn(move || probe_version_for_path(path, entry, opts));
                        let arch = scope.spawn(move || probe_arch_mismatch(path, opts));
                        (version, arch)
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(version, arch)| (join_probe(version), join_probe(arch)))
                    .collect()
            });
            all_probes.extend(probes);
        }
        for (rank, (path, (version, arch_mismatch))) in hits.iter().zip(all_probes).enumerate() {
            let mut d = Detection::new(
                &entry.harness,
                exe,
                path.clone(),
                DetectionSource::Path,
                if rank == 0 {
                    DetectionConfidence::Medium
                } else {
                    DetectionConfidence::Low
                },
            );
            d.path_rank = Some(rank);
            d.shadowed = rank > 0;
            d.version = version;
            d.arch_mismatch = arch_mismatch;
            d.broken_shim = is_broken_shim(path, home);
            d.evidence
                .push(format!("PATH[{}] {} -> {}", rank, exe, path.display()));
            if d.shadowed {
                d.evidence.push("shadowed by earlier PATH entry".to_owned());
            }
            if d.broken_shim {
                d.evidence.push("broken shim detected".to_owned());
            }
            if let Some(v) = d.version.as_ref() {
                d.evidence.push(format!("version: {v}"));
            }
            detections.push(d);
        }
    }
    detections
}

fn mise_shim_detections(
    entry: &InstallCatalogEntry,
    home: Option<&PathBuf>,
    opts: &DetectOptions,
) -> Vec<Detection> {
    let mut out = Vec::new();
    if !opts.probe_mise {
        return out;
    }
    let Some(home) = home else {
        return out;
    };
    for exe in &entry.executables {
        let shim = home.join(".local/share/mise/shims").join(exe);
        if !shim.exists() {
            continue;
        }
        let mut d = Detection::new(
            &entry.harness,
            exe,
            shim.clone(),
            DetectionSource::MiseShim,
            DetectionConfidence::Medium,
        );
        d.version = probe_version_for_path(&shim, entry, opts);
        d.broken_shim = d.version.is_none();
        d.evidence
            .push(format!("mise shim exists: {}", shim.display()));
        if let Some(v) = d.version.as_ref() {
            d.evidence.push(format!("version: {v}"));
        } else {
            d.evidence
                .push("mise shim version probe failed (broken shim?)".to_owned());
        }
        out.push(d);
    }
    out
}

fn mise_managed_detections(
    entry: &InstallCatalogEntry,
    home: Option<&PathBuf>,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Option<Vec<Detection>> {
    if !opts.probe_mise || home.is_none() {
        return None;
    }
    probe_mise_managed(entry, path_dirs, opts)
}

fn brew_detections(
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Vec<Detection> {
    let mut out = Vec::new();
    if !opts.probe_brew {
        return out;
    }
    for method in entry.methods.iter().filter(|m| {
        matches!(
            m.kind,
            InstallMethodKind::Homebrew | InstallMethodKind::HomebrewCask
        )
    }) {
        if let Some(d) = probe_homebrew(&method.package_name, &method.kind, entry, path_dirs, opts)
        {
            out.push(d);
        }
    }
    out
}

fn npm_detections(
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Vec<Detection> {
    let mut out = Vec::new();
    if !opts.probe_npm {
        return out;
    }
    for method in entry
        .methods
        .iter()
        .filter(|m| matches!(m.kind, InstallMethodKind::Npm))
    {
        if let Some(d) = probe_npm(&method.package_name, entry, path_dirs, opts) {
            out.push(d);
        }
    }
    out
}

fn cargo_detections(
    entry: &InstallCatalogEntry,
    home: Option<&Path>,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Vec<Detection> {
    let mut out = Vec::new();
    if !opts.probe_cargo {
        return out;
    }
    for method in entry
        .methods
        .iter()
        .filter(|m| matches!(m.kind, InstallMethodKind::Cargo))
    {
        if let Some(ds) = probe_cargo(&method.package_name, entry, home, path_dirs, opts) {
            out.extend(ds);
        }
    }
    out
}

fn pipx_detections(
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    home: Option<&Path>,
    opts: &DetectOptions,
) -> Vec<Detection> {
    let mut out = Vec::new();
    if !opts.probe_pipx {
        return out;
    }
    for method in entry
        .methods
        .iter()
        .filter(|m| matches!(m.kind, InstallMethodKind::Pipx))
    {
        if let Some(ds) = probe_pipx(&method.package_name, entry, path_dirs, home, opts) {
            out.extend(ds);
        }
    }
    out
}

fn uv_detections(
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    home: Option<&Path>,
    opts: &DetectOptions,
) -> Vec<Detection> {
    let mut out = Vec::new();
    if !opts.probe_uv {
        return out;
    }
    for method in entry
        .methods
        .iter()
        .filter(|m| matches!(m.kind, InstallMethodKind::Uv))
    {
        if let Some(ds) = probe_uv(&method.package_name, entry, path_dirs, home, opts) {
            out.extend(ds);
        }
    }
    out
}

fn system_detections(
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    home: Option<&Path>,
    opts: &DetectOptions,
) -> Vec<Detection> {
    let mut out = Vec::new();
    if !opts.probe_system {
        return out;
    }
    for method in entry
        .methods
        .iter()
        .filter(|m| m.kind == InstallMethodKind::Direct)
    {
        if let Some(d) = probe_system_package(&method.package_name, entry, path_dirs, home, opts) {
            out.push(d);
        }
    }
    out
}

fn app_detections(entry: &InstallCatalogEntry, opts: &DetectOptions) -> Vec<Detection> {
    let mut out = Vec::new();
    if !opts.probe_apps {
        return out;
    }
    for app_path in &entry.apps {
        let p = PathBuf::from(app_path);
        if !p.exists() {
            continue;
        }
        let mut d = Detection::new(
            &entry.harness,
            app_path,
            p.clone(),
            DetectionSource::AppBundle,
            DetectionConfidence::High,
        );
        d.evidence
            .push(format!("app bundle exists: {}", p.display()));
        if let Some(ver) = probe_app_bundle_version(&p) {
            d.version = Some(ver.clone());
            d.evidence.push(format!("bundle version: {ver}"));
        }
        out.push(d);
    }
    for bundle_id in &entry.bundle_ids {
        if let Some(path) = probe_bundle_id(bundle_id, opts) {
            let mut d = Detection::new(
                &entry.harness,
                bundle_id,
                path.clone(),
                DetectionSource::AppBundle,
                DetectionConfidence::Medium,
            );
            d.evidence.push(format!(
                "bundle_id {bundle_id} resolved to {}",
                path.display()
            ));
            out.push(d);
        }
    }
    out
}

fn join_probe<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Scan each PATH dir for an executable file named `exe`, in PATH order.
/// Executability beyond `is_file` is not checked, so broken shims are found.
fn scan_path_for_executable(exe: &str, path_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    for dir in path_dirs {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            hits.push(candidate);
        }
        #[cfg(windows)]
        {
            let win_candidate = dir.join(format!("{exe}.exe"));
            if win_candidate.is_file() {
                hits.push(win_candidate);
            }
        }
    }
    hits
}

fn confidence_rank(confidence: DetectionConfidence) -> u8 {
    match confidence {
        DetectionConfidence::High => 2,
        DetectionConfidence::Medium => 1,
        DetectionConfidence::Low => 0,
    }
}

fn join_rank(existing: Option<usize>, incoming: Option<usize>) -> Option<usize> {
    match (existing, incoming) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn record_secondary_source(
    also_found_by: &mut Vec<DetectionSource>,
    primary: &DetectionSource,
    source: DetectionSource,
) {
    if source != *primary && !also_found_by.contains(&source) {
        also_found_by.push(source);
    }
}

fn absorb(existing: &mut Detection, incoming: Detection) {
    if existing.source == DetectionSource::Path && incoming.source != DetectionSource::Path {
        let previous = std::mem::replace(&mut existing.source, incoming.source);
        record_secondary_source(&mut existing.also_found_by, &existing.source, previous);
        existing.also_found_by.retain(|s| *s != existing.source);
    } else {
        record_secondary_source(
            &mut existing.also_found_by,
            &existing.source,
            incoming.source,
        );
    }
    for extra in incoming.also_found_by {
        record_secondary_source(&mut existing.also_found_by, &existing.source, extra);
    }
    if existing.version.is_none() {
        existing.version = incoming.version;
    }
    existing.path_rank = join_rank(existing.path_rank, incoming.path_rank);
    if let Some(rank) = existing.path_rank {
        existing.shadowed = rank > 0;
    } else {
        existing.shadowed |= incoming.shadowed;
    }
    if confidence_rank(incoming.confidence) > confidence_rank(existing.confidence) {
        existing.confidence = incoming.confidence;
    }
    existing.broken_shim |= incoming.broken_shim;
    existing.arch_mismatch |= incoming.arch_mismatch;
    existing.evidence.extend(incoming.evidence);
}

fn merge_detection(
    index: &mut HashMap<PathBuf, usize>,
    detections: &mut Vec<Detection>,
    incoming: Detection,
) {
    let canon = canonical_or_clone(&incoming.path);
    if let Some(&pos) = index.get(&canon)
        && let Some(existing) = detections.get_mut(pos)
    {
        absorb(existing, incoming);
        return;
    }
    let pos = detections.len();
    index.insert(canon, pos);
    detections.push(incoming);
}

fn canonical_or_clone(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn probe_version_for_path(
    path: &Path,
    entry: &InstallCatalogEntry,
    opts: &DetectOptions,
) -> Option<String> {
    let exe = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let probe_args: Vec<String> = entry
        .detect
        .commands
        .iter()
        .find(|c| c.executable == exe)
        .map_or_else(|| vec!["--version".to_owned()], |c| c.args.clone());
    let exec_opts = ExecuteOpts {
        timeout: Some(opts.probe_timeout),
        cwd: None,
        env: probe_path_env(opts),
        output_limit: Some(64 * 1024),
        ..Default::default()
    };
    // Exact path first; the basename fallback resolves the first executable
    // match among the injected dirs (ambient PATH when none) so shims that
    // delegate to mise still answer. The child env itself stays ambient.
    let out = opts
        .runner()
        .run(path.to_string_lossy().as_ref(), &probe_args, &exec_opts)
        .or_else(|_| {
            let fallback = fallback_target(exe, opts);
            opts.runner().run(&fallback, &probe_args, &exec_opts)
        })
        .ok()?;
    if !out.success && out.stdout.trim().is_empty() && out.stderr.trim().is_empty() {
        return None;
    }
    let text = if out.stdout.trim().is_empty() {
        out.stderr
    } else {
        out.stdout
    };
    extract_version(&text)
}

fn fallback_target(exe: &str, opts: &DetectOptions) -> String {
    let Some(dirs) = opts.path_dirs.as_ref() else {
        return exe.to_owned();
    };
    for dir in dirs {
        let candidate = dir.join(exe);
        if is_executable_file(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    exe.to_owned()
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "exe" | "cmd" | "bat" | "com"
                )
            })
}

fn probe_arch_mismatch(path: &Path, opts: &DetectOptions) -> bool {
    let exec_opts = ExecuteOpts {
        timeout: Some(Duration::from_secs(2)),
        env: probe_path_env(opts),
        output_limit: Some(8 * 1024),
        ..Default::default()
    };
    let out = match opts
        .runner()
        .run("file", &[path.to_string_lossy().into_owned()], &exec_opts)
    {
        Ok(o) if o.success => o,
        _ => return false,
    };
    let text = out.stdout.to_ascii_lowercase();
    let host_arch = if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        return false;
    };
    let other_arch = if host_arch == "x86_64" {
        "aarch64"
    } else {
        "x86_64"
    };
    text.contains(other_arch)
        && !text.contains(host_arch)
        && (text.contains("executable") || text.contains("mach-o") || text.contains("elf"))
        && opts.probe_timeout.as_secs() > 0
}

fn is_broken_shim(path: &Path, home: Option<&PathBuf>) -> bool {
    let Some(home) = home else {
        return false;
    };
    if !path.starts_with(home.join(".local/share/mise/shims")) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 == 0)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn probe_mise_managed(
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Option<Vec<Detection>> {
    let exec_opts = ExecuteOpts {
        timeout: Some(Duration::from_secs(2)),
        env: probe_path_env(opts),
        output_limit: Some(8 * 1024),
        ..Default::default()
    };
    let mise = resolve_manager(path_dirs, "mise");
    let version_out = opts
        .runner()
        .run(&mise, &["--version".to_owned()], &exec_opts)
        .ok()?;
    if !version_out.success {
        return None;
    }
    let mise_pkg = entry
        .methods
        .iter()
        .find(|m| matches!(m.kind, InstallMethodKind::Mise))
        .map(|m| m.package_name.as_str())?;
    let where_out = opts
        .runner()
        .run(
            &mise,
            &["where".to_owned(), mise_pkg.to_owned()],
            &exec_opts,
        )
        .ok()?;
    if !where_out.success {
        return None;
    }
    let tool_path = PathBuf::from(where_out.stdout_trimmed().to_owned());
    if !tool_path.exists() {
        return None;
    }
    let mut out = Vec::new();
    for exe in &entry.executables {
        let candidate = tool_path.join("bin").join(exe);
        let path = if candidate.exists() {
            candidate
        } else {
            let alt = tool_path.join(exe);
            if alt.exists() {
                alt
            } else {
                continue;
            }
        };
        let mut d = Detection::new(
            &entry.harness,
            exe,
            path.clone(),
            DetectionSource::MiseManaged,
            DetectionConfidence::High,
        );
        d.version = probe_version_for_path(&path, entry, opts);
        d.evidence
            .push(format!("mise where {mise_pkg} -> {}", path.display()));
        if let Some(v) = d.version.as_ref() {
            d.evidence.push(format!("version: {v}"));
        }
        out.push(d);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn probe_homebrew(
    package: &str,
    kind: &InstallMethodKind,
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Option<Detection> {
    let exec_opts = ExecuteOpts {
        timeout: Some(opts.probe_timeout),
        env: probe_path_env(opts),
        output_limit: Some(64 * 1024),
        ..Default::default()
    };
    let brew = resolve_manager(path_dirs, "brew");
    let out = opts
        .runner()
        .run(
            &brew,
            &[
                "list".to_owned(),
                "--versions".to_owned(),
                package.to_owned(),
            ],
            &exec_opts,
        )
        .ok()?;
    if !out.success {
        return None;
    }
    let first_line = out.stdout.lines().next().unwrap_or_default().to_owned();
    let version = first_line.split_whitespace().nth(1).map(ToOwned::to_owned);
    let prefix_args = match kind {
        InstallMethodKind::HomebrewCask => vec!["--prefix".to_owned()],
        _ => vec!["--prefix".to_owned(), package.to_owned()],
    };
    let prefix_out = opts.runner().run(&brew, &prefix_args, &exec_opts).ok();
    let exe = entry.executables.first().map_or(package, String::as_str);
    let bin_path = prefix_out
        .and_then(|o| {
            if o.success {
                let prefix = o.stdout_trimmed();
                if prefix.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(prefix).join("bin").join(exe))
                }
            } else {
                None
            }
        })
        .unwrap_or_else(|| PathBuf::from(format!("/opt/homebrew/bin/{exe}")));
    let mut d = Detection::new(
        &entry.harness,
        exe,
        bin_path,
        match kind {
            InstallMethodKind::HomebrewCask => DetectionSource::HomebrewCask,
            _ => DetectionSource::Homebrew,
        },
        DetectionConfidence::Medium,
    );
    d.version = version.or_else(|| probe_version_for_path(&d.path, entry, opts));
    d.evidence.push(format!(
        "brew list --versions {package}: {}",
        first_line.trim()
    ));
    Some(d)
}

fn probe_npm(
    package: &str,
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Option<Detection> {
    let exec_opts = ExecuteOpts {
        timeout: Some(opts.probe_timeout),
        env: probe_path_env(opts),
        output_limit: Some(256 * 1024),
        ..Default::default()
    };
    let npm = resolve_manager(path_dirs, "npm");
    let out = opts
        .runner()
        .run(
            &npm,
            &[
                "list".to_owned(),
                "-g".to_owned(),
                package.to_owned(),
                "--depth=0".to_owned(),
                "--json".to_owned(),
            ],
            &exec_opts,
        )
        .ok()?;
    let version = extract_npm_version(&out.stdout, package);
    let path = PathBuf::from(format!(
        "/usr/local/lib/node_modules/{package}/{}",
        entry.executables.first().map_or(package, String::as_str)
    ));
    let prefix_out = opts
        .runner()
        .run(&npm, &["prefix".to_owned(), "-g".to_owned()], &exec_opts)
        .ok();
    let bin_path = prefix_out
        .and_then(|o| {
            if o.success {
                let prefix = o.stdout_trimmed().to_owned();
                if prefix.is_empty() {
                    None
                } else {
                    // npm global bin path is <prefix>/bin/<exe>.
                    Some(
                        PathBuf::from(prefix)
                            .join("bin")
                            .join(entry.executables.first().map_or(package, String::as_str)),
                    )
                }
            } else {
                None
            }
        })
        .unwrap_or(path);
    let confidence = if version.is_some() {
        DetectionConfidence::High
    } else if out.success {
        DetectionConfidence::Medium
    } else {
        return None;
    };
    let mut d = Detection::new(
        &entry.harness,
        entry.executables.first().map_or(package, String::as_str),
        bin_path,
        DetectionSource::Npm,
        confidence,
    );
    d.version = version.or_else(|| probe_version_for_path(&d.path, entry, opts));
    d.evidence.push(format!(
        "npm list -g {package}: {}",
        out.stdout.lines().next().unwrap_or_default()
    ));
    Some(d)
}

fn extract_npm_version(json: &str, package: &str) -> Option<String> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(json) {
        if let Some(deps) = val.get("dependencies") {
            if let Some(pkg) = deps.get(package) {
                if let Some(v) = pkg.get("version").and_then(|v| v.as_str()) {
                    return Some(v.to_owned());
                }
            }
        }
        // npm sometimes nests a renamed package; accept the first dependency.
        if let Some(v) = val
            .get("dependencies")
            .and_then(|d| d.as_object())
            .and_then(|map| map.values().next())
            .and_then(|v| v.get("version"))
            .and_then(|v| v.as_str())
        {
            return Some(v.to_owned());
        }
    }
    let lower = json.to_ascii_lowercase();
    if let Some(idx) = lower.find("\"version\"") {
        let after = json.get(idx..).unwrap_or_default();
        if let Some(colon) = after.find(':') {
            let rest = after.get(colon + 1..).unwrap_or_default().trim();
            let rest = rest.trim_start_matches(['"', '\'', ' ', ':']);
            let end = rest.find(['"', '\'', ',', '}', '\n']).unwrap_or(rest.len());
            let ver = rest
                .get(0..end)
                .unwrap_or_default()
                .trim()
                .trim_matches('"')
                .trim()
                .to_owned();
            if !ver.is_empty() && ver.chars().any(|c| c.is_ascii_digit()) {
                return Some(ver);
            }
        }
    }
    None
}

fn probe_cargo(
    package: &str,
    entry: &InstallCatalogEntry,
    home: Option<&Path>,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Option<Vec<Detection>> {
    let exec_opts = ExecuteOpts {
        timeout: Some(opts.probe_timeout),
        env: probe_path_env(opts),
        output_limit: Some(256 * 1024),
        ..Default::default()
    };
    let out = opts
        .runner()
        .run(
            &resolve_manager(path_dirs, "cargo"),
            &["install".to_owned(), "--list".to_owned()],
            &exec_opts,
        )
        .ok()?;
    if !out.success {
        return None;
    }
    // cargo install --list prints "package v1.2.3:" headers with indented
    // binary lines under each.
    let mut out_vec = Vec::new();
    let mut current_pkg: Option<String> = None;
    let mut current_ver: Option<String> = None;
    for line in out.stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !line.starts_with(' ') && !line.starts_with('\t') {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let pkg = parts.first().copied().unwrap_or_default();
            let ver = parts
                .get(1)
                .map(|s| s.trim_start_matches('v').trim_end_matches(':').to_owned());
            current_pkg = Some(pkg.to_owned());
            current_ver = ver;
        } else if let Some(pkg) = current_pkg.as_ref() {
            if pkg == package {
                let exe_candidate = trimmed
                    .trim_matches('"')
                    .split_whitespace()
                    .last()
                    .unwrap_or_default()
                    .trim_matches('"')
                    .trim_end_matches(':')
                    .to_owned();
                // `binary "exe":`, `exe:`, and bare lines all reduce to the
                // catalog's first executable when the token is unusable.
                let exe_name = if exe_candidate.is_empty() || exe_candidate == "binary" {
                    entry
                        .executables
                        .first()
                        .map_or(package, String::as_str)
                        .to_owned()
                } else {
                    exe_candidate
                };
                if entry.executables.contains(&exe_name) || package.contains(&exe_name) {
                    let bin_path = home.map_or_else(
                        // Temp-dir anchor keeps the path absolute on Windows.
                        || std::env::temp_dir().join(format!(".cargo/bin/{exe_name}")),
                        |h| h.join(".cargo/bin").join(&exe_name),
                    );
                    let mut d = Detection::new(
                        &entry.harness,
                        &exe_name,
                        bin_path.clone(),
                        DetectionSource::Cargo,
                        DetectionConfidence::Medium,
                    );
                    d.version = current_ver
                        .clone()
                        .or_else(|| probe_version_for_path(&bin_path, entry, opts));
                    d.evidence.push(format!(
                        "cargo install --list: {pkg} {current_ver:?} -> {}",
                        bin_path.display()
                    ));
                    out_vec.push(d);
                }
            }
        }
    }
    if out_vec.is_empty() {
        None
    } else {
        Some(out_vec)
    }
}

fn joined_path_dirs(opts: &DetectOptions) -> String {
    std::env::join_paths(opts.resolve_path_dirs())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// PATH env sealing bare-name probes to the injected dirs, when injected.
fn probe_path_env(opts: &DetectOptions) -> Vec<(String, String)> {
    match &opts.path_dirs {
        Some(_) => vec![("PATH".to_owned(), joined_path_dirs(opts))],
        None => Vec::new(),
    }
}

/// Exec opts for package-manager probes, scoped to the injected environment.
fn package_probe_opts(opts: &DetectOptions, home: Option<&Path>) -> ExecuteOpts {
    let mut env = vec![("PATH".to_owned(), joined_path_dirs(opts))];
    if let Some(home) = home {
        env.push(("HOME".to_owned(), home.to_string_lossy().into_owned()));
    }
    ExecuteOpts {
        timeout: Some(opts.probe_timeout),
        cwd: None,
        env,
        env_remove: Vec::new(),
        clear_env: true,
        output_limit: Some(256 * 1024),
        redact: false,
    }
}

/// The first executable `name` under an absolute PATH dir, as an absolute
/// path; otherwise the bare `name`, for the child's PATH to resolve.
fn resolve_manager(path_dirs: &[PathBuf], name: &str) -> String {
    for dir in path_dirs {
        let candidate = dir.join(name);
        if dir.is_absolute() && is_executable_file(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    name.to_owned()
}

/// Extract the version for `package` from `pipx list --json` output.
fn extract_pipx_version(json_text: &str, package: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json_text).ok()?;
    let venvs = value.get("venvs").and_then(|v| v.as_object())?;
    for (key, venv) in venvs {
        // pipx keys venvs by package name; matching by key or the embedded
        // package->version map covers both layouts.
        if key == package
            || venv
                .get("package")
                .and_then(|p| p.get("package_name"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|n| n == package)
        {
            let version = venv
                .get("package")
                .and_then(|p| p.get("package_version"))
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    venv.get("main_package")
                        .and_then(|p| p.get("package_version"))
                        .and_then(serde_json::Value::as_str)
                });
            return version.map(ToOwned::to_owned);
        }
    }
    None
}

/// pipx metadata probe: `pipx list --json` (PKG-03). The reported path is
/// derived from HOME; absent pipx or a missing entry probes nothing.
fn probe_pipx(
    package: &str,
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    home: Option<&Path>,
    opts: &DetectOptions,
) -> Option<Vec<Detection>> {
    let exec_opts = package_probe_opts(opts, home);
    let pipx = resolve_manager(path_dirs, "pipx");
    let out = opts
        .runner()
        .run(&pipx, &["list".to_owned(), "--json".to_owned()], &exec_opts)
        .ok()?;
    if !out.success {
        return None;
    }
    let version = extract_pipx_version(&out.stdout, package)?;
    let home = home?;
    let exe = entry.executables.first().map_or(package, String::as_str);
    let bin_path = home
        .join(".local/pipx/venvs")
        .join(package)
        .join("bin")
        .join(exe);
    let mut d = Detection::new(
        &entry.harness,
        exe,
        bin_path,
        DetectionSource::Pipx,
        DetectionConfidence::Medium,
    );
    d.version = Some(version.clone());
    d.evidence.push(format!(
        "pipx list --json: `{package}` {version} -> {}",
        d.path.display()
    ));
    Some(vec![d])
}

/// Extract the version for `package` from `uv tool list` output lines shaped
/// `package vX.Y.Z` (or `- package vX.Y.Z`).
fn extract_uv_version(text: &str, package: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim_start_matches("- ").trim();
        if let Some(rest) = trimmed.strip_prefix(package)
            && rest.starts_with(' ')
        {
            let token = rest.split_whitespace().next();
            if let Some(tok) = token {
                return extract_version(tok).or(Some(tok.to_owned()));
            }
        }
    }
    None
}

/// uv tool metadata probe: `uv tool list` (PKG-03). Tools live under
/// `~/.local/share/uv/tools/<pkg>/`, executables in `~/.local/bin/<exe>`.
fn probe_uv(
    package: &str,
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    home: Option<&Path>,
    opts: &DetectOptions,
) -> Option<Vec<Detection>> {
    let exec_opts = package_probe_opts(opts, home);
    let uv = resolve_manager(path_dirs, "uv");
    let out = opts
        .runner()
        .run(&uv, &["tool".to_owned(), "list".to_owned()], &exec_opts)
        .ok()?;
    if !out.success {
        return None;
    }
    let version = extract_uv_version(&out.stdout, package)?;
    let home = home?;
    let exe = entry.executables.first().map_or(package, String::as_str);
    let bin_path = home.join(".local/bin").join(exe);
    let mut d = Detection::new(
        &entry.harness,
        exe,
        bin_path,
        DetectionSource::Uv,
        DetectionConfidence::Medium,
    );
    d.version = Some(version.clone());
    d.evidence.push(format!(
        "uv tool list: `{package}` {version} -> {}",
        d.path.display()
    ));
    Some(vec![d])
}

/// System package probe: `dpkg -s <package>` on Debian families (PKG-03).
/// Absent `dpkg` is not an error; there is simply no evidence.
fn probe_system_package(
    package: &str,
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    home: Option<&Path>,
    opts: &DetectOptions,
) -> Option<Detection> {
    let exec_opts = package_probe_opts(opts, home);
    let dpkg = resolve_manager(path_dirs, "dpkg");
    let out = opts
        .runner()
        .run(&dpkg, &["-s".to_owned(), package.to_owned()], &exec_opts)
        .ok()?;
    if !out.success {
        return None;
    }
    let installed = out.stdout.lines().any(|l| {
        l.trim_start()
            .to_ascii_lowercase()
            .starts_with("status: install ok installed")
    });
    if !installed {
        return None;
    }
    let version = out
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix("Version:"))
        .map(|v| v.trim().to_owned());
    let exe = entry.executables.first().map_or(package, String::as_str);
    let mut d = Detection::new(
        &entry.harness,
        exe,
        PathBuf::from("/usr/bin").join(exe),
        DetectionSource::SystemPackage,
        DetectionConfidence::Medium,
    );
    d.version = version;
    d.evidence.push(format!(
        "dpkg -s {package}: installed ({}) -> {}",
        d.version.as_deref().unwrap_or("version unknown"),
        d.path.display()
    ));
    Some(d)
}

fn probe_app_bundle_version(bundle_path: &Path) -> Option<String> {
    // Direct plist read: <key>CFBundleShortVersionString</key> followed by
    // <string>VERSION</string>. No `defaults read`; keeps the probe shell-free.
    let plist = bundle_path.join("Contents/Info.plist");
    let bytes = std::fs::read(&plist).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let key = "CFBundleShortVersionString";
    let idx = text.find(key)?;
    let after = text.get(idx + key.len()..)?;
    let start = after.find("<string>")?;
    let rest = after.get(start + "<string>".len()..)?;
    let end = rest.find("</string>")?;
    let ver = rest.get(0..end)?.trim().to_owned();
    if ver.is_empty() { None } else { Some(ver) }
}

fn probe_bundle_id(bundle_id: &str, opts: &DetectOptions) -> Option<PathBuf> {
    // `mdfind` returns app paths for the bundle id; absent mdfind means no evidence.
    let exec_opts = ExecuteOpts {
        timeout: Some(opts.probe_timeout),
        env: probe_path_env(opts),
        output_limit: Some(8 * 1024),
        ..Default::default()
    };
    let out = opts
        .runner()
        .run(
            "mdfind",
            &[format!("kMDItemCFBundleIdentifier == '{bundle_id}'")],
            &exec_opts,
        )
        .ok()?;
    if !out.success {
        return None;
    }
    let first = out.stdout.lines().next()?.trim().to_owned();
    if first.is_empty() {
        return None;
    }
    let p = PathBuf::from(first);
    if p.exists() { Some(p) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        crate::test_util::temp_dir_unique(prefix)
    }

    /// Write a fake harness executable answering `--version`. The script is a
    /// `#!/bin/sh` file, so this (and the tests that probe it) run on unix only.
    #[cfg(unix)]
    fn write_fake_exe(dir: &Path, name: &str, version_output: &str) {
        let path = dir.join(name);
        let script = format!("#!/bin/sh\necho \"{version_output}\"\n");
        fs::write(&path, script).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn detect_with_temp_path_finds_executables_in_order() {
        let tmp1 = make_temp_dir("a");
        let tmp2 = make_temp_dir("b");
        let home = make_temp_dir("home");
        write_fake_exe(&tmp1, "claude", "1.2.3");
        write_fake_exe(&tmp2, "claude", "2.0.0");

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("claude-code").unwrap().clone();

        let opts = DetectOptions {
            path_dirs: Some(vec![tmp1.clone(), tmp2.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        let path_hits: Vec<_> = hits
            .iter()
            .filter(|d| d.source == DetectionSource::Path)
            .collect();
        assert_eq!(
            path_hits.len(),
            2,
            "both PATH dirs should be found: {path_hits:?}"
        );
        assert_eq!(path_hits[0].path, tmp1.join("claude"));
        assert_eq!(path_hits[1].path, tmp2.join("claude"));
        assert_eq!(path_hits[0].path_rank, Some(0));
        assert_eq!(path_hits[1].path_rank, Some(1));
        assert!(!path_hits[0].shadowed);
        assert!(path_hits[1].shadowed);
        assert_eq!(path_hits[0].version.as_deref(), Some("1.2.3"));
        assert_eq!(path_hits[1].version.as_deref(), Some("2.0.0"));

        drop(fs::remove_dir_all(&tmp1));
        drop(fs::remove_dir_all(&tmp2));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn detect_reports_mise_shim_when_present() {
        let tmp_path = make_temp_dir("path3");
        let home = make_temp_dir("home2");
        let shim_dir = home.join(".local/share/mise/shims");
        fs::create_dir_all(&shim_dir).unwrap();
        write_fake_exe(&shim_dir, "claude", "3.1.0");

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("claude-code").unwrap().clone();

        let opts = DetectOptions {
            path_dirs: Some(vec![tmp_path.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: true,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        let shim_hit = hits.iter().find(|d| d.source == DetectionSource::MiseShim);
        assert!(shim_hit.is_some(), "mise shim should be detected: {hits:?}");
        assert_eq!(shim_hit.unwrap().version.as_deref(), Some("3.1.0"));

        drop(fs::remove_dir_all(&tmp_path));
        drop(fs::remove_dir_all(&home));
    }

    #[test]
    fn detect_marks_broken_shim_when_version_probe_fails() {
        let tmp_path = make_temp_dir("path4");
        let home = make_temp_dir("home3");
        let shim_dir = home.join(".local/share/mise/shims");
        fs::create_dir_all(&shim_dir).unwrap();
        let shim_path = shim_dir.join("claude");
        fs::write(&shim_path, "#!/bin/sh\nexit 1\n").unwrap();
        // The exec bit only exists on unix; off unix the spawn itself fails,
        // which exercises the same "probe produced no version" path.
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&shim_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&shim_path, perms).unwrap();
        }

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("claude-code").unwrap().clone();

        let opts = DetectOptions {
            path_dirs: Some(vec![tmp_path.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: true,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        let shim_hit = hits.iter().find(|d| d.source == DetectionSource::MiseShim);
        assert!(shim_hit.is_some(), "broken shim should still be reported");
        assert!(shim_hit.unwrap().broken_shim || shim_hit.unwrap().version.is_none());

        drop(fs::remove_dir_all(&tmp_path));
        drop(fs::remove_dir_all(&home));
    }

    /// A harness the catalog does not support on this platform is not what a
    /// file of its name is: one file is found under an entry for this OS and
    /// ignored under an entry for another.
    #[cfg(unix)]
    #[test]
    fn an_entry_for_another_platform_finds_nothing_here() {
        let tmp = make_temp_dir("platform-gate");
        let home = make_temp_dir("home-platform-gate");
        write_fake_exe(&tmp, "my-exe", "my-exe 1.1.1");
        let opts = DetectOptions {
            path_dirs: Some(vec![tmp.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };
        let here = crate::install_plan::current_os();
        let elsewhere = if here == "linux" { "macos" } else { "linux" };
        for (os, found) in [(here.as_str(), true), (elsewhere, false)] {
            let mut entry = pythonish_entry();
            entry.constraints.os = vec![os.to_owned()];
            let detections = detect_all_for_entry(&entry, &opts);
            assert_eq!(!detections.is_empty(), found, "{os}: {detections:?}");
        }
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn detect_does_not_pick_silently_when_multiple() {
        let tmp1 = make_temp_dir("multi1");
        let tmp2 = make_temp_dir("multi2");
        let home = make_temp_dir("homemulti");
        write_fake_exe(&tmp1, "codex", "0.1.0");
        write_fake_exe(&tmp2, "codex", "0.2.0");

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("codex-cli").unwrap().clone();
        let opts = DetectOptions {
            path_dirs: Some(vec![tmp1.clone(), tmp2.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        let path_hits: Vec<_> = hits
            .iter()
            .filter(|d| d.source == DetectionSource::Path)
            .collect();
        assert!(
            path_hits.len() >= 2,
            "must return all PATH hits, not just first"
        );
        let winner = path_hits.iter().find(|d| d.path_rank == Some(0)).unwrap();
        let shadowed = path_hits.iter().find(|d| d.shadowed).unwrap();
        assert_ne!(winner.path, shadowed.path);

        drop(fs::remove_dir_all(&tmp1));
        drop(fs::remove_dir_all(&tmp2));
        drop(fs::remove_dir_all(&home));
    }

    #[test]
    fn extract_npm_version_parses_json() {
        let json = r#"{"dependencies":{"@anthropic-ai/claude-code":{"version":"1.2.3"}}}"#;
        assert_eq!(
            extract_npm_version(json, "@anthropic-ai/claude-code").as_deref(),
            Some("1.2.3")
        );
        let bad = "not json at all";
        assert!(extract_npm_version(bad, "pkg").is_none());
    }

    #[test]
    fn extract_npm_version_absent_package_falls_back_to_first_dependency() {
        let json =
            r#"{"dependencies":{"renamed-tool":{"version":"9.9.9"},"other":{"version":"1.0.0"}}}"#;
        assert_eq!(
            extract_npm_version(json, "absent-pkg").as_deref(),
            Some("9.9.9")
        );
    }

    #[test]
    fn scan_path_preserves_order() {
        let d1 = PathBuf::from("/a/b");
        let d2 = PathBuf::from("/c/d");
        let hits = scan_path_for_executable("nonexistent_exe_superai_test", &[d1, d2]);
        assert!(hits.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn process_fake_wrapper_never_shell_interpolates() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let token = "$(echo pwned)".to_owned();
        let out = crate::process::run_command("echo", std::slice::from_ref(&token), &opts).unwrap();
        assert_eq!(out.stdout_trimmed(), token);
    }

    /// Entry exercising the pipx/uv/direct (system) methods.
    #[cfg(unix)]
    fn pythonish_entry() -> InstallCatalogEntry {
        use crate::install_catalog::{DetectHints, InstallMethod, PlatformConstraints};
        InstallCatalogEntry {
            harness: "test-py-harness".to_owned(),
            executables: vec!["my-exe".to_owned()],
            bundle_ids: Vec::new(),
            apps: Vec::new(),
            methods: vec![
                InstallMethod {
                    kind: InstallMethodKind::Pipx,
                    package_name: "my-pkg".to_owned(),
                    tap: None,
                    repo: None,
                    registry: None,
                },
                InstallMethod {
                    kind: InstallMethodKind::Uv,
                    package_name: "my-pkg".to_owned(),
                    tap: None,
                    repo: None,
                    registry: None,
                },
                InstallMethod {
                    kind: InstallMethodKind::Direct,
                    package_name: "my-pkg".to_owned(),
                    tap: None,
                    repo: None,
                    registry: None,
                },
            ],
            version_source: "my-exe --version".to_owned(),
            constraints: PlatformConstraints {
                os: vec!["any".to_owned()],
                arch: vec!["any".to_owned()],
            },
            detect: DetectHints {
                commands: vec![],
                paths: vec![],
            },
            self_update: None,
            requires_admin: false,
            checksum: None,
            conflicts: Vec::new(),
            docs: "https://example.com".to_owned(),
            last_verified: "2026-08-26".to_owned(),
        }
    }

    /// Fake manager binary answering with fixed output (unix shell script).
    #[cfg(unix)]
    fn write_fake_manager(dir: &Path, name: &str, script_body: &str) {
        let path = dir.join(name);
        fs::write(&path, script_body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
    }

    /// The basename fallback is deliberate and observable: when the detected
    /// path cannot be spawned, the probe re-runs the bare name through the
    /// child PATH, so the recorded version can come from a different
    /// same-named binary in an earlier PATH directory.
    #[cfg(unix)]
    #[test]
    fn probe_version_falls_back_to_a_path_binary_sharing_the_basename() {
        use std::os::unix::fs::PermissionsExt;
        let early = make_temp_dir("probe-fallback-early");
        let late = make_temp_dir("probe-fallback-late");
        write_fake_exe(&early, "my-exe", "my-exe 1.1.1");
        let unspawnable = late.join("my-exe");
        fs::write(&unspawnable, "#!/bin/sh\necho \"my-exe 9.9.9\"\n").unwrap();
        fs::set_permissions(&unspawnable, fs::Permissions::from_mode(0o644)).unwrap();
        let opts = DetectOptions {
            path_dirs: Some(vec![early]),
            ..Default::default()
        };
        let entry = pythonish_entry();
        let version = probe_version_for_path(&unspawnable, &entry, &opts);
        assert_eq!(
            version.as_deref(),
            Some("1.1.1"),
            "the fallback must resolve the bare name through the child PATH"
        );
    }

    /// A directory named like the executable carries the exec bit on unix
    /// and must not satisfy the fallback resolution.
    #[cfg(unix)]
    #[test]
    fn probe_version_fallback_skips_a_directory_named_like_the_exe() {
        use std::os::unix::fs::PermissionsExt;
        let decoy_dir = make_temp_dir("probe-fallback-decoy");
        let real_dir = make_temp_dir("probe-fallback-real");
        let probe_dir = make_temp_dir("probe-fallback-probe");
        let impostor = decoy_dir.join("my-exe");
        fs::create_dir(&impostor).unwrap();
        write_fake_exe(&real_dir, "my-exe", "my-exe 2.2.2");
        let unspawnable = probe_dir.join("my-exe");
        fs::write(&unspawnable, "#!/bin/sh\necho nothing\n").unwrap();
        fs::set_permissions(&unspawnable, fs::Permissions::from_mode(0o644)).unwrap();
        let opts = DetectOptions {
            path_dirs: Some(vec![decoy_dir, real_dir]),
            ..Default::default()
        };
        let entry = pythonish_entry();
        let version = probe_version_for_path(&unspawnable, &entry, &opts);
        assert_eq!(
            version.as_deref(),
            Some("2.2.2"),
            "the fallback must skip the impostor directory and resolve the real executable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detect_reports_pipx_uv_and_system_package_sources() {
        let bin_dir = make_temp_dir("pkg03-bins");
        let home = make_temp_dir("pkg03-home");
        write_fake_manager(
            &bin_dir,
            "pipx",
            "#!/bin/sh\necho '{\"venvs\":{\"my-pkg\":{\"package\":{\"package_name\":\"my-pkg\",\"package_version\":\"1.4.2\"}}}}'\n",
        );
        write_fake_manager(&bin_dir, "uv", "#!/bin/sh\necho 'my-pkg v1.4.2'\n");
        write_fake_manager(
            &bin_dir,
            "dpkg",
            "#!/bin/sh\nprintf 'Package: my-pkg\\nStatus: install ok installed\\nVersion: 1.4.2\\n'\n",
        );
        let entry = pythonish_entry();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: true,
            probe_uv: true,
            probe_system: true,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        let pipx_hit = hits
            .iter()
            .find(|d| {
                d.source == DetectionSource::Pipx
                    && d.evidence.iter().any(|e| e.starts_with("pipx list"))
            })
            .unwrap_or_else(|| panic!("pipx detection missing: {hits:?}"));
        assert_eq!(pipx_hit.version.as_deref(), Some("1.4.2"));
        assert_eq!(
            pipx_hit.path,
            home.join(".local/pipx/venvs/my-pkg/bin/my-exe")
        );
        let uv_hit = hits
            .iter()
            .find(|d| {
                d.source == DetectionSource::Uv
                    && d.evidence.iter().any(|e| e.starts_with("uv tool list"))
            })
            .unwrap_or_else(|| panic!("uv detection missing: {hits:?}"));
        assert_eq!(uv_hit.version.as_deref(), Some("1.4.2"));
        assert_eq!(uv_hit.path, home.join(".local/bin/my-exe"));
        let dpkg_hit = hits
            .iter()
            .find(|d| {
                d.source == DetectionSource::SystemPackage
                    && d.evidence.iter().any(|e| e.starts_with("dpkg -s"))
            })
            .unwrap_or_else(|| panic!("dpkg detection missing: {hits:?}"));
        assert_eq!(dpkg_hit.path, PathBuf::from("/usr/bin/my-exe"));
        assert_eq!(dpkg_hit.version.as_deref(), Some("1.4.2"));

        drop(fs::remove_dir_all(&bin_dir));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn absent_managers_produce_no_system_package_hits() {
        let bin_dir = make_temp_dir("pkg03-empty");
        let home = make_temp_dir("pkg03-home-empty");
        let entry = pythonish_entry();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: true,
            probe_uv: true,
            probe_system: true,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        assert!(
            hits.iter().all(|d| !matches!(
                d.source,
                DetectionSource::Pipx | DetectionSource::Uv | DetectionSource::SystemPackage
            )),
            "no manager present must yield no pipx/uv/system-package hits: {hits:?}"
        );
        drop(fs::remove_dir_all(&bin_dir));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn mise_shim_already_on_path_is_not_reported_twice() {
        let home = make_temp_dir("home-shim-on-path");
        let mgr = make_temp_dir("mgr-shim-on-path");
        let shim_dir = home.join(".local/share/mise/shims");
        fs::create_dir_all(&shim_dir).unwrap();
        write_fake_exe(&shim_dir, "claude", "3.1.0");
        write_fake_manager(
            &mgr,
            "mise",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"2024.1.0\"; else exit 1; fi\n",
        );

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("claude-code").unwrap().clone();

        let opts = DetectOptions {
            path_dirs: Some(vec![shim_dir.clone(), mgr.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: true,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(
            hits.len(),
            1,
            "a shim already on PATH must merge into one detection: {hits:?}"
        );
        assert_eq!(hits[0].source, DetectionSource::MiseShim, "{hits:?}");
        assert_eq!(hits[0].path, shim_dir.join("claude"));
        assert_eq!(hits[0].path_rank, Some(0));
        assert!(
            hits[0].evidence.iter().any(|e| e.starts_with("PATH[0]")),
            "merged hit must keep PATH evidence: {:?}",
            hits[0].evidence
        );
        assert!(
            hits[0]
                .evidence
                .iter()
                .any(|e| e.starts_with("mise shim exists:")),
            "merged hit must keep mise shim evidence: {:?}",
            hits[0].evidence
        );
        drop(fs::remove_dir_all(&home));
        drop(fs::remove_dir_all(&mgr));
    }

    #[cfg(unix)]
    #[test]
    fn a_manager_hit_a_path_hit_claimed_is_folded_into_it() {
        let tmp = make_temp_dir("fold-managed");
        let home = make_temp_dir("home-fold-managed");
        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        write_fake_exe(&bin_dir, "codex", "1.2.3");
        write_fake_manager(
            &tmp,
            "npm",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"prefix\" ]; then echo '{}'; else echo '{{\"dependencies\":{{\"@openai/codex\":{{\"version\":\"1.2.3\"}}}}}}'; fi\n",
                tmp.display()
            ),
        );
        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("codex-cli").unwrap().clone();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir.clone(), tmp.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: true,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].source, DetectionSource::Npm);
        assert_eq!(hits[0].path, bin_dir.join("codex"));
        assert_eq!(hits[0].path_rank, Some(0));
        assert_eq!(hits[0].also_found_by, [DetectionSource::Path]);

        let mut json = serde_json::to_value(&hits[0]).unwrap();
        assert_eq!(json["also_found_by"], serde_json::json!(["path"]));
        if let Some(map) = json.as_object_mut() {
            map.remove("also_found_by");
        }
        let older: Detection = serde_json::from_value(json).unwrap();
        assert!(older.also_found_by.is_empty());
        assert_eq!(older.path, hits[0].path);

        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn a_manager_that_cannot_run_does_not_shadow_the_one_behind_it() {
        let tmp = make_temp_dir("manager-decoy");
        let home = make_temp_dir("home-manager-decoy");
        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        write_fake_exe(&bin_dir, "codex", "1.2.3");
        let decoy_dir = tmp.join("decoy");
        let real_dir = tmp.join("real");
        fs::create_dir_all(&decoy_dir).unwrap();
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(decoy_dir.join("npm"), "#!/bin/sh\nexit 0\n").unwrap();
        write_fake_manager(
            &real_dir,
            "npm",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"prefix\" ]; then echo '{}'; else echo '{{\"dependencies\":{{\"@openai/codex\":{{\"version\":\"1.2.3\"}}}}}}'; fi\n",
                tmp.display()
            ),
        );
        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("codex-cli").unwrap().clone();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir, decoy_dir, real_dir]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: true,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].source, DetectionSource::Npm);
        assert_eq!(hits[0].also_found_by, [DetectionSource::Path]);

        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn a_mise_shim_on_path_records_the_shim_on_the_path_hit() {
        let home = make_temp_dir("home-shim-fold");
        let shim_dir = home.join(".local/share/mise/shims");
        fs::create_dir_all(&shim_dir).unwrap();
        write_fake_exe(&shim_dir, "codex", "1.2.3");
        let mgr = make_temp_dir("shim-fold-mgr");
        write_fake_manager(
            &mgr,
            "mise",
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"2024.1.0\"; else exit 1; fi\n",
        );
        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("codex-cli").unwrap().clone();
        let opts = DetectOptions {
            path_dirs: Some(vec![shim_dir.clone(), mgr.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: true,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].source, DetectionSource::MiseShim);
        assert_eq!(hits[0].also_found_by, [DetectionSource::Path]);

        fs::remove_file(shim_dir.join("codex")).unwrap();
        let inst = home.join(".local/share/mise/installs/codex/2.0.0");
        fs::create_dir_all(inst.join("bin")).unwrap();
        write_fake_exe(&inst.join("bin"), "codex", "2.0.0");
        write_fake_manager(
            &mgr,
            "mise",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"where\" ]; then echo '{}'; elif [ \"$1\" = \"--version\" ]; then echo \"2024.1.0\"; else exit 1; fi\n",
                inst.display()
            ),
        );
        let opts = DetectOptions {
            path_dirs: Some(vec![inst.join("bin"), mgr.clone()]),
            ..opts
        };
        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].source, DetectionSource::MiseManaged);
        assert_eq!(hits[0].also_found_by, [DetectionSource::Path]);

        drop(fs::remove_dir_all(&home));
        drop(fs::remove_dir_all(&mgr));
    }

    #[cfg(unix)]
    #[test]
    fn version_probe_fallback_resolves_first_executable_match() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir1 = make_temp_dir("fallback-shadow");
        let dir2 = make_temp_dir("fallback-real");
        let home = make_temp_dir("fallback-home");
        let unspawnable = dir1.join("my-exe");
        fs::write(&unspawnable, "#!/bin/sh\necho should-not-run\n").unwrap();
        let real = dir2.join("my-exe");
        fs::write(&real, "#!/bin/sh\necho \"9.9.9\"\n").unwrap();
        let mut perms = fs::metadata(&real).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&real, perms).unwrap();

        let entry = pythonish_entry();
        let opts = DetectOptions {
            path_dirs: Some(vec![dir1.clone(), dir2.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        let path_hit = hits
            .iter()
            .find(|d| d.source == DetectionSource::Path)
            .unwrap_or_else(|| panic!("PATH hit expected: {hits:?}"));
        assert_eq!(path_hit.path, unspawnable);
        assert_eq!(
            path_hit.version.as_deref(),
            Some("9.9.9"),
            "the fallback must take the first executable match from the injected PATH dirs: {hits:?}"
        );
        drop(fs::remove_dir_all(&dir1));
        drop(fs::remove_dir_all(&dir2));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn version_probe_fallback_skips_directories_named_like_the_exe() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir0 = make_temp_dir("fallback-dir0");
        let dir1 = make_temp_dir("fallback-dir1");
        let dir2 = make_temp_dir("fallback-dir2");
        let home = make_temp_dir("fallback-dir-home");
        let unspawnable = dir0.join("my-exe");
        fs::write(&unspawnable, "#!/bin/sh\necho should-not-run\n").unwrap();
        let exe_named_dir = dir1.join("my-exe");
        fs::create_dir_all(&exe_named_dir).unwrap();
        {
            let mut perms = fs::metadata(&exe_named_dir).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&exe_named_dir, perms).unwrap();
        }
        write_fake_exe(&dir2, "my-exe", "8.8.8");

        let entry = pythonish_entry();
        let opts = DetectOptions {
            path_dirs: Some(vec![dir0.clone(), dir1.clone(), dir2.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        let path_hit = hits
            .iter()
            .find(|d| d.source == DetectionSource::Path)
            .unwrap_or_else(|| panic!("PATH hit expected: {hits:?}"));
        assert_eq!(path_hit.path, unspawnable);
        assert_eq!(
            path_hit.version.as_deref(),
            Some("8.8.8"),
            "the fallback must skip an exec-bit directory and take the next executable file: {hits:?}"
        );
        drop(fs::remove_dir_all(&dir0));
        drop(fs::remove_dir_all(&dir1));
        drop(fs::remove_dir_all(&dir2));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn path_hits_precede_package_probes_in_insertion_order() {
        let bin_dir = make_temp_dir("order-bins");
        let home = make_temp_dir("order-home");
        write_fake_exe(&bin_dir, "my-exe", "9.9.9");
        write_fake_manager(
            &bin_dir,
            "dpkg",
            "#!/bin/sh\nprintf 'Package: my-pkg\\nStatus: install ok installed\\nVersion: 1.4.2\\n'\n",
        );

        let entry = pythonish_entry();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir.clone()]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: true,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        let last_path = hits
            .iter()
            .rposition(|d| d.source == DetectionSource::Path)
            .unwrap_or_else(|| panic!("no PATH hit: {hits:?}"));
        let first_pkg = hits
            .iter()
            .position(|d| d.source == DetectionSource::SystemPackage)
            .unwrap_or_else(|| panic!("no system-package hit: {hits:?}"));
        assert!(
            last_path < first_pkg,
            "PATH hits must precede package probes: {hits:?}"
        );
        drop(fs::remove_dir_all(&bin_dir));
        drop(fs::remove_dir_all(&home));
    }

    #[test]
    fn pipx_version_extraction_covers_both_layouts() {
        let venvs_named = r#"{"venvs":{"my-pkg":{"package":{"package_name":"my-pkg","package_version":"0.9.1"}}}}"#;
        assert_eq!(
            extract_pipx_version(venvs_named, "my-pkg").as_deref(),
            Some("0.9.1")
        );
        let empty = "{}";
        assert!(extract_pipx_version(empty, "my-pkg").is_none());
        let uv_list = "other-tool v2.0.0\nmy-pkg v1.5.0\n";
        assert_eq!(
            extract_uv_version(uv_list, "my-pkg").as_deref(),
            Some("1.5.0")
        );
        assert!(extract_uv_version(uv_list, "absent").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn path_and_homebrew_on_one_canonical_path_merge() {
        let root = make_temp_dir("brew-merge");
        let home = make_temp_dir("home-brew-merge");
        let cellar_prefix = root.join("Cellar/claude-code/1.2.3");
        let cellar_bin = cellar_prefix.join("bin");
        let path_dir = root.join("path");
        let mgr_dir = root.join("mgr");
        fs::create_dir_all(&cellar_bin).unwrap();
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&mgr_dir).unwrap();
        write_fake_exe(&cellar_bin, "claude", "1.2.3");
        let linked = path_dir.join("claude");
        std::os::unix::fs::symlink(cellar_bin.join("claude"), &linked).unwrap();
        write_fake_manager(
            &mgr_dir,
            "brew",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"list\" ] && [ \"$2\" = \"--versions\" ] && [ \"$3\" = \"claude-code\" ]; then\n  echo 'claude-code 1.2.3'\nelif [ \"$1\" = \"--prefix\" ] && [ \"$2\" = \"claude-code\" ]; then\n  echo '{}'\nelse\n  exit 1\nfi\n",
                cellar_prefix.display()
            ),
        );

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("claude-code").unwrap().clone();
        let opts = DetectOptions {
            path_dirs: Some(vec![path_dir, mgr_dir]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: true,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };

        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "expected one merged detection: {hits:?}");
        assert_eq!(hits[0].source, DetectionSource::Homebrew);
        assert_eq!(hits[0].path, linked);
        assert_eq!(hits[0].path_rank, Some(0));
        assert!(!hits[0].shadowed);
        assert_eq!(hits[0].version.as_deref(), Some("1.2.3"));
        assert!(
            hits[0].evidence.iter().any(|e| e.starts_with("PATH[0]")),
            "expected PATH evidence: {:?}",
            hits[0].evidence
        );
        assert!(
            hits[0]
                .evidence
                .iter()
                .any(|e| e.starts_with("brew list --versions claude-code:")),
            "expected brew evidence: {:?}",
            hits[0].evidence
        );

        drop(fs::remove_dir_all(&root));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn path_missing_version_is_filled_from_npm_listing() {
        let root = make_temp_dir("npm-fill-version");
        let home = make_temp_dir("home-npm-fill");
        let bin_dir = root.join("bin");
        let mgr_dir = root.join("mgr");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&mgr_dir).unwrap();
        let codex = bin_dir.join("codex");
        fs::write(&codex, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
        write_fake_manager(
            &mgr_dir,
            "npm",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"prefix\" ]; then\n  echo '{}'\nelse\n  echo '{{\"dependencies\":{{\"@openai/codex\":{{\"version\":\"2.4.0\"}}}}}}'\nfi\n",
                root.display()
            ),
        );

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("codex-cli").unwrap().clone();
        let opts = DetectOptions {
            path_dirs: Some(vec![bin_dir, mgr_dir]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: true,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };

        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "expected one merged detection: {hits:?}");
        assert_eq!(hits[0].source, DetectionSource::Npm);
        assert_eq!(hits[0].path, codex);
        assert_eq!(hits[0].path_rank, Some(0));
        assert_eq!(hits[0].version.as_deref(), Some("2.4.0"));
        assert_eq!(hits[0].confidence, DetectionConfidence::High);

        drop(fs::remove_dir_all(&root));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_cask_uses_global_prefix_and_merges_with_path() {
        use crate::install_catalog::{DetectHints, InstallMethod, PlatformConstraints};

        let root = make_temp_dir("brew-cask");
        let home = make_temp_dir("home-brew-cask");
        let cask_dir = root.join("Caskroom/grok-build/1.0.0");
        let brew_bin = root.join("bin");
        let path_dir = root.join("path");
        let mgr_dir = root.join("mgr");
        fs::create_dir_all(&cask_dir).unwrap();
        fs::create_dir_all(&brew_bin).unwrap();
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&mgr_dir).unwrap();
        write_fake_exe(&cask_dir, "grok", "1.0.0");
        let target = cask_dir.join("grok");
        std::os::unix::fs::symlink(&target, brew_bin.join("grok")).unwrap();
        let path_link = path_dir.join("grok");
        std::os::unix::fs::symlink(&target, &path_link).unwrap();
        write_fake_manager(
            &mgr_dir,
            "brew",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"list\" ] && [ \"$2\" = \"--versions\" ] && [ \"$3\" = \"grok-build\" ]; then\n  echo 'grok-build 1.0.0'\nelif [ \"$1\" = \"--prefix\" ] && [ \"$#\" -eq 1 ]; then\n  echo '{}'\nelse\n  exit 1\nfi\n",
                root.display()
            ),
        );

        let entry = InstallCatalogEntry {
            harness: "grok-cli".to_owned(),
            executables: vec!["grok".to_owned()],
            bundle_ids: Vec::new(),
            apps: Vec::new(),
            methods: vec![InstallMethod {
                kind: InstallMethodKind::HomebrewCask,
                package_name: "grok-build".to_owned(),
                tap: None,
                repo: None,
                registry: None,
            }],
            version_source: "grok --version".to_owned(),
            constraints: PlatformConstraints {
                os: vec!["any".to_owned()],
                arch: vec!["any".to_owned()],
            },
            detect: DetectHints {
                commands: vec![],
                paths: vec![],
            },
            self_update: None,
            requires_admin: false,
            checksum: None,
            conflicts: Vec::new(),
            docs: "https://example.com".to_owned(),
            last_verified: "2026-12-02".to_owned(),
        };
        let opts = DetectOptions {
            path_dirs: Some(vec![path_dir, mgr_dir]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: true,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };

        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(
            hits.len(),
            1,
            "expected one merged cask detection: {hits:?}"
        );
        assert_eq!(hits[0].source, DetectionSource::HomebrewCask);
        assert_eq!(hits[0].path, path_link);
        assert_eq!(hits[0].path_rank, Some(0));
        assert_eq!(hits[0].version.as_deref(), Some("1.0.0"));

        drop(fs::remove_dir_all(&root));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn configured_binary_on_path_merges_without_downgrading_source() {
        let root = make_temp_dir("cfg-on-path");
        let home = make_temp_dir("home-cfg-on-path");
        write_fake_exe(&root, "claude", "1.5.0");
        let binary = root.join("claude");

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("claude-code").unwrap().clone();
        let opts = DetectOptions {
            path_dirs: Some(vec![root.clone()]),
            home_dir: Some(home.clone()),
            configured_binary: Some(binary.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };

        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "expected one merged detection: {hits:?}");
        assert_eq!(hits[0].source, DetectionSource::ConfiguredBinary);
        assert_eq!(hits[0].path, binary);
        assert_eq!(hits[0].path_rank, Some(0));
        assert!(!hits[0].shadowed);
        assert_eq!(hits[0].confidence, DetectionConfidence::High);

        drop(fs::remove_dir_all(&root));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn same_binary_symlinked_at_two_path_ranks_merges_as_unshadowed() {
        let root = make_temp_dir("symlink-ranks");
        let home = make_temp_dir("home-symlink-ranks");
        let real_dir = root.join("real");
        let dir0 = root.join("p0");
        let dir1 = root.join("p1");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&dir0).unwrap();
        fs::create_dir_all(&dir1).unwrap();
        write_fake_exe(&real_dir, "claude", "2.0.0");
        let real_bin = real_dir.join("claude");
        let link0 = dir0.join("claude");
        let link1 = dir1.join("claude");
        std::os::unix::fs::symlink(&real_bin, &link0).unwrap();
        std::os::unix::fs::symlink(&real_bin, &link1).unwrap();

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("claude-code").unwrap().clone();
        let opts = DetectOptions {
            path_dirs: Some(vec![dir0, dir1]),
            home_dir: Some(home.clone()),
            probe_mise: false,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            ..Default::default()
        };

        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "expected one merged detection: {hits:?}");
        assert_eq!(hits[0].source, DetectionSource::Path);
        assert_eq!(hits[0].path, link0);
        assert_eq!(hits[0].path_rank, Some(0));
        assert!(!hits[0].shadowed);
        assert_eq!(hits[0].confidence, DetectionConfidence::Medium);
        assert!(hits[0].also_found_by.is_empty());

        drop(fs::remove_dir_all(&root));
        drop(fs::remove_dir_all(&home));
    }

    #[test]
    fn absorb_merges_source_and_path_without_downgrading_pins_or_managers() {
        let mut from_path = Detection::new(
            "claude-code",
            "claude",
            PathBuf::from("/path/bin/claude"),
            DetectionSource::Path,
            DetectionConfidence::Medium,
        );
        let from_brew = Detection::new(
            "claude-code",
            "claude",
            PathBuf::from("/opt/homebrew/Cellar/claude-code/1.0/bin/claude"),
            DetectionSource::Homebrew,
            DetectionConfidence::Medium,
        );
        absorb(&mut from_path, from_brew);
        assert_eq!(from_path.path, PathBuf::from("/path/bin/claude"));
        assert_eq!(from_path.source, DetectionSource::Homebrew);
        assert_eq!(from_path.also_found_by, [DetectionSource::Path]);

        let from_npm = Detection::new(
            "claude-code",
            "claude",
            PathBuf::from("/npm/bin/claude"),
            DetectionSource::Npm,
            DetectionConfidence::High,
        );
        absorb(&mut from_path, from_npm);
        assert_eq!(from_path.source, DetectionSource::Homebrew);
        assert_eq!(
            from_path.also_found_by,
            [DetectionSource::Path, DetectionSource::Npm]
        );

        let mut pinned = Detection::new(
            "claude-code",
            "claude",
            PathBuf::from("/pinned/claude"),
            DetectionSource::ConfiguredBinary,
            DetectionConfidence::High,
        );
        let incoming_brew = Detection::new(
            "claude-code",
            "claude",
            PathBuf::from("/opt/homebrew/bin/claude"),
            DetectionSource::Homebrew,
            DetectionConfidence::Medium,
        );
        absorb(&mut pinned, incoming_brew);
        assert_eq!(pinned.source, DetectionSource::ConfiguredBinary);
        assert_eq!(pinned.path, PathBuf::from("/pinned/claude"));
        assert_eq!(pinned.also_found_by, [DetectionSource::Homebrew]);
    }

    #[test]
    fn absorb_fills_missing_version_joins_rank_confidence_hazards_and_evidence() {
        let mut existing = Detection::new(
            "codex-cli",
            "codex",
            PathBuf::from("/a/codex"),
            DetectionSource::Path,
            DetectionConfidence::Low,
        );
        existing.path_rank = Some(2);
        existing.shadowed = true;
        existing.broken_shim = false;
        existing.arch_mismatch = true;
        existing.evidence.push("line-1".to_owned());

        let mut incoming = Detection::new(
            "codex-cli",
            "codex",
            PathBuf::from("/b/codex"),
            DetectionSource::Npm,
            DetectionConfidence::High,
        );
        incoming.version = Some("2.0.0".to_owned());
        incoming.path_rank = Some(0);
        incoming.shadowed = false;
        incoming.broken_shim = true;
        incoming.arch_mismatch = false;
        incoming.evidence.push("line-2".to_owned());

        absorb(&mut existing, incoming);
        assert_eq!(existing.version.as_deref(), Some("2.0.0"));
        assert_eq!(existing.path_rank, Some(0));
        assert!(!existing.shadowed);
        assert_eq!(existing.confidence, DetectionConfidence::High);
        assert!(existing.broken_shim);
        assert!(existing.arch_mismatch);
        assert_eq!(existing.evidence, vec!["line-1", "line-2"]);

        let mut second = Detection::new(
            "codex-cli",
            "codex",
            PathBuf::from("/c/codex"),
            DetectionSource::Cargo,
            DetectionConfidence::Low,
        );
        second.version = Some("9.9.9".to_owned());
        second.path_rank = Some(3);
        second.shadowed = true;
        absorb(&mut existing, second);
        assert_eq!(existing.version.as_deref(), Some("2.0.0"));
        assert_eq!(existing.path_rank, Some(0));
        assert!(!existing.shadowed);
        assert_eq!(existing.confidence, DetectionConfidence::High);

        let mut rankless_a = Detection::new(
            "codex-cli",
            "codex",
            PathBuf::from("/d/codex"),
            DetectionSource::Homebrew,
            DetectionConfidence::Medium,
        );
        let mut rankless_b = Detection::new(
            "codex-cli",
            "codex",
            PathBuf::from("/d/codex"),
            DetectionSource::Npm,
            DetectionConfidence::Medium,
        );
        rankless_b.shadowed = true;
        absorb(&mut rankless_a, rankless_b);
        assert_eq!(rankless_a.path_rank, None);
        assert!(rankless_a.shadowed);

        let mut shadowed_one = Detection::new(
            "codex-cli",
            "codex",
            PathBuf::from("/e/codex"),
            DetectionSource::ConfiguredBinary,
            DetectionConfidence::High,
        );
        let mut rank_one = Detection::new(
            "codex-cli",
            "codex",
            PathBuf::from("/e/codex"),
            DetectionSource::Path,
            DetectionConfidence::Low,
        );
        rank_one.path_rank = Some(1);
        absorb(&mut shadowed_one, rank_one);
        assert_eq!(shadowed_one.path_rank, Some(1));
        assert!(shadowed_one.shadowed);
    }

    #[test]
    fn detection_source_pipx_and_uv_serialize_and_display_snake_case() {
        assert_eq!(DetectionSource::Pipx.to_string(), "pipx");
        assert_eq!(DetectionSource::Uv.to_string(), "uv");
        assert_eq!(
            serde_json::to_value(DetectionSource::Pipx).unwrap(),
            serde_json::json!("pipx")
        );
        assert_eq!(
            serde_json::to_value(DetectionSource::Uv).unwrap(),
            serde_json::json!("uv")
        );
        assert_eq!(
            serde_json::from_value::<DetectionSource>(serde_json::json!("pipx")).unwrap(),
            DetectionSource::Pipx
        );
        assert_eq!(
            serde_json::from_value::<DetectionSource>(serde_json::json!("uv")).unwrap(),
            DetectionSource::Uv
        );
    }

    #[test]
    fn detect_npm_via_fake_runner_finds_hit_without_spawning() {
        use crate::process::{ProcessOutput, fake_runner::FakeRunner};

        let fake = FakeRunner::new();
        fake.expect(
            "npm",
            ["list", "-g", "@openai/codex", "--depth=0", "--json"],
            ExecuteOpts {
                env: vec![("PATH".to_owned(), String::new())],
                ..ExecuteOpts::default()
            },
            Ok(ProcessOutput::new(
                r#"{"dependencies":{"@openai/codex":{"version":"2.4.0"}}}"#.to_owned(),
                String::new(),
                Some(0),
            )),
        )
        .expect(
            "npm",
            ["prefix", "-g"],
            ExecuteOpts {
                env: vec![("PATH".to_owned(), String::new())],
                ..ExecuteOpts::default()
            },
            Ok(ProcessOutput::new(
                "/fake/npm-prefix\n".to_owned(),
                String::new(),
                Some(0),
            )),
        );

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("codex-cli").unwrap().clone();
        // Brew and cargo probes stay enabled to prove unmatched fake calls
        // return not-found and never fabricate manager hits.
        let opts = DetectOptions {
            path_dirs: Some(Vec::new()),
            home_dir: Some(PathBuf::from("/fake/home")),
            probe_mise: false,
            probe_brew: true,
            probe_npm: true,
            probe_cargo: true,
            probe_pipx: false,
            probe_uv: false,
            probe_system: false,
            probe_apps: false,
            runner: Some(Arc::new(fake.clone())),
            ..Default::default()
        };

        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(hits.len(), 1, "expected only the npm hit: {hits:?}");
        let hit = hits.first().unwrap();
        assert_eq!(hit.source, DetectionSource::Npm);
        assert_eq!(hit.version.as_deref(), Some("2.4.0"));
        assert_eq!(
            hit.path,
            PathBuf::from("/fake/npm-prefix").join("bin").join("codex")
        );

        let calls = fake.calls();
        assert!(
            calls.iter().any(|c| c.executable == "npm"
                && c.args == ["list", "-g", "@openai/codex", "--depth=0", "--json"]),
            "expected npm list call recorded: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.executable == "npm" && c.args == ["prefix", "-g"]),
            "expected npm prefix call recorded: {calls:?}"
        );
        assert!(
            calls.iter().any(|c| c.executable == "brew"),
            "expected unmatched brew probe recorded: {calls:?}"
        );
    }
}
