//! Install planning: validates and previews harness installs (PKG-04).
//! External/Direct methods carry `external_install` and refuse execution; no installer is fabricated.

#![expect(
    clippy::excessive_nesting,
    reason = "intentional deep validation branching"
)]
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::HarnessId;
use crate::install_catalog::{
    CommandTokens, InstallCatalog, InstallCatalogEntry, InstallMethod, InstallMethodKind,
};
use crate::process::{ExecuteOpts, extract_version, run_command};

/// Request to plan an installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallRequest {
    /// Harness to install.
    pub harness: HarnessId,
    /// Optional requested version (semver or channel like `latest`, `stable`).
    pub version: Option<String>,
    /// Optional channel (e.g., `stable`, `beta`, `nightly`); the planner
    /// prefers `version` when both are present.
    pub channel: Option<String>,
    /// Desired install method. Must be one of the catalog's supported methods
    /// for the harness.
    pub method: InstallMethodKind,
    /// Destination directory. `None` uses the method's default (mise data
    /// dir, homebrew prefix, npm global prefix).
    pub destination: Option<PathBuf>,
}

impl InstallRequest {
    /// Create a new request.
    pub fn new(harness: HarnessId, method: InstallMethodKind) -> Self {
        Self {
            harness,
            version: None,
            channel: None,
            method,
            destination: None,
        }
    }

    /// Set version.
    #[must_use]
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Set channel.
    #[must_use]
    pub fn with_channel(mut self, channel: impl Into<String>) -> Self {
        self.channel = Some(channel.into());
        self
    }

    /// Set destination.
    #[must_use]
    pub fn with_destination(mut self, dest: impl Into<PathBuf>) -> Self {
        self.destination = Some(dest.into());
        self
    }
}

/// Outcome of a real per-method version availability probe (PKG-04).
/// `Unavailable` always carries a reason; availability is never silently true.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum VersionAvailability {
    /// The package manager answered and covers the request.
    Available {
        /// Version the registry reported, when parseable.
        resolved: Option<String>,
    },
    /// The probe could not confirm availability; the reason is typed context.
    Unavailable {
        /// Why availability is unconfirmed (offline, timeout, manager
        /// missing, registry says no).
        reason: String,
    },
}

impl VersionAvailability {
    /// Whether the probe confirmed availability.
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }
}

use VersionAvailability::Available;

impl std::fmt::Display for VersionAvailability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Available { resolved: Some(v) } => write!(f, "available ({v})"),
            Self::Available { resolved: None } => f.write_str("available"),
            Self::Unavailable { reason } => write!(f, "unavailable ({reason})"),
        }
    }
}

/// Injectable version-availability probe (PKG-04): production runs the real
/// registry query through the bounded process module; tests inject a fake.
pub trait VersionProbe {
    /// Check whether `package` (installed via `method`) can satisfy
    /// `requested` (version or channel, `None` for latest).
    fn check_availability(
        &self,
        method: &InstallMethodKind,
        package: &str,
        requested: Option<&str>,
    ) -> VersionAvailability;
}

/// Real per-method availability probe (PKG-04): `npm view`, `brew info`,
/// `cargo search`, `mise ls-remote`, `pip index versions`; every failure is typed `Unavailable`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemVersionProbe;

const AVAILABILITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

impl VersionProbe for SystemVersionProbe {
    #[expect(
        clippy::too_many_lines,
        reason = "one bounded probe arm per install method keeps the dispatch explicit"
    )]
    fn check_availability(
        &self,
        method: &InstallMethodKind,
        package: &str,
        requested: Option<&str>,
    ) -> VersionAvailability {
        let opts = ExecuteOpts {
            timeout: Some(AVAILABILITY_TIMEOUT),
            output_limit: Some(256 * 1024),
            clear_env: false,
            ..Default::default()
        };
        let unavailable = |reason: String| VersionAvailability::Unavailable { reason };
        match method {
            InstallMethodKind::Npm => {
                let spec = match requested {
                    Some(r) if !crate::install_execute::is_channel(r) => format!("{package}@{r}"),
                    _ => package.to_owned(),
                };
                let (executable, args) = crate::install_execute::availability_argv(method, &spec);
                let out = match run_command(executable, &args, &opts) {
                    Ok(out) => out,
                    Err(e) => return unavailable(format!("npm probe failed: {e}")),
                };
                if !out.success {
                    return unavailable(format!(
                        "npm view reported no such package/version: {}",
                        first_line(&out.stderr)
                    ));
                }
                let trimmed = out.stdout.trim().trim_matches('"').trim();
                if trimmed.is_empty() {
                    return unavailable("npm view returned an empty version".to_owned());
                }
                let resolved = extract_version(trimmed).unwrap_or_else(|| trimmed.to_owned());
                Available {
                    resolved: Some(resolved),
                }
            }
            InstallMethodKind::Homebrew | InstallMethodKind::HomebrewCask => {
                let (executable, args) = crate::install_execute::availability_argv(method, package);
                let out = match run_command(executable, &args, &opts) {
                    Ok(out) => out,
                    Err(e) => return unavailable(format!("brew probe failed: {e}")),
                };
                if !out.success {
                    return unavailable(format!(
                        "brew info reported no such formula/cask: {}",
                        first_line(&out.stderr)
                    ));
                }
                Available {
                    resolved: extract_version(&out.stdout),
                }
            }
            InstallMethodKind::Cargo => {
                let (executable, args) = crate::install_execute::availability_argv(method, package);
                let out = match run_command(executable, &args, &opts) {
                    Ok(out) => out,
                    Err(e) => return unavailable(format!("cargo probe failed: {e}")),
                };
                if !out.success {
                    return unavailable(format!(
                        "cargo search failed: {}",
                        first_line(&out.stderr)
                    ));
                }
                if !out.stdout.contains(package) {
                    return unavailable(format!("cargo search results do not include `{package}`"));
                }
                Available {
                    resolved: extract_version(&out.stdout),
                }
            }
            InstallMethodKind::Mise => {
                let (executable, args) = crate::install_execute::availability_argv(method, package);
                let out = match run_command(executable, &args, &opts) {
                    Ok(out) => out,
                    Err(e) => return unavailable(format!("mise probe failed: {e}")),
                };
                if !out.success {
                    return unavailable(format!(
                        "mise ls-remote failed: {}",
                        first_line(&out.stderr)
                    ));
                }
                let last = out
                    .stdout
                    .lines()
                    .map(str::trim)
                    .rfind(|l| !l.is_empty())
                    .map(ToOwned::to_owned);
                if last.is_none() {
                    return unavailable("mise ls-remote returned no versions".to_owned());
                }
                Available {
                    resolved: last.and_then(|l| extract_version(&l)),
                }
            }
            InstallMethodKind::Pipx | InstallMethodKind::Uv => {
                let (executable, args) = crate::install_execute::availability_argv(method, package);
                let out = match run_command(executable, &args, &opts) {
                    Ok(out) => out,
                    Err(e) => return unavailable(format!("pip probe failed: {e}")),
                };
                if !out.success {
                    return unavailable(format!(
                        "pip index reported no such package: {}",
                        first_line(&out.stderr)
                    ));
                }
                if !out.stdout.to_ascii_lowercase().contains(package) {
                    return unavailable(format!("pip index results do not include `{package}`"));
                }
                Available {
                    resolved: extract_version(&out.stdout),
                }
            }
            InstallMethodKind::Direct | InstallMethodKind::External => {
                unavailable("external/direct installs have no registry probe (PKG-10)".to_owned())
            }
        }
        .pipe_match_requested(requested)
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(120)
        .collect()
}

impl VersionAvailability {
    fn pipe_match_requested(self, requested: Option<&str>) -> Self {
        let Some(requested) = requested else {
            return self;
        };
        if crate::install_execute::is_channel(requested) {
            return self;
        }
        let Available { resolved } = &self else {
            return self;
        };
        let Some(resolved) = resolved else {
            return self;
        };
        let want = requested.strip_prefix('v').unwrap_or(requested);
        let have = resolved.strip_prefix('v').unwrap_or(resolved);
        if have.starts_with(want) || want.starts_with(have) {
            self
        } else {
            VersionAvailability::Unavailable {
                reason: format!(
                    "registry reports `{resolved}`, which does not cover requested `{requested}`"
                ),
            }
        }
    }
}

/// PKG-10: a plan whose method has no safe non-interactive install command;
/// execution refuses with [`CoreError::ExternalInstallRequired`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalInstall {
    /// Documentation/install URL the user should open.
    pub docs: String,
    /// Why no non-interactive command exists for this method.
    pub reason: String,
}

/// Whether a plan is still the preview a planner built or was confirmed after
/// the user saw it. Every executor refuses a preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlanState {
    /// Built for display.
    #[default]
    Preview,
    /// Accepted after display.
    Confirmed,
}

/// Preview of a planned install; no mutation has occurred. Display it to the
/// user, then [`confirm`](Self::confirm) it: an executor refuses it until then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallPlan {
    /// Harness being installed.
    pub harness: String,
    /// Selected method kind.
    pub method: InstallMethodKind,
    /// Resolved official package name for the method (from catalog).
    pub package_name: String,
    /// Requested version or channel, if any.
    pub version: Option<String>,
    /// Channel, if any.
    pub channel: Option<String>,
    /// Platform the plan was validated for.
    pub platform_os: String,
    /// Architecture the plan was validated for.
    pub platform_arch: String,
    /// Exact command tokens that would be executed (executable + argv, no shell).
    pub command_preview: CommandTokens,
    /// Whether the install requires network access.
    pub requires_network: bool,
    /// Whether the install requires admin/elevated privileges.
    pub requires_admin: bool,
    /// Known conflicts (harness ids) that may be affected.
    pub conflicts: Vec<String>,
    /// Filesystem path where the executable is expected after a successful install.
    pub expected_executable: PathBuf,
    /// Documentation URL for the harness install.
    pub docs: String,
    /// Typed version-availability outcome from the per-method probe (PKG-04).
    pub version_availability: VersionAvailability,
    /// PKG-10 external-install state: `Some` when the method has no safe
    /// non-interactive install command (External/Direct).
    pub external_install: Option<ExternalInstall>,
    /// Whether the destination is writable (true if no destination or check passed).
    pub destination_writable: bool,
    /// Moved to `Confirmed` by [`confirm`](Self::confirm) alone. It travels
    /// in no serialized plan, so a plan read back from data must be confirmed
    /// again before an executor runs it.
    #[serde(skip)]
    pub state: PlanState,
}

impl InstallPlan {
    /// Mark the plan as accepted after its preview was shown to the user.
    #[must_use]
    pub fn confirm(mut self) -> Self {
        self.state = PlanState::Confirmed;
        self
    }

    /// Return the command preview as a display string.
    pub fn command_display(&self) -> String {
        self.command_preview.display()
    }

    /// Whether the version probe confirmed availability (PKG-04).
    pub fn version_available(&self) -> bool {
        self.version_availability.is_available()
    }
}

/// Current platform OS string (`linux`, `macos`, `windows`).
pub fn current_os() -> String {
    if cfg!(target_os = "linux") {
        "linux".to_owned()
    } else if cfg!(target_os = "macos") {
        "macos".to_owned()
    } else if cfg!(target_os = "windows") {
        "windows".to_owned()
    } else {
        "linux".to_owned()
    }
}

/// Current platform arch string (`x86_64`, `aarch64`, `any`).
pub fn current_arch() -> String {
    if cfg!(target_arch = "x86_64") {
        "x86_64".to_owned()
    } else if cfg!(target_arch = "aarch64") {
        "aarch64".to_owned()
    } else {
        "any".to_owned()
    }
}

/// Plan an install against the embedded catalog and host platform; failure
/// is a `CoreError` naming the first validation failure.
pub fn plan_install(request: &InstallRequest) -> Result<InstallPlan, CoreError> {
    plan_install_with_probe(request, &SystemVersionProbe)
}

/// Plan an install with an injected availability probe (tests).
pub fn plan_install_with_probe(
    request: &InstallRequest,
    probe: &dyn VersionProbe,
) -> Result<InstallPlan, CoreError> {
    let catalog = InstallCatalog::embedded()?;
    let entry = catalog
        .get(&request.harness)
        .ok_or_else(|| CoreError::Validation {
            field: "harness".to_owned(),
            reason: format!("harness `{}` not found in install catalog", request.harness),
        })?;
    plan_install_for_entry_with_probe(request, entry, &current_os(), &current_arch(), probe)
}

/// Plan an install for a specific catalog entry and platform, using the real
/// [`SystemVersionProbe`] for availability.
pub fn plan_install_for_entry(
    request: &InstallRequest,
    entry: &InstallCatalogEntry,
    platform_os: &str,
    platform_arch: &str,
) -> Result<InstallPlan, CoreError> {
    plan_install_for_entry_with_probe(
        request,
        entry,
        platform_os,
        platform_arch,
        &SystemVersionProbe,
    )
}

/// Plan an install for a specific catalog entry, platform, and injected
/// availability probe (PKG-04).
pub fn plan_install_for_entry_with_probe(
    request: &InstallRequest,
    entry: &InstallCatalogEntry,
    platform_os: &str,
    platform_arch: &str,
    probe: &dyn VersionProbe,
) -> Result<InstallPlan, CoreError> {
    if !entry.supports_platform(platform_os, platform_arch) {
        return Err(CoreError::UnsupportedHarness {
            harness: entry.harness.clone(),
            reason: format!(
                "platform {platform_os}-{platform_arch} not supported for `{}`; supported os={:?} arch={:?}",
                entry.harness, entry.constraints.os, entry.constraints.arch
            ),
        });
    }

    // Package identity comes from the catalog; callers cannot override it.
    let method = entry
        .methods
        .iter()
        .find(|m| m.kind == request.method)
        .ok_or_else(|| CoreError::Validation {
            field: "method".to_owned(),
            reason: format!(
                "install method `{}` not supported for `{}`; supported: {:?}",
                request.method,
                entry.harness,
                entry
                    .methods
                    .iter()
                    .map(|m| m.kind.to_string())
                    .collect::<Vec<_>>()
            ),
        })?;
    let package_name = method.package_name.clone();

    validate_version_shape(request.version.as_deref(), request.channel.as_deref())?;
    let requested_version = request.version.as_deref().or(request.channel.as_deref());
    let version_availability =
        probe.check_availability(&request.method, &package_name, requested_version);

    let destination_writable = check_destination_writable(request.destination.as_deref())?;
    if !destination_writable {
        return Err(CoreError::Validation {
            field: "destination".to_owned(),
            reason: format!(
                "destination `{}` is not writable or does not exist",
                request
                    .destination
                    .as_ref()
                    .map_or_else(|| "<default>".to_owned(), |p| p.display().to_string())
            ),
        });
    }

    // Every non-External catalog method reaches a registry over the network.
    let requires_network = true;
    let requires_admin = entry.requires_admin;
    let conflicts = entry.conflicts.clone();
    let expected_executable =
        derive_expected_executable(entry, method, request.destination.as_deref());

    let external_install = match request.method {
        InstallMethodKind::External => Some(ExternalInstall {
            docs: entry.docs.clone(),
            reason: "external install: no safe non-interactive command exists; open the \
                     documented install path"
                .to_owned(),
        }),
        InstallMethodKind::Direct => Some(ExternalInstall {
            docs: entry.docs.clone(),
            reason: "direct install: no verified installer adapter; user-driven install \
                     per docs"
                .to_owned(),
        }),
        _ => None,
    };

    let command_preview = plan_command_preview(
        entry,
        method,
        request,
        requested_version,
        platform_os,
        platform_arch,
    )?;
    command_preview.validate()?;

    Ok(InstallPlan {
        harness: entry.harness.clone(),
        method: request.method.clone(),
        package_name,
        version: request.version.clone(),
        channel: request.channel.clone(),
        platform_os: platform_os.to_owned(),
        platform_arch: platform_arch.to_owned(),
        command_preview,
        requires_network,
        requires_admin,
        conflicts,
        expected_executable,
        docs: entry.docs.clone(),
        version_availability,
        external_install,
        destination_writable,
        state: PlanState::Preview,
    })
}

fn validate_version_shape(version: Option<&str>, channel: Option<&str>) -> Result<(), CoreError> {
    let check = |field: &str, value: &str| -> Result<(), CoreError> {
        if value.contains('\0') {
            return Err(CoreError::Validation {
                field: field.to_owned(),
                reason: "must not contain NUL".to_owned(),
            });
        }
        if value.contains('|')
            || value.contains(';')
            || value.contains("&&")
            || value.contains("||")
            || value.contains('`')
            || value.contains("$(")
        {
            return Err(CoreError::Validation {
                field: field.to_owned(),
                reason: "must not contain shell metacharacters".to_owned(),
            });
        }
        if value.contains('/') || value.contains('\\') || value.contains("..") {
            return Err(CoreError::Validation {
                field: field.to_owned(),
                reason: "must not contain path separators or traversal".to_owned(),
            });
        }
        if value.is_empty() {
            return Err(CoreError::Validation {
                field: field.to_owned(),
                reason: format!("{field} must not be empty"),
            });
        }
        Ok(())
    };
    if let Some(v) = version {
        check("version", v)?;
    }
    if let Some(c) = channel {
        check("channel", c)?;
    }
    Ok(())
}

fn check_destination_writable(dest: Option<&Path>) -> Result<bool, CoreError> {
    let Some(path) = dest else {
        return Ok(true);
    };
    let s = path.to_string_lossy();
    if s.contains('\0') {
        return Err(CoreError::InvalidPath {
            kind: "destination".to_owned(),
            value: s.into_owned(),
            reason: "must not contain NUL".to_owned(),
        });
    }
    // A destination other users can write to lets one of them plant the
    // binary that then runs as this user.
    let writable = |dir: &Path, meta: &std::fs::Metadata| -> Result<bool, CoreError> {
        superai_config::permissions::check_dir_not_world_writable(dir)
            .map_err(CoreError::Config)?;
        Ok(dir_is_writable(dir, meta))
    };
    match std::fs::metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(CoreError::Validation {
                    field: "destination".to_owned(),
                    reason: format!(
                        "destination `{}` exists but is not a directory",
                        path.display()
                    ),
                });
            }
            writable(path, &meta)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if parent.as_os_str().is_empty() {
                    return Ok(false);
                }
                match std::fs::metadata(parent) {
                    Ok(meta) => {
                        if !meta.is_dir() {
                            return Ok(false);
                        }
                        writable(parent, &meta)
                    }
                    Err(_) => Ok(false),
                }
            } else {
                Ok(false)
            }
        }
        Err(e) => Err(CoreError::Validation {
            field: "destination".to_owned(),
            reason: format!("failed to check destination `{}`: {e}", path.display()),
        }),
    }
}

#[cfg(unix)]
fn dir_is_writable(_dir: &Path, meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode();
    mode & 0o200 != 0 || mode & 0o020 != 0 || mode & 0o002 != 0
}

#[cfg(not(unix))]
fn dir_is_writable(dir: &Path, _meta: &std::fs::Metadata) -> bool {
    let probe = dir.join(format!(
        ".superai-write-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    // create_new refuses an existing name, so the probe never truncates
    // a foreign file.
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    match created {
        Ok(handle) => {
            drop(handle);
            std::fs::remove_file(&probe).is_ok()
        }
        Err(_) => false,
    }
}

fn derive_expected_executable(
    entry: &InstallCatalogEntry,
    method: &InstallMethod,
    destination: Option<&Path>,
) -> PathBuf {
    let exe = entry.executables.first().map_or("unknown", String::as_str);
    if let Some(dest) = destination {
        return dest.join(exe);
    }
    match method.kind {
        InstallMethodKind::Mise => {
            let home = std::env::var_os("HOME").map_or_else(std::env::temp_dir, PathBuf::from);
            home.join(".local/share/mise/shims").join(exe)
        }
        InstallMethodKind::Homebrew => PathBuf::from(format!("/opt/homebrew/bin/{exe}")),
        InstallMethodKind::Npm
        | InstallMethodKind::Direct
        | InstallMethodKind::External
        | InstallMethodKind::HomebrewCask => PathBuf::from(format!("/usr/local/bin/{exe}")),
        InstallMethodKind::Cargo => {
            let home = std::env::var_os("HOME").map_or_else(std::env::temp_dir, PathBuf::from);
            home.join(".cargo/bin").join(exe)
        }
        InstallMethodKind::Pipx | InstallMethodKind::Uv => {
            let home = std::env::var_os("HOME").map_or_else(std::env::temp_dir, PathBuf::from);
            home.join(".local/bin").join(exe)
        }
    }
}

/// Preview argv per method: the six package-manager kinds come from toride's
/// planner; mise keeps its native arm; External/Direct carry open-docs tokens
/// for a state that only ever refuses typed at execution.
fn plan_command_preview(
    entry: &InstallCatalogEntry,
    method: &InstallMethod,
    request: &InstallRequest,
    requested_version: Option<&str>,
    platform_os: &str,
    platform_arch: &str,
) -> Result<CommandTokens, CoreError> {
    match request.method {
        InstallMethodKind::External | InstallMethodKind::Direct => Ok(CommandTokens {
            executable: "open".to_owned(),
            args: vec![entry.docs.clone()],
        }),
        InstallMethodKind::Mise => Ok(CommandTokens {
            executable: "mise".to_owned(),
            args: mise_use_args(method, request),
        }),
        _ => crate::toride_bridge::preview_install(
            entry,
            &request.method,
            crate::toride_bridge::routed_install_version(requested_version),
            crate::toride_bridge::HostPlatform {
                os: platform_os,
                arch: platform_arch,
            },
        ),
    }
}

fn mise_use_args(method: &InstallMethod, request: &InstallRequest) -> Vec<String> {
    let ver = request.version.as_ref().or(request.channel.as_ref());
    let pkg = ver.map_or_else(
        || method.package_name.clone(),
        |v| format!("{}@{v}", method.package_name),
    );
    let mut args = vec!["use".to_owned(), "-g".to_owned(), pkg];
    if let Some(dest) = request.destination.as_ref() {
        args.push("--prefix".to_owned());
        args.push(dest.display().to_string());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install_catalog::{DetectHints, PlatformConstraints};
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// Deterministic availability probe for tests (PKG-04).
    #[derive(Debug, Clone)]
    struct FakeProbe {
        answer: VersionAvailability,
    }

    impl VersionProbe for FakeProbe {
        fn check_availability(
            &self,
            method: &InstallMethodKind,
            _package: &str,
            _requested: Option<&str>,
        ) -> VersionAvailability {
            // Mirror the system probe's honesty: external/direct methods have
            // no registry probe.
            if matches!(
                method,
                InstallMethodKind::Direct | InstallMethodKind::External
            ) {
                return VersionAvailability::Unavailable {
                    reason: "external/direct installs have no registry probe (PKG-10)".to_owned(),
                };
            }
            self.answer.clone()
        }
    }

    fn available_probe() -> FakeProbe {
        FakeProbe {
            answer: Available {
                resolved: Some("1.2.3".to_owned()),
            },
        }
    }

    fn plan(
        request: &InstallRequest,
        entry: &InstallCatalogEntry,
        probe: &dyn VersionProbe,
    ) -> Result<InstallPlan, CoreError> {
        plan_install_for_entry_with_probe(request, entry, "linux", "x86_64", probe)
    }

    fn minimal_entry(harness: &str, os: &[&str], arch: &[&str]) -> InstallCatalogEntry {
        InstallCatalogEntry {
            harness: harness.to_owned(),
            executables: vec!["my-exe".to_owned()],
            bundle_ids: Vec::new(),
            apps: Vec::new(),
            methods: vec![
                InstallMethod {
                    kind: InstallMethodKind::Npm,
                    package_name: "@org/my-exe".to_owned(),
                    tap: None,
                    repo: None,
                    registry: Some("https://registry.npmjs.org".to_owned()),
                },
                InstallMethod {
                    kind: InstallMethodKind::Mise,
                    package_name: "my-exe".to_owned(),
                    tap: None,
                    repo: None,
                    registry: None,
                },
            ],
            version_source: "my-exe --version".to_owned(),
            constraints: PlatformConstraints {
                os: os.iter().map(|s| (*s).to_owned()).collect(),
                arch: arch.iter().map(|s| (*s).to_owned()).collect(),
            },
            detect: DetectHints {
                commands: vec![CommandTokens {
                    executable: "my-exe".to_owned(),
                    args: vec!["--version".to_owned()],
                }],
                paths: vec!["/usr/local/bin/my-exe".to_owned()],
            },
            self_update: None,
            requires_admin: false,
            checksum: None,
            conflicts: vec!["other-harness".to_owned()],
            docs: "https://example.com".to_owned(),
            last_verified: "2026-08-26".to_owned(),
        }
    }

    /// Rejection is per-OS and per-arch via `PlatformConstraints::supports`
    /// with the `any` wildcard.
    #[test]
    fn plan_rejects_unsupported_platform() {
        let entry = minimal_entry("test-harness", &["linux"], &["x86_64"]);
        let harness = HarnessId::new("test-harness").unwrap();
        let req = InstallRequest::new(harness, InstallMethodKind::Npm);
        let err = plan_install_for_entry(&req, &entry, "windows", "aarch64").unwrap_err();
        assert!(
            format!("{err}").contains("not supported") || format!("{err}").contains("platform")
        );
        let err2 = plan_install_for_entry(&req, &entry, "macos", "x86_64").unwrap_err();
        assert!(format!("{err2}").contains("not supported"));
        let ok = plan(&req, &entry, &available_probe()).unwrap();
        assert_eq!(ok.platform_os, "linux");
    }

    #[test]
    fn plan_rejects_unknown_method() {
        let entry = minimal_entry("test-harness", &["linux", "macos"], &["x86_64", "aarch64"]);
        let harness = HarnessId::new("test-harness").unwrap();
        let req = InstallRequest::new(harness, InstallMethodKind::Cargo);
        let err = plan_install_for_entry(&req, &entry, "linux", "x86_64").unwrap_err();
        assert!(format!("{err}").contains("not supported") || format!("{err}").contains("method"));
    }

    #[test]
    fn plan_validates_version_has_no_shell_metachars() {
        let entry = minimal_entry("test-harness", &["linux"], &["x86_64", "any"]);
        let harness = HarnessId::new("test-harness").unwrap();
        let req = InstallRequest::new(harness.clone(), InstallMethodKind::Npm)
            .with_version("1.0.0; rm -rf /");
        let err = plan_install_for_entry(&req, &entry, "linux", "x86_64").unwrap_err();
        assert!(format!("{err}").contains("shell") || format!("{err}").contains("metachar"));
        let bad2 = InstallRequest::new(harness, InstallMethodKind::Npm).with_version("1.0.0 | sh");
        plan_install_for_entry(&bad2, &entry, "linux", "x86_64").unwrap_err();
    }

    #[test]
    fn plan_accepts_semver_and_channel() {
        let entry = minimal_entry("test-harness", &["any"], &["any"]);
        entry.validate().unwrap();
        let harness = HarnessId::new("test-harness").unwrap();
        for ver in ["1.2.3", "v2.0.0-beta.1", "latest", "stable", "1.0"] {
            let req =
                InstallRequest::new(harness.clone(), InstallMethodKind::Npm).with_version(ver);
            let plan = plan(&req, &entry, &available_probe()).unwrap();
            assert!(plan.version_available());
            assert_eq!(plan.version.as_deref(), Some(ver));
        }
    }

    /// Writability is proven through POSIX permission bits (0o500 read-only
    /// directory), so this runs on unix only.
    #[cfg(unix)]
    #[test]
    fn plan_checks_writable_destination() {
        let tmp = crate::test_util::temp_dir_unique("plan");
        drop(fs::remove_dir_all(&tmp));
        fs::create_dir_all(&tmp).unwrap();
        let entry = minimal_entry("test-harness", &["any"], &["any"]);
        let harness = HarnessId::new("test-harness").unwrap();
        let probe = available_probe();
        let req =
            InstallRequest::new(harness.clone(), InstallMethodKind::Npm).with_destination(&tmp);
        let plan_result = plan(&req, &entry, &probe).unwrap();
        assert!(plan_result.destination_writable);
        assert_eq!(plan_result.expected_executable, tmp.join("my-exe"));

        // Non-writable destination (remove write bits)
        let ro_dir = crate::test_util::temp_dir_unique("plan");
        drop(fs::remove_dir_all(&ro_dir));
        fs::create_dir_all(&ro_dir).unwrap();
        let mut perms = fs::metadata(&ro_dir).unwrap().permissions();
        perms.set_mode(0o500);
        fs::set_permissions(&ro_dir, perms).unwrap();
        let dest = ro_dir.join("sub");
        let req2 = InstallRequest::new(harness, InstallMethodKind::Npm).with_destination(&dest);
        let err = plan(&req2, &entry, &probe).unwrap_err();
        assert!(format!("{err}").contains("not writable") || format!("{err}").contains("writable"));

        // Restore write bits so cleanup can remove the tree.
        let mut perms = fs::metadata(&ro_dir).unwrap().permissions();
        perms.set_mode(0o700);
        drop(fs::set_permissions(&ro_dir, perms));
        drop(fs::remove_dir_all(&tmp));
        drop(fs::remove_dir_all(&ro_dir));
    }

    /// A destination other users can write to is refused before anything is
    /// planned against it, by path and mode; a group-writable one passes.
    #[cfg(unix)]
    #[test]
    fn plan_refuses_a_world_writable_destination() {
        let tmp = crate::test_util::temp_dir_unique("plan-world-writable");
        drop(fs::remove_dir_all(&tmp));
        fs::create_dir_all(&tmp).unwrap();
        let entry = minimal_entry("test-harness", &["any"], &["any"]);
        let harness = HarnessId::new("test-harness").unwrap();
        let probe = available_probe();
        let dest = tmp.join("dest");
        fs::create_dir(&dest).unwrap();
        // macOS temp dirs sit behind a symlink.
        let dest = fs::canonicalize(&dest).unwrap();
        let request = |dest: &Path| {
            InstallRequest::new(harness.clone(), InstallMethodKind::Mise).with_destination(dest)
        };

        for mode in [0o777, 0o1777] {
            fs::set_permissions(&dest, fs::Permissions::from_mode(mode)).unwrap();
            let err = plan(&request(&dest), &entry, &probe).unwrap_err();
            assert!(
                matches!(
                    &err,
                    CoreError::Config(superai_config::ConfigError::WorldWritableDir {
                        path,
                        mode: found,
                    }) if *path == dest && *found == mode
                ),
                "{err:?}"
            );
        }
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(
            plan(&request(&dest), &entry, &probe)
                .unwrap()
                .destination_writable
        );
        drop(fs::remove_dir_all(&tmp));
    }

    #[test]
    fn plan_derives_expected_executable_and_conflicts() {
        let entry = minimal_entry("test-harness", &["any"], &["any"]);
        let harness = HarnessId::new("test-harness").unwrap();
        let req = InstallRequest::new(harness, InstallMethodKind::Mise);
        let plan_result = plan(&req, &entry, &available_probe()).unwrap();
        assert!(
            plan_result
                .expected_executable
                .to_string_lossy()
                .contains("mise/shims")
        );
        assert_eq!(plan_result.conflicts, vec!["other-harness"]);
        assert!(plan_result.requires_network);
        assert!(!plan_result.requires_admin);
        assert_eq!(plan_result.command_preview.executable, "mise");
        plan_result.command_preview.validate().unwrap();
        assert!(!plan_result.command_display().contains('|'));
        assert!(!plan_result.command_display().contains("&&"));
    }

    #[test]
    fn plan_preview_has_no_shell_concatenation() {
        let entry = minimal_entry("test-harness", &["linux"], &["x86_64"]);
        let harness = HarnessId::new("test-harness").unwrap();
        let req = InstallRequest::new(harness, InstallMethodKind::Npm).with_version("1.2.3");
        let plan_result = plan(&req, &entry, &available_probe()).unwrap();
        assert!(!plan_result.command_preview.executable.contains(' '));
        for arg in &plan_result.command_preview.args {
            assert!(!arg.contains("&&"));
            assert!(!arg.contains("||"));
            assert!(!arg.contains('|'));
            assert!(!arg.contains('`'));
        }
        assert_eq!(plan_result.command_preview.executable, "npm");
        assert!(
            plan_result
                .command_preview
                .args
                .contains(&"@org/my-exe@1.2.3".to_owned())
                || plan_result
                    .command_preview
                    .args
                    .iter()
                    .any(|a| a.contains("@org/my-exe"))
        );
    }

    /// Argv-diff pin across the six toride-routed kinds: the plan preview is
    /// exactly the argv toride's planner emits (toride-swap-decision.md:75).
    #[test]
    fn plan_preview_pins_toride_argv_for_every_routed_kind() {
        struct Case {
            kind: InstallMethodKind,
            package: &'static str,
            version: Option<&'static str>,
            os: &'static str,
            executable: &'static str,
            args: Vec<&'static str>,
        }
        let cases = [
            Case {
                kind: InstallMethodKind::Npm,
                package: "@org/pkg",
                version: Some("1.2.3"),
                os: "linux",
                executable: "npm",
                args: vec!["install", "-g", "@org/pkg@1.2.3"],
            },
            Case {
                kind: InstallMethodKind::Npm,
                package: "@org/pkg",
                version: None,
                os: "linux",
                executable: "npm",
                args: vec!["install", "-g", "@org/pkg"],
            },
            Case {
                kind: InstallMethodKind::Homebrew,
                package: "ripgrep",
                version: Some("14.1.0"),
                os: "linux",
                executable: "brew",
                args: vec!["install", "ripgrep@14.1.0"],
            },
            // Cask previews gain --cask: the plain `brew install name` shape
            // resolved the formula, not the cask.
            Case {
                kind: InstallMethodKind::HomebrewCask,
                package: "firefox",
                version: None,
                os: "macos",
                executable: "brew",
                args: vec!["install", "--cask", "firefox"],
            },
            Case {
                kind: InstallMethodKind::Cargo,
                package: "ripgrep",
                version: Some("14.1.0"),
                os: "linux",
                executable: "cargo",
                args: vec!["install", "--version", "14.1.0", "ripgrep"],
            },
            Case {
                kind: InstallMethodKind::Pipx,
                package: "black",
                version: None,
                os: "linux",
                executable: "pipx",
                args: vec!["install", "black"],
            },
            // uv pins with ==ver, not the @ver superai used to append.
            Case {
                kind: InstallMethodKind::Uv,
                package: "ruff",
                version: Some("0.6.0"),
                os: "linux",
                executable: "uv",
                args: vec!["tool", "install", "ruff==0.6.0"],
            },
        ];
        for case in cases {
            let entry = kind_entry("argv-harness", &case.kind, case.package);
            let harness = HarnessId::new("argv-harness").unwrap();
            let mut request = InstallRequest::new(harness, case.kind.clone());
            if let Some(v) = case.version {
                request = request.with_version(v);
            }
            let plan = plan_install_for_entry_with_probe(
                &request,
                &entry,
                case.os,
                "x86_64",
                &available_probe(),
            )
            .unwrap_or_else(|e| panic!("{:?} preview must plan: {e}", case.kind));
            assert_eq!(
                plan.command_preview.executable, case.executable,
                "{:?}",
                case.kind
            );
            assert_eq!(plan.command_preview.args, case.args, "{:?}", case.kind);
            plan.command_preview.validate().unwrap();
        }
    }

    /// pipx cannot express a version; the refusal is toride's own plan-time
    /// one, never a hand-built pkg@version pass-through.
    #[test]
    fn plan_refuses_versioned_pipx_at_plan_time() {
        let entry = kind_entry("pipx-harness", &InstallMethodKind::Pipx, "black");
        let harness = HarnessId::new("pipx-harness").unwrap();
        let req = InstallRequest::new(harness, InstallMethodKind::Pipx).with_version("0.1.0");
        let err =
            plan_install_for_entry_with_probe(&req, &entry, "linux", "x86_64", &available_probe())
                .unwrap_err();
        match err {
            CoreError::Validation { field, reason } => {
                assert_eq!(field, "version");
                assert!(
                    reason.contains("no version operand"),
                    "the toride refusal must be carried verbatim: {reason}"
                );
            }
            other => panic!("expected a typed validation refusal, got {other}"),
        }
    }

    /// Cask installs off macOS are a plan-time refusal.
    #[test]
    fn plan_refuses_cask_off_macos() {
        let entry = kind_entry("cask-harness", &InstallMethodKind::HomebrewCask, "firefox");
        let harness = HarnessId::new("cask-harness").unwrap();
        let req = InstallRequest::new(harness, InstallMethodKind::HomebrewCask);
        let err =
            plan_install_for_entry_with_probe(&req, &entry, "linux", "x86_64", &available_probe())
                .unwrap_err();
        assert!(matches!(err, CoreError::Validation { .. }), "{err}");
    }

    fn kind_entry(harness: &str, kind: &InstallMethodKind, package: &str) -> InstallCatalogEntry {
        InstallCatalogEntry {
            harness: harness.to_owned(),
            executables: vec!["tool".to_owned()],
            bundle_ids: Vec::new(),
            apps: Vec::new(),
            methods: vec![InstallMethod {
                kind: kind.clone(),
                package_name: package.to_owned(),
                tap: None,
                repo: None,
                registry: None,
            }],
            version_source: String::new(),
            constraints: PlatformConstraints::default(),
            detect: DetectHints::default(),
            self_update: None,
            requires_admin: false,
            checksum: None,
            conflicts: Vec::new(),
            docs: "https://example.com".to_owned(),
            last_verified: "2026-08-26".to_owned(),
        }
    }

    #[test]
    fn embedded_catalog_plan_succeeds_for_known_harness() {
        let harness = HarnessId::new("claude-code").unwrap();
        let req = InstallRequest::new(harness, InstallMethodKind::Npm);
        let plan_result = plan_install_with_probe(&req, &available_probe()).unwrap();
        assert_eq!(plan_result.harness, "claude-code");
        assert_eq!(plan_result.package_name, "@anthropic-ai/claude-code");
        assert!(
            plan_result
                .expected_executable
                .to_string_lossy()
                .contains("claude")
        );
    }

    #[test]
    fn plan_surfaces_typed_unavailable_with_reason_never_silent_true() {
        let entry = minimal_entry("test-harness", &["any"], &["any"]);
        let harness = HarnessId::new("test-harness").unwrap();
        let probe = FakeProbe {
            answer: VersionAvailability::Unavailable {
                reason: "npm probe failed: manager not installed".to_owned(),
            },
        };
        let req = InstallRequest::new(harness, InstallMethodKind::Npm).with_version("1.2.3");
        let plan_result = plan(&req, &entry, &probe).unwrap();
        assert!(!plan_result.version_available());
        match &plan_result.version_availability {
            VersionAvailability::Unavailable { reason } => {
                assert!(reason.contains("npm probe failed"), "{reason}");
            }
            Available { .. } => panic!("expected Unavailable"),
        }
    }

    #[test]
    fn availability_reconciles_requested_version_against_registry_answer() {
        let reconciled = Available {
            resolved: Some("2.0.0".to_owned()),
        }
        .pipe_match_requested(Some("1.2.3"));
        match reconciled {
            VersionAvailability::Unavailable { reason } => {
                assert!(
                    reason.contains("2.0.0") && reason.contains("1.2.3"),
                    "{reason}"
                );
            }
            Available { .. } => panic!("expected Unavailable"),
        }
        assert!(
            Available {
                resolved: Some("1.2.3".to_owned())
            }
            .pipe_match_requested(Some("1.2"))
            .is_available()
        );
        assert!(
            Available {
                resolved: Some("1.2.3".to_owned())
            }
            .pipe_match_requested(Some("latest"))
            .is_available()
        );
        // Channels never conflict with a resolved version.
        assert!(
            Available {
                resolved: Some("9.9.9".to_owned())
            }
            .pipe_match_requested(Some("stable"))
            .is_available()
        );
    }

    #[test]
    fn external_and_direct_methods_are_typed_external_installs_not_mise() {
        let entry = minimal_entry("test-harness", &["any"], &["any"]);
        let mut entry = entry;
        entry.methods.push(InstallMethod {
            kind: InstallMethodKind::Direct,
            package_name: "direct-pkg".to_owned(),
            tap: None,
            repo: None,
            registry: None,
        });
        entry.methods.push(InstallMethod {
            kind: InstallMethodKind::External,
            package_name: "external-pkg".to_owned(),
            tap: None,
            repo: None,
            registry: None,
        });
        let harness = HarnessId::new("test-harness").unwrap();
        for method in [InstallMethodKind::Direct, InstallMethodKind::External] {
            let req = InstallRequest::new(harness.clone(), method.clone());
            let plan_result = plan(&req, &entry, &available_probe()).unwrap();
            let ext = plan_result
                .external_install
                .as_ref()
                .unwrap_or_else(|| panic!("{method:?} plan must carry external_install"));
            assert_eq!(ext.docs, "https://example.com");
            assert!(!ext.reason.is_empty());
            assert_eq!(plan_result.command_preview.executable, "open");
            assert!(
                plan_result
                    .command_preview
                    .args
                    .iter()
                    .all(|a| !a.contains("mise")),
                "direct/external previews must never fabricate `mise install`: {}",
                plan_result.command_display()
            );
            assert!(!plan_result.version_available());
        }
        let req = InstallRequest::new(harness, InstallMethodKind::Npm);
        let plan_result = plan(&req, &entry, &available_probe()).unwrap();
        assert!(plan_result.external_install.is_none());
        assert!(plan_result.version_available());
    }

    /// The external/direct probe arm runs no subprocess; the default suite
    /// stays hermetic (no live registry round-trips).
    #[test]
    fn system_probe_answers_typed_unavailable_without_live_network() {
        let probe = SystemVersionProbe;
        for method in [InstallMethodKind::External, InstallMethodKind::Direct] {
            let out = probe.check_availability(&method, "some-pkg", None);
            match out {
                VersionAvailability::Unavailable { reason } => {
                    assert!(reason.contains("no registry probe"), "{method}: {reason}");
                }
                Available { .. } => panic!("{method} must never report availability"),
            }
        }
    }

    /// No planned argument for any embedded catalog entry on any supported
    /// platform enables install-time package scripts.
    #[test]
    fn embedded_catalog_plans_never_enable_install_scripts() {
        const SCRIPT_FLAGS: &[&str] = &["--trust", "--allow-build", "--allow-scripts"];
        let catalog = InstallCatalog::embedded().unwrap();
        let probe = available_probe();
        let mut planned_any = 0usize;
        for entry in &catalog.entries {
            let harness = HarnessId::new(&entry.harness).unwrap();
            for method in &entry.methods {
                for os in ["linux", "macos", "windows"] {
                    for arch in ["x86_64", "aarch64"] {
                        if !entry.supports_platform(os, arch) {
                            continue;
                        }
                        let req = InstallRequest::new(harness.clone(), method.kind.clone());
                        let Ok(plan) =
                            plan_install_for_entry_with_probe(&req, entry, os, arch, &probe)
                        else {
                            continue;
                        };
                        planned_any += 1;
                        for arg in &plan.command_preview.args {
                            for flag in SCRIPT_FLAGS {
                                assert!(
                                    arg != flag && !arg.starts_with(&format!("{flag}=")),
                                    "`{}` via `{}` on {os}-{arch} planned forbidden script flag \
                                     `{arg}`",
                                    entry.harness,
                                    method.kind
                                );
                            }
                        }
                    }
                }
            }
            if let Some(self_update) = &entry.self_update {
                for arg in &self_update.args {
                    for flag in SCRIPT_FLAGS {
                        assert!(
                            arg != flag && !arg.starts_with(&format!("{flag}=")),
                            "`{}` self_update carried forbidden script flag `{arg}`",
                            entry.harness
                        );
                    }
                }
            }
        }
        assert!(planned_any > 0, "expected at least one planned command");
    }
}
