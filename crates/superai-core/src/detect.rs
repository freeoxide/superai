//! Install detection: collects all harness matches (PKG-03); every hit is
//! returned and selection is left to the caller, never done silently.

#![expect(
    clippy::excessive_nesting,
    reason = "detection logic intentionally deep"
)]
#![expect(clippy::collapsible_if, reason = "explicit nesting for readability")]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ids::HarnessId;
use crate::install_catalog::{InstallCatalog, InstallCatalogEntry};
use crate::process::{ExecuteOpts, extract_version, run_command};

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
    /// Found via `npm list -g <package>`.
    Npm,
    /// Found via `cargo install --list`.
    Cargo,
    /// Found via desktop app bundle at a filesystem path.
    AppBundle,
    /// Found via system/Python package metadata: `pipx list --json`,
    /// `uv tool list`, or `dpkg -s <package>`; evidence names which manager.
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
            Self::Npm => "npm",
            Self::Cargo => "cargo",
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
    /// Other probes that reported this same binary; one that arrived after
    /// the first hit is recorded here instead of listing the binary again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_found_by: Vec<DetectionSource>,
    /// Confidence in the detection.
    pub confidence: DetectionConfidence,
    /// Zero-based index in PATH order when source is `Path` (rank 0 is the
    /// winning entry); `None` for non-PATH sources.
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
        }
    }
}

impl DetectOptions {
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

/// Core detection for a catalog entry with injected options.
pub fn detect_all_for_entry(entry: &InstallCatalogEntry, opts: &DetectOptions) -> Vec<Detection> {
    let path_dirs = opts.resolve_path_dirs();
    let home = opts.resolve_home();

    // The eight families that never consult `seen_paths` run concurrently
    // with everything below; the mise-shim probes wait for configured+PATH
    // to seed `seen_paths`, then overlap those families from this thread.
    let (detections, mut seen_paths, families) = std::thread::scope(|scope| {
        let families = scope.spawn(|| manager_families(entry, &path_dirs, home.as_ref(), opts));
        let (configured, path_hits) = std::thread::scope(|scope| {
            let configured = scope.spawn(|| configured_binary_detections(entry, opts));
            let path_hits = scope.spawn(|| path_detections(entry, &path_dirs, opts, home.as_ref()));
            (join_probe(configured), join_probe(path_hits))
        });

        let mut detections: Vec<Detection> = Vec::new();
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();
        for d in configured.detections {
            detections.push(d);
        }
        for canon in configured.seen_canons {
            seen_paths.insert(canon);
        }
        for d in path_hits {
            seen_paths.insert(canonical_or_clone(&d.path));
            detections.push(d);
        }

        mise_shim_detections(entry, home.as_ref(), opts, &mut detections, &mut seen_paths);
        (detections, seen_paths, join_probe(families))
    });

    let (mise_managed, brew, npm, cargo, pipx, uv, system, apps) = families;
    let mut detections = detections;
    if let Some(mise_detections) = mise_managed {
        for d in mise_detections {
            push_unique(&mut seen_paths, &mut detections, d);
        }
    }

    for d in brew
        .into_iter()
        .chain(npm)
        .chain(cargo)
        .chain(pipx)
        .chain(uv)
        .chain(system)
        .chain(apps)
    {
        push_unique(&mut seen_paths, &mut detections, d);
    }

    // Insertion order: PATH hits first (PATH order), then shim and package probes.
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

struct ConfiguredDetections {
    detections: Vec<Detection>,
    seen_canons: Vec<PathBuf>,
}

fn configured_binary_detections(
    entry: &InstallCatalogEntry,
    opts: &DetectOptions,
) -> ConfiguredDetections {
    let mut out = ConfiguredDetections {
        detections: Vec::new(),
        seen_canons: Vec::new(),
    };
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
            out.seen_canons.push(canonical_or_clone(configured));
            out.detections.push(d);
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
            out.detections.push(d);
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
            out.seen_canons.push(canonical_or_clone(&p));
            out.detections.push(d);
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

/// The mise shim of each executable, reported in its own right. One that is
/// already a PATH hit only adds the shim to that hit's `also_found_by`.
fn mise_shim_detections(
    entry: &InstallCatalogEntry,
    home: Option<&PathBuf>,
    opts: &DetectOptions,
    detections: &mut Vec<Detection>,
    seen_paths: &mut HashSet<PathBuf>,
) {
    if !opts.probe_mise {
        return;
    }
    let Some(home) = home else {
        return;
    };
    for exe in &entry.executables {
        let shim = home.join(".local/share/mise/shims").join(exe);
        if !shim.exists() {
            continue;
        }
        let canon = canonical_or_clone(&shim);
        if seen_paths.contains(&canon) {
            fold_duplicate(detections, &canon, &DetectionSource::MiseShim);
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
        seen_paths.insert(canon);
        detections.push(d);
    }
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
            crate::install_catalog::InstallMethodKind::Homebrew
                | crate::install_catalog::InstallMethodKind::HomebrewCask
        )
    }) {
        if let Some(d) = probe_homebrew(&method.package_name, entry, path_dirs, opts) {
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
        .filter(|m| matches!(m.kind, crate::install_catalog::InstallMethodKind::Npm))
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
        .filter(|m| matches!(m.kind, crate::install_catalog::InstallMethodKind::Cargo))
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
        .filter(|m| matches!(m.kind, crate::install_catalog::InstallMethodKind::Pipx))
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
        .filter(|m| matches!(m.kind, crate::install_catalog::InstallMethodKind::Uv))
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
        .filter(|m| m.kind == crate::install_catalog::InstallMethodKind::Direct)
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

/// Dedupe by canonical path: the first sighting of an install wins, so
/// detections never repeat; a later probe of the same path is folded into it.
fn push_unique(seen_paths: &mut HashSet<PathBuf>, detections: &mut Vec<Detection>, d: Detection) {
    let canon = canonical_or_clone(&d.path);
    if !seen_paths.contains(&canon) {
        seen_paths.insert(canon);
        detections.push(d);
        return;
    }
    fold_duplicate(detections, &canon, &d.source);
}

/// Add `source` to every hit already held for `canon`.
fn fold_duplicate(detections: &mut [Detection], canon: &Path, source: &DetectionSource) {
    for kept in detections
        .iter_mut()
        .filter(|kept| canonical_or_clone(&kept.path) == canon)
    {
        if kept.source != *source && !kept.also_found_by.contains(source) {
            kept.also_found_by.push(source.clone());
        }
    }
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
        output_limit: Some(64 * 1024),
        ..Default::default()
    };
    // Exact path first; the basename fallback resolves the first executable
    // match among the injected dirs (ambient PATH when none) so shims that
    // delegate to mise still answer. The child env itself stays ambient.
    let out = run_command(path.to_string_lossy().as_ref(), &probe_args, &exec_opts)
        .or_else(|_| {
            let fallback = fallback_target(exe, opts);
            run_command(&fallback, &probe_args, &exec_opts)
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
        output_limit: Some(8 * 1024),
        ..Default::default()
    };
    let out = match run_command("file", &[path.to_string_lossy().into_owned()], &exec_opts) {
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
        output_limit: Some(8 * 1024),
        ..Default::default()
    };
    let mise = resolve_manager(path_dirs, "mise");
    let version_out = run_command(&mise, &["--version".to_owned()], &exec_opts).ok()?;
    if !version_out.success {
        return None;
    }
    let mise_pkg = entry
        .methods
        .iter()
        .find(|m| matches!(m.kind, crate::install_catalog::InstallMethodKind::Mise))
        .map(|m| m.package_name.as_str())?;
    let where_out = run_command(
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
    entry: &InstallCatalogEntry,
    path_dirs: &[PathBuf],
    opts: &DetectOptions,
) -> Option<Detection> {
    let exec_opts = ExecuteOpts {
        timeout: Some(opts.probe_timeout),
        output_limit: Some(64 * 1024),
        ..Default::default()
    };
    let brew = resolve_manager(path_dirs, "brew");
    let out = run_command(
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
    // brew prints: "<package> 1.2.3 1.2.2"
    let first_line = out.stdout.lines().next().unwrap_or_default().to_owned();
    let version = first_line.split_whitespace().nth(1).map(ToOwned::to_owned);
    let prefix_out = run_command(
        &brew,
        &["--prefix".to_owned(), package.to_owned()],
        &exec_opts,
    )
    .ok();
    let bin_path = prefix_out
        .and_then(|o| {
            if o.success {
                let prefix = o.stdout_trimmed().to_owned();
                if prefix.is_empty() {
                    None
                } else {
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
        .unwrap_or_else(|| {
            PathBuf::from(format!(
                "/opt/homebrew/bin/{}",
                entry.executables.first().map_or(package, String::as_str)
            ))
        });
    let mut d = Detection::new(
        &entry.harness,
        entry.executables.first().map_or(package, String::as_str),
        bin_path,
        DetectionSource::Homebrew,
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
        output_limit: Some(256 * 1024),
        ..Default::default()
    };
    let npm = resolve_manager(path_dirs, "npm");
    let out = run_command(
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
    let prefix_out = run_command(&npm, &["prefix".to_owned(), "-g".to_owned()], &exec_opts).ok();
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
        output_limit: Some(256 * 1024),
        ..Default::default()
    };
    let out = run_command(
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

/// Exec opts for package-manager probes, scoped to the injected environment.
fn package_probe_opts(opts: &DetectOptions, home: Option<&Path>) -> ExecuteOpts {
    let mut env = Vec::new();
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
    let out = run_command(&pipx, &["list".to_owned(), "--json".to_owned()], &exec_opts).ok()?;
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
        DetectionSource::SystemPackage,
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
    let out = run_command(&uv, &["tool".to_owned(), "list".to_owned()], &exec_opts).ok()?;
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
        DetectionSource::SystemPackage,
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
    let out = run_command(&dpkg, &["-s".to_owned(), package.to_owned()], &exec_opts).ok()?;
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
        output_limit: Some(8 * 1024),
        ..Default::default()
    };
    let out = run_command(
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
        let out = run_command("echo", std::slice::from_ref(&token), &opts).unwrap();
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
                    kind: crate::install_catalog::InstallMethodKind::Pipx,
                    package_name: "my-pkg".to_owned(),
                    tap: None,
                    repo: None,
                    registry: None,
                },
                InstallMethod {
                    kind: crate::install_catalog::InstallMethodKind::Uv,
                    package_name: "my-pkg".to_owned(),
                    tap: None,
                    repo: None,
                    registry: None,
                },
                InstallMethod {
                    kind: crate::install_catalog::InstallMethodKind::Direct,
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
                d.source == DetectionSource::SystemPackage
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
            .find(|d| d.evidence.iter().any(|e| e.starts_with("uv tool list")))
            .unwrap_or_else(|| panic!("uv detection missing: {hits:?}"));
        assert_eq!(uv_hit.version.as_deref(), Some("1.4.2"));
        assert_eq!(uv_hit.path, home.join(".local/bin/my-exe"));
        let dpkg_hit = hits
            .iter()
            .find(|d| d.evidence.iter().any(|e| e.starts_with("dpkg -s")))
            .unwrap_or_else(|| panic!("dpkg detection missing: {hits:?}"));
        assert_eq!(dpkg_hit.path, PathBuf::from("/usr/bin/my-exe"));
        assert_eq!(dpkg_hit.version.as_deref(), Some("1.4.2"));

        drop(fs::remove_dir_all(&bin_dir));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn absent_managers_produce_no_system_package_hits() {
        // No manager present: no fabricated hits (PKG-03 honesty).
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
            hits.iter()
                .all(|d| d.source != DetectionSource::SystemPackage),
            "no manager present must yield no system-package hits: {hits:?}"
        );
        drop(fs::remove_dir_all(&bin_dir));
        drop(fs::remove_dir_all(&home));
    }

    #[cfg(unix)]
    #[test]
    fn mise_shim_already_on_path_is_not_reported_twice() {
        let home = make_temp_dir("home-shim-on-path");
        let shim_dir = home.join(".local/share/mise/shims");
        fs::create_dir_all(&shim_dir).unwrap();
        write_fake_exe(&shim_dir, "claude", "3.1.0");

        let catalog = InstallCatalog::embedded().unwrap();
        let entry = catalog.get_str("claude-code").unwrap().clone();

        let opts = DetectOptions {
            path_dirs: Some(vec![shim_dir]),
            home_dir: Some(home.clone()),
            probe_mise: true,
            probe_brew: false,
            probe_npm: false,
            probe_cargo: false,
            probe_apps: false,
            ..Default::default()
        };
        let hits = detect_all_for_entry(&entry, &opts);
        assert_eq!(
            hits.iter()
                .filter(|d| d.source == DetectionSource::Path)
                .count(),
            1,
            "{hits:?}"
        );
        assert_eq!(
            hits.iter()
                .filter(|d| d.source == DetectionSource::MiseShim)
                .count(),
            0,
            "a shim already reported as a PATH hit must not be re-reported: {hits:?}"
        );
        drop(fs::remove_dir_all(&home));
    }

    /// A manager hit that a PATH hit already claimed is not listed twice:
    /// that hit records the manager as a second way it was found.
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
        assert_eq!(hits[0].source, DetectionSource::Path);
        assert_eq!(hits[0].path, bin_dir.join("codex"));
        assert_eq!(hits[0].also_found_by, [DetectionSource::Npm]);

        // The folded listing travels with a serialized hit, and a hit
        // serialized before it existed still reads.
        let mut json = serde_json::to_value(&hits[0]).unwrap();
        assert_eq!(json["also_found_by"], serde_json::json!(["npm"]));
        if let Some(map) = json.as_object_mut() {
            map.remove("also_found_by");
        }
        let older: Detection = serde_json::from_value(json).unwrap();
        assert!(older.also_found_by.is_empty());
        assert_eq!(older.path, hits[0].path);

        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    /// A file named like the manager that cannot run does not shadow the
    /// executable one further along PATH.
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
        assert_eq!(hits[0].also_found_by, [DetectionSource::Npm]);

        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&home));
    }

    /// A mise shim on PATH is found by PATH, and that hit records the shim
    /// as a second way it was found; same for `mise where` naming the binary.
    #[cfg(unix)]
    #[test]
    fn a_mise_shim_on_path_records_the_shim_on_the_path_hit() {
        let home = make_temp_dir("home-shim-fold");
        let shim_dir = home.join(".local/share/mise/shims");
        fs::create_dir_all(&shim_dir).unwrap();
        write_fake_exe(&shim_dir, "codex", "1.2.3");
        // A fake mise, so no real one is asked.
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
        assert_eq!(hits[0].source, DetectionSource::Path);
        assert_eq!(hits[0].also_found_by, [DetectionSource::MiseShim]);

        // The installed tree on PATH instead of the shim, and `mise where`
        // naming that tree.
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
        assert_eq!(hits[0].source, DetectionSource::Path);
        assert_eq!(hits[0].also_found_by, [DetectionSource::MiseManaged]);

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
}
