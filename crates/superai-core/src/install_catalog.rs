//! Installation catalog: data-driven harness package registry (PKG-02).
//! All data lives in assets/install_catalog.json; commands are argv tokens, never shell pipelines.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::HarnessId;

/// Embedded catalog JSON (compile-time include). Filesystem load via
/// `from_file` is still provided for operator-supplied catalogs.
const EMBEDDED_CATALOG: &str = include_str!("../assets/install_catalog.json");

/// Supported install method for a harness.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMethodKind {
    /// Version-manager install via `mise` (preferred when available).
    Mise,
    /// Homebrew formula (`brew install`).
    Homebrew,
    /// Homebrew cask (macOS .app / GUI).
    HomebrewCask,
    /// npm global package.
    Npm,
    /// Cargo `cargo install`.
    Cargo,
    /// pipx isolated Python tool.
    Pipx,
    /// uv Python tool.
    Uv,
    /// Direct download / official installer script or binary.
    Direct,
    /// External / manual GUI / marketplace (no non-interactive path).
    External,
}

impl std::fmt::Display for InstallMethodKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Mise => "mise",
            Self::Homebrew => "homebrew",
            Self::HomebrewCask => "homebrew_cask",
            Self::Npm => "npm",
            Self::Cargo => "cargo",
            Self::Pipx => "pipx",
            Self::Uv => "uv",
            Self::Direct => "direct",
            Self::External => "external",
        };
        f.write_str(s)
    }
}

/// A structured command: executable plus argv tokens, never a shell pipeline.
/// Tokens carrying shell metacharacters are rejected on validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandTokens {
    /// Program to execute (looked up via `PATH` unless absolute).
    pub executable: String,
    /// Positional arguments.
    #[serde(default)]
    pub args: Vec<String>,
}

impl CommandTokens {
    /// Validate against the one metachar list in [`crate::process`] (the
    /// same list the runner bridge enforces), plus NUL, shell pairs, and an
    /// empty executable.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.executable.is_empty() {
            return Err(CoreError::Validation {
                field: "command.executable".to_owned(),
                reason: "executable must not be empty".to_owned(),
            });
        }
        let check = |field: &str, value: &str| -> Result<(), CoreError> {
            if value.contains('\0') {
                return Err(CoreError::Validation {
                    field: field.to_owned(),
                    reason: "must not contain NUL".to_owned(),
                });
            }
            if let Some(pat) = crate::process::shell_metachar_in(value) {
                return Err(CoreError::Validation {
                    field: field.to_owned(),
                    reason: format!("must not contain shell metacharacter `{pat}`"),
                });
            }
            Ok(())
        };
        check("command.executable", &self.executable)?;
        if (self.executable == "sh" || self.executable == "bash")
            && self.args.iter().any(|a| a == "-c")
        {
            return Err(CoreError::Validation {
                field: "command.args".to_owned(),
                reason: "must not invoke shell via `sh -c` / `bash -c`".to_owned(),
            });
        }
        for arg in &self.args {
            check("command.args", arg)?;
        }
        Ok(())
    }

    /// Render as a display string `executable arg1 arg2 ...`.
    pub fn display(&self) -> String {
        let mut out = self.executable.clone();
        for arg in &self.args {
            out.push(' ');
            out.push_str(arg);
        }
        out
    }
}

/// One install method for a harness: kind plus official package identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallMethod {
    /// Method kind.
    pub kind: InstallMethodKind,
    /// Official package name in the method's registry (formula, crate, npm pkg, etc).
    pub package_name: String,
    /// Homebrew tap (`owner/repo`) if applicable.
    #[serde(default)]
    pub tap: Option<String>,
    /// Repository or registry URL (e.g., crates.io, npm registry, GitHub repo).
    #[serde(default)]
    pub repo: Option<String>,
    /// Registry URL if different from repo.
    #[serde(default)]
    pub registry: Option<String>,
}

impl InstallMethod {
    /// Validate method fields.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.package_name.is_empty() {
            return Err(CoreError::Validation {
                field: "install_method.package_name".to_owned(),
                reason: format!("package_name must not be empty for method `{}`", self.kind),
            });
        }
        if self.package_name.contains('\0')
            || self.package_name.contains('`')
            || self.package_name.contains('|')
        {
            return Err(CoreError::Validation {
                field: "install_method.package_name".to_owned(),
                reason: "package_name must not contain shell metacharacters".to_owned(),
            });
        }
        for (field, val) in [
            ("install_method.tap", self.tap.as_ref()),
            ("install_method.repo", self.repo.as_ref()),
            ("install_method.registry", self.registry.as_ref()),
        ] {
            if let Some(v) = val
                && (v.contains('\0') || v.contains('`') || v.contains('|') || v.contains(';'))
            {
                return Err(CoreError::Validation {
                    field: field.to_owned(),
                    reason: "must not contain shell metacharacters".to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// Platform constraints for an install entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlatformConstraints {
    /// Supported OS values: `linux`, `macos`, `windows`, `any`.
    #[serde(default)]
    pub os: Vec<String>,
    /// Supported arch values: `x86_64`, `aarch64`, `any`.
    #[serde(default)]
    pub arch: Vec<String>,
}

impl PlatformConstraints {
    /// Return true if the given `os`/`arch` pair is supported.
    pub fn supports(&self, os: &str, arch: &str) -> bool {
        let os_ok = self.os.is_empty() || self.os.iter().any(|v| v == "any" || v == os);
        let arch_ok = self.arch.is_empty() || self.arch.iter().any(|v| v == "any" || v == arch);
        os_ok && arch_ok
    }

    /// Validate entries are known values.
    pub fn validate(&self) -> Result<(), CoreError> {
        const KNOWN_OS: &[&str] = &["linux", "macos", "windows", "any"];
        const KNOWN_ARCH: &[&str] = &["x86_64", "aarch64", "any"];
        for v in &self.os {
            if !KNOWN_OS.contains(&v.as_str()) {
                return Err(CoreError::Validation {
                    field: "constraints.os".to_owned(),
                    reason: format!("unknown os `{v}`; expected one of {KNOWN_OS:?}"),
                });
            }
        }
        for v in &self.arch {
            if !KNOWN_ARCH.contains(&v.as_str()) {
                return Err(CoreError::Validation {
                    field: "constraints.arch".to_owned(),
                    reason: format!("unknown arch `{v}`; expected one of {KNOWN_ARCH:?}"),
                });
            }
        }
        Ok(())
    }
}

/// Detect hints for a harness: probe commands and filesystem paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DetectHints {
    /// Commands to run to detect the harness, e.g. `[{"executable":"claude","args":["--version"]}]`.
    #[serde(default)]
    pub commands: Vec<CommandTokens>,
    /// Filesystem paths to probe for the harness.
    #[serde(default)]
    pub paths: Vec<String>,
}

impl DetectHints {
    /// Validate detect commands and paths.
    pub fn validate(&self) -> Result<(), CoreError> {
        for cmd in &self.commands {
            cmd.validate()?;
        }
        for p in &self.paths {
            if p.contains('\0') {
                return Err(CoreError::Validation {
                    field: "detect.paths".to_owned(),
                    reason: "path must not contain NUL".to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// The vendor's own updater for a binary its installer placed: matched by
/// the shape of the canonical install path, then run as the installed
/// binary itself with these arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfUpdate {
    /// Path fragments (with `/` separators) the canonical binary path must
    /// contain; any one of them matches.
    pub path_contains: Vec<String>,
    /// The installed executable to run; one of the entry's `executables`.
    pub executable: String,
    /// Arguments for the updater, e.g. `["update"]`.
    #[serde(default)]
    pub args: Vec<String>,
}

impl SelfUpdate {
    /// Validate against the entry's `executables`: at least one shape, each
    /// non-empty, relative, free of NUL, control characters and `..`; and the
    /// command must be one of the installed binaries.
    pub fn validate(&self, executables: &[String]) -> Result<(), CoreError> {
        if self.path_contains.is_empty() {
            return Err(CoreError::Validation {
                field: "self_update.path_contains".to_owned(),
                reason: "at least one path shape is required".to_owned(),
            });
        }
        for shape in &self.path_contains {
            let trimmed = shape.strip_suffix('/').unwrap_or(shape);
            let windows_drive =
                matches!(shape.as_bytes(), [b, b':', ..] if b.is_ascii_alphabetic());
            let valid = !shape.is_empty()
                && !trimmed.is_empty()
                && !shape.starts_with('/')
                && !shape.starts_with('\\')
                && !Path::new(shape).is_absolute()
                && !windows_drive
                && !shape.contains('\\')
                && !shape.chars().any(char::is_control)
                && !trimmed
                    .split('/')
                    .any(|component| component.is_empty() || component == "." || component == "..");
            if !valid {
                return Err(CoreError::Validation {
                    field: "self_update.path_contains".to_owned(),
                    reason: format!(
                        "path shape `{shape}` must be relative, non-empty, free of control \
                         characters and `..`, and use `/` separators"
                    ),
                });
            }
        }
        if !executables.contains(&self.executable) {
            return Err(CoreError::Validation {
                field: "self_update.executable".to_owned(),
                reason: format!(
                    "`{}` is not one of the entry's executables; the updater must be the \
                     installed binary",
                    self.executable
                ),
            });
        }
        CommandTokens {
            executable: self.executable.clone(),
            args: self.args.clone(),
        }
        .validate()
    }
}

fn canonical_matches_shape(canonical_slash: &str, shape: &str) -> bool {
    if shape.is_empty() {
        return false;
    }
    let needle = format!("/{shape}");
    let trailing_slash = shape.ends_with('/');
    canonical_slash.match_indices(&needle).any(|(idx, _)| {
        if trailing_slash {
            return true;
        }
        matches!(
            canonical_slash.as_bytes().get(idx + needle.len()),
            None | Some(b'/')
        )
    })
}

/// The entry's `self_update` when the canonical form of `path` matches one of
/// its path shapes at segment boundaries (case-sensitive). Links resolve first;
/// an unresolvable path matches nothing.
pub fn self_update_for_path<'a>(
    entry: &'a InstallCatalogEntry,
    path: &Path,
) -> Option<&'a SelfUpdate> {
    let self_update = entry.self_update.as_ref()?;
    let canonical = std::fs::canonicalize(path).ok()?;
    let rendered = canonical.to_string_lossy().replace('\\', "/");
    self_update
        .path_contains
        .iter()
        .any(|shape| canonical_matches_shape(&rendered, shape))
        .then_some(self_update)
}

/// One harness's install registry entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallCatalogEntry {
    /// Stable harness identifier (validated as `HarnessId`).
    pub harness: String,
    /// CLI executable names produced by this harness (at least one).
    #[serde(default)]
    pub executables: Vec<String>,
    /// macOS bundle identifiers (e.g., `saoudrizwan.claude-dev`).
    #[serde(default)]
    pub bundle_ids: Vec<String>,
    /// Desktop app bundle paths (e.g., `/Applications/Visual Studio Code.app`).
    #[serde(default)]
    pub apps: Vec<String>,
    /// Supported install methods with official package identities.
    #[serde(default)]
    pub methods: Vec<InstallMethod>,
    /// How to obtain the version, e.g. `claude --version` (informational).
    #[serde(default)]
    pub version_source: String,
    /// Platform constraints.
    #[serde(default)]
    pub constraints: PlatformConstraints,
    /// Detection hints: commands and paths.
    #[serde(default)]
    pub detect: DetectHints,
    /// Optional vendor self-updater matched by canonical install path.
    #[serde(default)]
    pub self_update: Option<SelfUpdate>,
    /// Whether installation requires admin/elevated privileges.
    #[serde(default)]
    pub requires_admin: bool,
    /// Optional checksum or signature guard: 64-hex SHA-256 or `https://` URL.
    /// No download path exists yet; when one does, this is the digest it must match.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Harness IDs that conflict or are replaced by this harness.
    #[serde(default)]
    pub conflicts: Vec<String>,
    /// Documentation URL.
    #[serde(default)]
    pub docs: String,
    /// Last verified date `YYYY-MM-DD`.
    #[serde(default)]
    pub last_verified: String,
}

impl InstallCatalogEntry {
    /// Validate the entry.
    pub fn validate(&self) -> Result<(), CoreError> {
        HarnessId::new(&self.harness).map_err(|e| CoreError::Validation {
            field: "harness".to_owned(),
            reason: format!("invalid HarnessId `{}`: {e}", self.harness),
        })?;
        if self.executables.is_empty() && self.bundle_ids.is_empty() && self.apps.is_empty() {
            return Err(CoreError::Validation {
                field: "executables/bundle_ids/apps".to_owned(),
                reason: format!(
                    "at least one of executables, bundle_ids, or apps must be non-empty for `{}`",
                    self.harness
                ),
            });
        }
        for exe in &self.executables {
            if exe.is_empty() || exe.contains('\0') || exe.contains('/') || exe.contains('\\') {
                return Err(CoreError::Validation {
                    field: "executables".to_owned(),
                    reason: format!("invalid executable name `{exe}`"),
                });
            }
        }
        if self.methods.is_empty() {
            return Err(CoreError::Validation {
                field: "methods".to_owned(),
                reason: format!(
                    "at least one install method required for `{}`",
                    self.harness
                ),
            });
        }
        for m in &self.methods {
            m.validate()?;
        }
        self.constraints.validate()?;
        self.detect.validate()?;
        if let Some(self_update) = &self.self_update {
            self_update.validate(&self.executables)?;
        }
        if let Some(checksum) = self.checksum.as_deref() {
            let is_sha256 = checksum.trim().len() == 64
                && checksum.trim().chars().all(|c| c.is_ascii_hexdigit());
            let is_https = checksum.starts_with("https://") && !checksum.contains(char::is_control);
            if !is_sha256 && !is_https {
                return Err(CoreError::Validation {
                    field: "checksum".to_owned(),
                    reason: format!(
                        "checksum must be a 64-hex sha256 or an https URL, got `{checksum}`"
                    ),
                });
            }
        }
        if self.docs.is_empty() {
            return Err(CoreError::Validation {
                field: "docs".to_owned(),
                reason: format!("docs URL must not be empty for `{}`", self.harness),
            });
        }
        validate_last_verified(&self.last_verified)?;
        Ok(())
    }

    /// Return the validated harness id.
    pub fn harness_id(&self) -> Result<HarnessId, CoreError> {
        HarnessId::new(&self.harness)
    }

    /// Check if the given os/arch pair is supported.
    pub fn supports_platform(&self, os: &str, arch: &str) -> bool {
        self.constraints.supports(os, arch)
    }
}

/// Validate `YYYY-MM-DD` date format (basic).
fn validate_last_verified(value: &str) -> Result<(), CoreError> {
    if value.is_empty() {
        return Err(CoreError::Validation {
            field: "last_verified".to_owned(),
            reason: "must not be empty (YYYY-MM-DD)".to_owned(),
        });
    }
    if value.len() != 10 {
        return Err(CoreError::Validation {
            field: "last_verified".to_owned(),
            reason: format!("expected YYYY-MM-DD, got `{value}`"),
        });
    }
    let bytes = value.as_bytes();
    let dash1 = bytes.get(4).copied().unwrap_or(b' ');
    let dash2 = bytes.get(7).copied().unwrap_or(b' ');
    if dash1 != b'-' || dash2 != b'-' {
        return Err(CoreError::Validation {
            field: "last_verified".to_owned(),
            reason: format!("expected YYYY-MM-DD, got `{value}`"),
        });
    }
    for (idx, b) in bytes.iter().enumerate() {
        if idx == 4 || idx == 7 {
            continue;
        }
        if !b.is_ascii_digit() {
            return Err(CoreError::Validation {
                field: "last_verified".to_owned(),
                reason: format!("expected YYYY-MM-DD, got `{value}`"),
            });
        }
    }
    Ok(())
}

/// Loaded install catalog: harness id -> entry mapping plus ordered list.
#[derive(Debug, Clone)]
pub struct InstallCatalog {
    /// Entries in file order.
    pub entries: Vec<InstallCatalogEntry>,
    /// Lookup by harness id string.
    index: HashMap<String, usize>,
}

impl InstallCatalog {
    /// Load and validate from a JSON string.
    pub fn from_json_str(json: &str) -> Result<Self, CoreError> {
        let entries: Vec<InstallCatalogEntry> =
            serde_json::from_str(json).map_err(|e| CoreError::Validation {
                field: "install_catalog".to_owned(),
                reason: format!("invalid JSON: {e}"),
            })?;
        Self::from_entries(entries)
    }

    /// Load and validate from a slice of entries.
    pub fn from_entries(entries: Vec<InstallCatalogEntry>) -> Result<Self, CoreError> {
        if entries.is_empty() {
            return Err(CoreError::Validation {
                field: "install_catalog".to_owned(),
                reason: "catalog must contain at least one entry".to_owned(),
            });
        }
        let mut index = HashMap::new();
        for (idx, entry) in entries.iter().enumerate() {
            entry.validate()?;
            if index.contains_key(&entry.harness) {
                return Err(CoreError::Validation {
                    field: "harness".to_owned(),
                    reason: format!("duplicate harness id `{}`", entry.harness),
                });
            }
            index.insert(entry.harness.clone(), idx);
        }
        Ok(Self { entries, index })
    }

    /// Load from the embedded asset. The parse is memoized (a compile-time
    /// constant); disk catalogs via `from_file` are always read fresh.
    pub fn embedded() -> Result<&'static Self, CoreError> {
        static CACHED: std::sync::OnceLock<InstallCatalog> = std::sync::OnceLock::new();
        if let Some(cached) = CACHED.get() {
            return Ok(cached);
        }
        let parsed = Self::from_json_str(EMBEDDED_CATALOG)?;
        Ok(CACHED.get_or_init(|| parsed))
    }

    /// Load from a file path on disk. The file is read fresh, not cached
    /// between operations.
    pub fn from_file(path: &Path) -> Result<Self, CoreError> {
        let bytes = std::fs::read(path).map_err(|e| CoreError::Validation {
            field: "install_catalog".to_owned(),
            reason: format!("failed to read {}: {e}", path.display()),
        })?;
        let text = String::from_utf8(bytes).map_err(|e| CoreError::Validation {
            field: "install_catalog".to_owned(),
            reason: format!("catalog file {} is not UTF-8: {e}", path.display()),
        })?;
        Self::from_json_str(&text)
    }

    /// Lookup an entry by harness id.
    pub fn get(&self, harness: &HarnessId) -> Option<&InstallCatalogEntry> {
        let idx = self.index.get(harness.as_str())?;
        self.entries.get(*idx)
    }

    /// Lookup an entry by raw harness string.
    pub fn get_str(&self, harness: &str) -> Option<&InstallCatalogEntry> {
        let idx = self.index.get(harness)?;
        self.entries.get(*idx)
    }

    /// Return the number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return true if no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn minimal_entry(harness: &str) -> InstallCatalogEntry {
        InstallCatalogEntry {
            harness: harness.to_owned(),
            executables: vec!["test-exe".to_owned()],
            bundle_ids: Vec::new(),
            apps: Vec::new(),
            methods: vec![InstallMethod {
                kind: InstallMethodKind::Npm,
                package_name: "@org/pkg".to_owned(),
                tap: None,
                repo: None,
                registry: Some("https://registry.npmjs.org".to_owned()),
            }],
            version_source: "test-exe --version".to_owned(),
            constraints: PlatformConstraints {
                os: vec!["linux".to_owned(), "macos".to_owned()],
                arch: vec!["x86_64".to_owned(), "aarch64".to_owned()],
            },
            detect: DetectHints {
                commands: vec![CommandTokens {
                    executable: "test-exe".to_owned(),
                    args: vec!["--version".to_owned()],
                }],
                paths: vec!["/usr/local/bin/test-exe".to_owned()],
            },
            self_update: None,
            requires_admin: false,
            checksum: None,
            conflicts: Vec::new(),
            docs: "https://example.com".to_owned(),
            last_verified: "2026-08-26".to_owned(),
        }
    }

    #[test]
    fn embedded_catalog_loads_and_validates() {
        let catalog = InstallCatalog::embedded().unwrap();
        assert!(catalog.len() >= 5, "expected at least 5 entries");
        for entry in &catalog.entries {
            entry.harness_id().unwrap();
            assert!(!entry.docs.is_empty());
            validate_last_verified(&entry.last_verified).unwrap();
        }
        let id = HarnessId::new("claude-code").unwrap();
        let e = catalog.get(&id).unwrap();
        assert_eq!(e.harness, "claude-code");
        assert!(e.executables.contains(&"claude".to_owned()));
        assert!(e.methods.iter().any(|m| m.kind == InstallMethodKind::Npm));
    }

    /// A carried checksum is verified for well-formedness on load: 64-hex
    /// sha256 or an https URL; absent checksums stay legitimate for now.
    #[test]
    fn catalog_checksum_field_is_verified_on_load() {
        let mut good_hex = minimal_entry("checksum-hex");
        good_hex.checksum = Some("a".repeat(64));
        InstallCatalog::from_entries(vec![good_hex]).unwrap();
        let mut good_url = minimal_entry("checksum-url");
        good_url.checksum = Some("https://example.com/claude.sha256".to_owned());
        InstallCatalog::from_entries(vec![good_url]).unwrap();
        let mut absent = minimal_entry("checksum-none");
        absent.checksum = None;
        InstallCatalog::from_entries(vec![absent]).unwrap();

        for bad in [
            "zzz",                              // not hex-shaped
            &"a".repeat(63),                    // hex but wrong length
            &format!("0x{}", "a".repeat(64)),   // 0x prefix is not a digest
            "http://example.com/claude.sha256", // plaintext URL refused
            "file:///etc/passwd",
        ] {
            let mut entry = minimal_entry("checksum-bad");
            entry.checksum = Some((*bad).to_owned());
            let err = InstallCatalog::from_entries(vec![entry])
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("checksum must be"),
                "checksum `{bad}` must be refused: {err}"
            );
        }
    }

    #[test]
    fn catalog_data_driven_not_code() {
        // The JSON file on disk and the embedded string must agree; the
        // catalog changes by editing the file, not Rust code.
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/install_catalog.json");
        assert!(path.exists(), "asset file must exist at {}", path.display());
        let file_catalog = InstallCatalog::from_file(&path).unwrap();
        let embedded = InstallCatalog::embedded().unwrap();
        assert_eq!(file_catalog.len(), embedded.len());
        for (a, b) in file_catalog.entries.iter().zip(embedded.entries.iter()) {
            assert_eq!(a.harness, b.harness);
            assert_eq!(a.executables, b.executables);
        }
    }

    /// Answers available for every registry-backed kind and unavailable for
    /// direct and external, which have no registry to ask.
    struct OfflineProbe;

    impl crate::install_plan::VersionProbe for OfflineProbe {
        fn check_availability(
            &self,
            method: &InstallMethodKind,
            _package: &str,
            _requested: Option<&str>,
        ) -> crate::install_plan::VersionAvailability {
            if matches!(
                method,
                InstallMethodKind::Direct | InstallMethodKind::External
            ) {
                return crate::install_plan::VersionAvailability::Unavailable {
                    reason: "external/direct installs have no registry probe (PKG-10)".to_owned(),
                };
            }
            crate::install_plan::VersionAvailability::Available {
                resolved: Some("1.2.3".to_owned()),
            }
        }
    }

    /// A platform `entry` supports where `kind` can plan: macOS for a cask,
    /// macOS or Linux for a formula, any claimed OS for the rest. `None` when
    /// the entry claims no platform the method can serve.
    fn plannable_platform<'a>(
        entry: &'a InstallCatalogEntry,
        kind: &InstallMethodKind,
    ) -> Option<(&'a str, &'a str)> {
        let arch = entry
            .constraints
            .arch
            .iter()
            .find(|a| a.as_str() != "any")
            .map_or("x86_64", String::as_str);
        let on = |os: &'a str| entry.supports_platform(os, arch).then_some((os, arch));
        match kind {
            InstallMethodKind::HomebrewCask => on("macos"),
            InstallMethodKind::Homebrew => on("macos").or_else(|| on("linux")),
            _ => Some((
                entry
                    .constraints
                    .os
                    .iter()
                    .find(|os| os.as_str() != "any")
                    .map_or("linux", String::as_str),
                arch,
            )),
        }
    }

    fn assert_method_plans(
        entry: &InstallCatalogEntry,
        harness: &HarnessId,
        method: &InstallMethod,
        probe: &dyn crate::install_plan::VersionProbe,
    ) {
        let kind = &method.kind;
        let Some((os, arch)) = plannable_platform(entry, kind) else {
            panic!(
                "`{}` cannot plan `{kind}` on any platform it claims",
                entry.harness
            );
        };
        let request = crate::install_plan::InstallRequest::new(harness.clone(), kind.clone());
        let plan = crate::install_plan::plan_install_for_entry_with_probe(
            &request, entry, os, arch, probe,
        )
        .unwrap_or_else(|e| {
            panic!(
                "planning `{}` via `{kind}` on {os}-{arch} failed: {e}",
                entry.harness
            )
        });
        plan.command_preview.validate().unwrap_or_else(|e| {
            panic!(
                "`{}` via `{kind}` plans argv that fails validation: {e}",
                entry.harness
            )
        });
        assert_eq!(plan.harness, entry.harness);
        assert_eq!(plan.method, *kind);
        assert!(
            entry
                .methods
                .iter()
                .any(|m| m.kind == *kind && m.package_name == plan.package_name),
            "`{}`: planned package `{}` is not declared for `{kind}`",
            entry.harness,
            plan.package_name
        );

        if plan.package_name == method.package_name {
            return;
        }
        let mut single = entry.clone();
        single.methods = vec![method.clone()];
        let solo = crate::install_plan::plan_install_for_entry_with_probe(
            &request, &single, os, arch, probe,
        )
        .unwrap_or_else(|e| {
            panic!(
                "planning `{}` secondary `{kind}` package `{}` on {os}-{arch} failed: {e}",
                entry.harness, method.package_name
            )
        });
        solo.command_preview.validate().unwrap_or_else(|e| {
            panic!(
                "`{}` secondary `{kind}` package `{}` plans invalid argv: {e}",
                entry.harness, method.package_name
            )
        });
        assert_eq!(solo.package_name, method.package_name);
    }

    /// Every method of every embedded entry plans on a platform the entry
    /// supports, yielding validated argv. Secondary same-kind packages (such
    /// as legacy npm names) are also checked individually.
    #[test]
    fn every_embedded_method_plans_on_a_platform_the_entry_supports() {
        let catalog = InstallCatalog::embedded().unwrap();
        let probe = OfflineProbe;
        for entry in &catalog.entries {
            let harness = HarnessId::new(&entry.harness).unwrap();
            for method in &entry.methods {
                assert_method_plans(entry, &harness, method, &probe);
            }
        }
    }

    #[test]
    fn catalog_validation_catches_missing_package_ids() {
        let mut entry = minimal_entry("test-harness");
        entry.methods[0].package_name = String::new();
        let err = entry.validate().unwrap_err();
        assert!(format!("{err}").contains("package_name"));
    }

    #[test]
    fn catalog_validation_catches_missing_commands_structure() {
        let bad = CommandTokens {
            executable: "npm".to_owned(),
            args: vec!["install".to_owned(), "|".to_owned(), "sh".to_owned()],
        };
        assert!(bad.validate().is_err());
        let bad2 = CommandTokens {
            executable: "sh".to_owned(),
            args: vec!["-c".to_owned(), "curl | sh".to_owned()],
        };
        assert!(bad2.validate().is_err());
        let good = CommandTokens {
            executable: "npm".to_owned(),
            args: vec!["install".to_owned(), "-g".to_owned(), "@org/pkg".to_owned()],
        };
        good.validate().unwrap();
    }

    /// Every pattern of the one list (process.rs) is refused as executable
    /// and as arg, embedded or exact; legal manager tokens still pass.
    #[test]
    fn command_tokens_refuse_every_pattern_of_the_shared_metachar_list() {
        for pat in crate::process::SHELL_METACHARS {
            for value in [format!("a{pat}b"), (*pat).to_owned()] {
                let arg_case = CommandTokens {
                    executable: "npm".to_owned(),
                    args: vec![value.clone()],
                };
                let err = arg_case.validate().unwrap_err().to_string();
                assert!(
                    err.contains("shell metacharacter"),
                    "`{value}` as arg must be refused: {err}"
                );
                let exe_case = CommandTokens {
                    executable: value.clone(),
                    args: Vec::new(),
                };
                assert!(
                    exe_case.validate().is_err(),
                    "`{value}` as executable must be refused"
                );
            }
        }
        for still_fine in ["@org/pkg@1.2.3", "--version", "ruff==0.6.0"] {
            CommandTokens {
                executable: "npm".to_owned(),
                args: vec![still_fine.to_owned()],
            }
            .validate()
            .unwrap_or_else(|e| panic!("`{still_fine}` is a legal token: {e}"));
        }
        CommandTokens {
            executable: "npm\u{0}".to_owned(),
            args: Vec::new(),
        }
        .validate()
        .unwrap_err();
    }

    #[test]
    fn catalog_validation_rejects_empty_executables_and_no_methods() {
        let mut e = minimal_entry("h2");
        e.executables.clear();
        e.bundle_ids.clear();
        e.apps.clear();
        assert!(e.validate().is_err());
        let mut e2 = minimal_entry("h3");
        e2.methods.clear();
        assert!(e2.validate().is_err());
    }

    #[test]
    fn catalog_rejects_duplicate_harness() {
        let a = minimal_entry("dup");
        let b = minimal_entry("dup");
        let err = InstallCatalog::from_entries(vec![a, b]).unwrap_err();
        assert!(format!("{err}").contains("duplicate"));
    }

    #[test]
    fn catalog_rejects_invalid_harness_id() {
        let mut e = minimal_entry("bad/harness");
        let err = e.validate().unwrap_err();
        assert!(format!("{err}").contains("invalid HarnessId"));
        e.harness = "CON".to_owned();
        assert!(e.validate().is_err());
    }

    #[test]
    fn catalog_rejects_bad_last_verified() {
        let mut e = minimal_entry("h4");
        e.last_verified = "2026/08/26".to_owned();
        assert!(e.validate().is_err());
        e.last_verified = String::new();
        assert!(e.validate().is_err());
        e.last_verified = "2026-08-26".to_owned();
        e.validate().unwrap();
    }

    #[test]
    fn platform_constraints_supports_logic() {
        let c = PlatformConstraints {
            os: vec!["linux".to_owned()],
            arch: vec!["x86_64".to_owned()],
        };
        assert!(c.supports("linux", "x86_64"));
        assert!(!c.supports("windows", "x86_64"));
        assert!(!c.supports("linux", "aarch64"));
        let any = PlatformConstraints {
            os: vec!["any".to_owned()],
            arch: vec!["any".to_owned()],
        };
        assert!(any.supports("windows", "aarch64"));
        let empty = PlatformConstraints {
            os: Vec::new(),
            arch: Vec::new(),
        };
        assert!(empty.supports("linux", "x86_64"));
    }

    #[test]
    fn from_json_str_rejects_malformed() {
        let bad = "not json";
        InstallCatalog::from_json_str(bad).unwrap_err();
        let empty = "[]";
        InstallCatalog::from_json_str(empty).unwrap_err();
    }

    /// Matching compares the canonical form's bytes exactly, segment by
    /// segment: the same words in another case match nothing.
    #[test]
    fn self_update_shape_matching_is_case_sensitive() {
        let shape = ".local/share/claude/versions/";
        assert!(canonical_matches_shape(
            "/home/me/.local/share/claude/versions/1.2.3/claude",
            shape
        ));
        for folded in [
            "/home/me/.LOCAL/share/claude/versions/1.2.3/claude",
            "/home/me/.local/share/CLAUDE/versions/1.2.3/claude",
            "/home/me/.local/share/claude/VERSIONS/1.2.3/claude",
        ] {
            assert!(
                !canonical_matches_shape(folded, shape),
                "{folded} must not match `{shape}`"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn self_update_matches_through_symlink_and_rejects_unrelated_directories() {
        use std::os::unix::fs::symlink;

        let tmp = crate::test_util::temp_dir_unique("self-update-match");
        let _remove = crate::test_util::RemovedOnDrop(tmp.clone());
        let catalog = InstallCatalog::embedded().unwrap();
        let claude = catalog
            .get(&HarnessId::new("claude-code").unwrap())
            .expect("claude-code is in the embedded catalog");

        let target_dir = tmp.join(".local/share/claude/versions/1.2.3");
        let bin_dir = tmp.join(".local/bin");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        let target = target_dir.join("claude");
        std::fs::write(&target, "#!/bin/sh\n").unwrap();
        let launcher = bin_dir.join("claude");
        symlink(&target, &launcher).unwrap();

        let matched = self_update_for_path(claude, &launcher)
            .expect("launcher symlink into .local/share/claude/versions/ must match");
        assert_eq!(matched.executable, "claude");
        assert_eq!(matched.args, vec!["update".to_owned()]);

        // The same words inside unrelated directory names must not match. Case
        // is not varied here: a case-folding filesystem makes it the same directory.
        for unrelated in [
            tmp.join("my.local/share/claude/versions/1.2.3/claude"),
            tmp.join(".local/share/claude/versions-other/1.2.3/claude"),
            tmp.join("not-.local-share-claude-versions/claude"),
        ] {
            std::fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
            std::fs::write(&unrelated, "#!/bin/sh\n").unwrap();
            assert!(
                self_update_for_path(claude, &unrelated).is_none(),
                "unrelated path {} must not match self_update",
                unrelated.display()
            );
        }

        assert!(
            self_update_for_path(claude, &tmp.join("does-not-exist/claude")).is_none(),
            "unresolvable path must not match"
        );
    }

    #[test]
    fn self_update_validation_refuses_bad_shapes_and_foreign_executables() {
        let mut good = minimal_entry("su-good");
        good.self_update = Some(SelfUpdate {
            path_contains: vec![".local/share/test-exe/versions/".to_owned()],
            executable: "test-exe".to_owned(),
            args: vec!["update".to_owned()],
        });
        good.validate().unwrap();

        // Empty shape list.
        let mut empty_list = minimal_entry("su-empty-list");
        empty_list.self_update = Some(SelfUpdate {
            path_contains: Vec::new(),
            executable: "test-exe".to_owned(),
            args: vec!["update".to_owned()],
        });
        assert!(empty_list.validate().is_err());

        // Bad shapes: empty, `..`, absolute (Unix and Windows), control/NUL.
        for bad_shape in [
            "",
            "..",
            "../.local/share/claude",
            ".local/../claude",
            "/.local/share/claude/versions/",
            "/usr/local/bin/test-exe",
            "C:/Users/me/.local/bin/test-exe",
            "\\local\\bin\\test-exe",
            ".local/share/\0/claude",
            ".local/share/\n/claude",
        ] {
            let mut entry = minimal_entry("su-bad-shape");
            entry.self_update = Some(SelfUpdate {
                path_contains: vec![bad_shape.to_owned()],
                executable: "test-exe".to_owned(),
                args: vec!["update".to_owned()],
            });
            assert!(
                entry.validate().is_err(),
                "shape `{bad_shape}` must be refused"
            );
        }

        // Executable outside the entry's executables.
        let mut foreign_exe = minimal_entry("su-foreign-exe");
        foreign_exe.self_update = Some(SelfUpdate {
            path_contains: vec![".local/share/test-exe/versions/".to_owned()],
            executable: "curl".to_owned(),
            args: vec!["update".to_owned()],
        });
        assert!(foreign_exe.validate().is_err());

        // Shell metacharacters in args.
        let mut bad_args = minimal_entry("su-bad-args");
        bad_args.self_update = Some(SelfUpdate {
            path_contains: vec![".local/share/test-exe/versions/".to_owned()],
            executable: "test-exe".to_owned(),
            args: vec!["update; id".to_owned()],
        });
        assert!(bad_args.validate().is_err());
    }
}
