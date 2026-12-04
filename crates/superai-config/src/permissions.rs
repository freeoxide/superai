//! Unix mode audits for files that hold secrets and for directories superai
//! writes into. A file's bits are read through an open descriptor, a
//! directory's through one stat; no mode is changed.

use std::fs::File;
use std::path::Path;

#[cfg(unix)]
use crate::error::ConfigError;
use crate::error::Result;

/// Who besides the owner can reach a file, judged by its own mode bits alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeAudit {
    /// Permission bits, masked to `0o7777`.
    pub mode: u32,
    /// The group or others hold the write bit.
    pub writable_by_others: bool,
    /// The group or others hold the read bit.
    pub readable_by_others: bool,
}

#[cfg(unix)]
fn descriptor_mode(file: &File, label: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    let mode = file
        .metadata()
        .map_err(|e| ConfigError::io(label, e))?
        .permissions()
        .mode();
    Ok(mode & 0o7777)
}

/// Audit the file an open descriptor points at, so a path swapped out from
/// under it does not change the answer.
#[cfg(unix)]
pub fn audit(file: &File, label: &Path) -> Result<ModeAudit> {
    let mode = descriptor_mode(file, label)?;
    Ok(ModeAudit {
        mode,
        writable_by_others: mode & 0o022 != 0,
        readable_by_others: mode & 0o044 != 0,
    })
}

/// Off unix there are no mode bits, so every file audits clean.
#[cfg(not(unix))]
pub fn audit(_file: &File, _label: &Path) -> Result<ModeAudit> {
    Ok(ModeAudit {
        mode: 0,
        writable_by_others: false,
        readable_by_others: false,
    })
}

/// The warning a written file owes when its bytes hold a secret and other
/// users can read or write it; `None` when it is private or holds none.
pub fn exposure_warning(audit: &ModeAudit, path: &Path, content: &[u8]) -> Option<String> {
    let access = match (audit.readable_by_others, audit.writable_by_others) {
        (true, true) => "read or write",
        (true, false) => "read",
        (false, true) => "write",
        (false, false) => return None,
    };
    // The span finder reads the key names alone; the kind is not consulted.
    let kind = crate::document::DocumentKind::Opaque;
    if crate::raw_editor::find_redaction_spans(content, kind).is_empty() {
        return None;
    }
    Some(format!(
        "{} holds a secret that other users can {access} (mode {:o}); chmod 600 to make it private",
        path.display(),
        audit.mode
    ))
}

#[cfg(unix)]
fn check_ancestor_dir(ancestor: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(ancestor)
        .map_err(|e| ConfigError::io(ancestor, e))?
        .permissions()
        .mode()
        & 0o7777;
    // A sticky one, /tmp for instance, keeps them from renaming it.
    if mode & 0o002 != 0 && mode & 0o1000 == 0 {
        return Err(ConfigError::world_writable_dir(ancestor, mode));
    }
    Ok(())
}

#[cfg(unix)]
fn check_ancestors_and_canonical(dir: &Path) -> Result<()> {
    for ancestor in dir
        .ancestors()
        .skip(1)
        .take_while(|ancestor| !ancestor.as_os_str().is_empty())
    {
        check_ancestor_dir(ancestor)?;
    }
    // Always canonicalize so symlinks targeting a directory under a
    // world-writable non-sticky parent are checked too, not just relative paths.
    let canon = std::fs::canonicalize(dir).map_err(|e| ConfigError::io(dir, e))?;
    if canon != dir {
        for ancestor in canon.ancestors().skip(1) {
            check_ancestor_dir(ancestor)?;
        }
    }
    Ok(())
}

/// Refuse a directory other users can write to, sticky bit or not, and one
/// under an ancestor they can write to without the sticky bit, which they
/// could swap for their own. A missing directory is an `Io` error.
#[cfg(unix)]
pub fn check_dir_not_world_writable(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // One stat per path and no open: a FIFO planted at the path would block an open.
    let meta = std::fs::metadata(dir).map_err(|e| ConfigError::io(dir, e))?;
    if !meta.is_dir() {
        return Err(ConfigError::io(
            dir,
            std::io::Error::new(std::io::ErrorKind::NotADirectory, "not a directory"),
        ));
    }
    let mode = meta.permissions().mode() & 0o7777;
    // Only the others bit: a group-writable bin directory is a normal setup.
    if mode & 0o002 != 0 {
        return Err(ConfigError::world_writable_dir(dir, mode));
    }
    check_ancestors_and_canonical(dir)
}

/// Off unix the check passes: a plain directory open fails on Windows, and
/// its ACLs are out of scope.
#[cfg(not(unix))]
pub fn check_dir_not_world_writable(_dir: &Path) -> Result<()> {
    Ok(())
}

/// Like [`check_dir_not_world_writable`], but when `dir` is missing it checks
/// the deepest existing ancestor and its parents under the non-sticky rule.
#[cfg(unix)]
pub fn check_dir_or_ancestors_not_world_writable(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() {
        return check_dir_not_world_writable(dir);
    }
    match check_dir_not_world_writable(dir) {
        Err(ConfigError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
        other => return other,
    }
    for ancestor in dir.ancestors().skip(1) {
        let probe = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        match std::fs::metadata(probe) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(ConfigError::io(
                        probe,
                        std::io::Error::new(std::io::ErrorKind::NotADirectory, "not a directory"),
                    ));
                }
                check_ancestor_dir(probe)?;
                return check_ancestors_and_canonical(probe);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(ConfigError::io(probe, e)),
        }
    }
    Ok(())
}

/// Off unix the check passes without inspecting ACLs.
#[cfg(not(unix))]
pub fn check_dir_or_ancestors_not_world_writable(_dir: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    mod unix {
        use super::super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        fn audit_path(path: &Path) -> ModeAudit {
            audit(&File::open(path).unwrap(), path).unwrap()
        }

        fn file_at(dir: &Path, name: &str, mode: u32) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, b"API_KEY=not-a-real-key\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }

        #[test]
        fn world_rw_file_reports_both_flags() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let audit = audit_path(&file_at(&dir, "loose", 0o666));
            assert!(audit.readable_by_others, "{audit:?}");
            assert!(audit.writable_by_others, "{audit:?}");
            assert_eq!(audit.mode, 0o666);
        }

        #[test]
        fn owner_only_file_is_clean() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let audit = audit_path(&file_at(&dir, "private", 0o600));
            assert!(!audit.readable_by_others, "{audit:?}");
            assert!(!audit.writable_by_others, "{audit:?}");
        }

        #[test]
        fn group_readable_file_reports_readable_by_others_alone() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let audit = audit_path(&file_at(&dir, "group", 0o640));
            assert!(audit.readable_by_others, "{audit:?}");
            assert!(!audit.writable_by_others, "{audit:?}");
        }

        #[test]
        fn group_writable_file_reports_writable_by_others_alone() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let audit = audit_path(&file_at(&dir, "group", 0o620));
            assert!(!audit.readable_by_others, "{audit:?}");
            assert!(audit.writable_by_others, "{audit:?}");
        }

        #[test]
        fn world_writable_directory_is_refused_by_path_and_mode() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let open = dir.join("open");
            std::fs::create_dir(&open).unwrap();
            for mode in [0o777, 0o1777] {
                std::fs::set_permissions(&open, std::fs::Permissions::from_mode(mode)).unwrap();
                let err = check_dir_not_world_writable(&open).unwrap_err();
                assert!(
                    matches!(
                        &err,
                        ConfigError::WorldWritableDir {
                            path,
                            mode: found,
                        } if *path == open && *found == mode
                    ),
                    "{err:?}"
                );
                let shown = err.to_string();
                assert!(shown.contains(&open.display().to_string()), "{shown}");
                assert!(shown.contains(&format!("mode {mode:o}")), "{shown}");
            }
            for mode in [0o755, 0o775] {
                std::fs::set_permissions(&open, std::fs::Permissions::from_mode(mode)).unwrap();
                assert!(check_dir_not_world_writable(&open).is_ok(), "{mode:o}");
            }
        }

        #[test]
        fn missing_directory_is_a_typed_not_found() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let err = check_dir_not_world_writable(&dir.join("absent")).unwrap_err();
            match err {
                ConfigError::Io { path, source } => {
                    assert_eq!(path, dir.join("absent"));
                    assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
                }
                other => panic!("expected Io, got {other:?}"),
            }
        }

        /// A directory other users can rename is as good as one they can
        /// write to: a 0755 leaf under a world-writable ancestor is refused
        /// by that ancestor's path and mode. A sticky ancestor, as /tmp is,
        /// keeps the leaf safe.
        #[test]
        fn world_writable_ancestor_is_refused_unless_sticky() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let open = dir.join("open");
            std::fs::create_dir(&open).unwrap();
            let leaf = open.join("leaf");
            std::fs::create_dir(&leaf).unwrap();
            std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o755)).unwrap();

            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
            let err = check_dir_not_world_writable(&leaf).unwrap_err();
            assert!(
                matches!(
                    &err,
                    ConfigError::WorldWritableDir {
                        path,
                        mode: 0o777
                    } if *path == open
                ),
                "{err:?}"
            );

            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
            check_dir_not_world_writable(&leaf).unwrap();
        }

        /// Relative paths (`Path::ancestors` ends at `""`) pass when safe and
        /// still refuse a world-writable ancestor without touching `cwd`.
        #[test]
        fn relative_directories_pass_when_safe_and_refuse_open_ancestors() {
            for safe in [Path::new("."), Path::new("./src"), Path::new("src")] {
                check_dir_not_world_writable(safe).unwrap();
            }

            let dir = crate::test_util::temp_dir_unique("config-permissions-rel");
            let open = dir.join("open");
            std::fs::create_dir(&open).unwrap();
            let leaf = open.join("leaf");
            std::fs::create_dir(&leaf).unwrap();
            std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o755)).unwrap();

            // Climb out of cwd to `/` so `rel` is a true relative path to `leaf`.
            let cwd = std::env::current_dir().unwrap();
            let depth = cwd
                .components()
                .filter(|c| matches!(c, std::path::Component::Normal(_)))
                .count();
            let mut rel = PathBuf::new();
            for _ in 0..depth {
                rel.push("..");
            }
            rel.push(leaf.strip_prefix("/").unwrap());
            assert!(!rel.is_absolute(), "{rel:?}");

            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
            let err = check_dir_not_world_writable(&rel).unwrap_err();
            assert!(
                matches!(err, ConfigError::WorldWritableDir { mode: 0o777, .. }),
                "{err:?}"
            );

            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
            check_dir_not_world_writable(&rel).unwrap();
        }

        /// A world-writable file standing where the directory should be is a
        /// typed `Io` error, not a directory verdict.
        #[test]
        fn a_file_is_refused_as_not_a_directory() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let file = file_at(&dir, "file", 0o666);
            let err = check_dir_not_world_writable(&file).unwrap_err();
            match err {
                ConfigError::Io { path, source } => {
                    assert_eq!(path, file);
                    assert_eq!(source.kind(), std::io::ErrorKind::NotADirectory);
                }
                other => panic!("expected Io, got {other:?}"),
            }
        }

        #[test]
        fn audit_reads_the_open_descriptor_not_the_path() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let target = file_at(&dir, "target", 0o600);
            let held = File::open(&target).unwrap();
            std::fs::rename(file_at(&dir, "loose", 0o666), &target).unwrap();

            let through_handle = audit(&held, &target).unwrap();
            assert!(!through_handle.readable_by_others, "{through_handle:?}");
            assert!(!through_handle.writable_by_others, "{through_handle:?}");

            let through_path = audit_path(&target);
            assert!(through_path.readable_by_others, "{through_path:?}");
            assert!(through_path.writable_by_others, "{through_path:?}");
        }

        /// The warning names path, access kind and octal mode, never the
        /// secret key or value; private or secret-free bytes stay silent.
        #[test]
        fn exposure_warning_names_only_path_and_mode() {
            let path = Path::new("/tmp/superai-exposure-check.env");
            let secret = b"ANTHROPIC_API_KEY=sk-test-never-emit\n";
            let plain = b"MODEL=claude-sonnet\n";

            for (mode, readable, writable, phrase) in [
                (0o640, true, false, "can read (mode 640)"),
                (0o620, false, true, "can write (mode 620)"),
                (0o666, true, true, "can read or write (mode 666)"),
            ] {
                let audit = ModeAudit {
                    mode,
                    readable_by_others: readable,
                    writable_by_others: writable,
                };
                let warning = exposure_warning(&audit, path, secret).expect("exposed secret warns");
                assert!(warning.contains(&path.display().to_string()), "{warning}");
                assert!(warning.contains(phrase), "{warning}");
                assert!(!warning.contains("sk-test-never-emit"), "{warning}");
                assert!(!warning.contains("ANTHROPIC_API_KEY"), "{warning}");
                assert_eq!(exposure_warning(&audit, path, plain), None);
            }

            let private = ModeAudit {
                mode: 0o600,
                readable_by_others: false,
                writable_by_others: false,
            };
            assert_eq!(exposure_warning(&private, path, secret), None);
        }

        #[test]
        fn exposure_warning_detects_workspace_credential_markers() {
            let path = Path::new("/tmp/superai-headers.json");
            let audit = ModeAudit {
                mode: 0o644,
                readable_by_others: true,
                writable_by_others: false,
            };
            let secret_cases: &[(&[u8], &str)] = &[
                (
                    br#"{"headers": {"x-api-key": "val-hyphen-01"}}"#,
                    "val-hyphen-01",
                ),
                (br#"{"api-key": "val-apikey-02"}"#, "val-apikey-02"),
                (b"SSH_PRIVATE_KEY=val-ssh-03\n", "val-ssh-03"),
                (b"DEPLOY_KEY=val-deploy-04\n", "val-deploy-04"),
                (b"COOKIE=val-cookie-05\n", "val-cookie-05"),
                (b"PASSWD=val-passwd-06\n", "val-passwd-06"),
                (br#"{"Set-Cookie": "val-setcookie-07"}"#, "val-setcookie-07"),
                (br#"{"X-Credential": "val-cred-08"}"#, "val-cred-08"),
                (br#"{"X-Passwd": "val-xpasswd-09"}"#, "val-xpasswd-09"),
                (
                    br#"{"Ocp-Apim-Subscription-Key": "val-ocp-10"}"#,
                    "val-ocp-10",
                ),
                (br#"{"key": "sk-live-secret-11"}"#, "sk-live-secret-11"),
                (br#"{"val": "sk-only-prefix-12"}"#, "sk-only-prefix-12"),
                (
                    br#"{"env": {"GITLAB_DEPLOY_KEY": "val-gitlab-13"}}"#,
                    "val-gitlab-13",
                ),
                (br#"{"X-Auth": "val-xauth-14"}"#, "val-xauth-14"),
            ];
            for &(bytes, secret) in secret_cases {
                let warning =
                    exposure_warning(&audit, path, bytes).expect("credential marker must warn");
                assert!(warning.contains("can read (mode 644)"), "{warning}");
                assert!(!warning.contains(secret), "{warning}");
            }

            // Non-secret lookalikes stay silent.
            for plain in [
                br#"{"keybindings": "ctrl+k"}"#.as_slice(),
                br#"{"mode": "ask-first", "task": "task-1"}"#.as_slice(),
            ] {
                assert_eq!(
                    exposure_warning(&audit, path, plain),
                    None,
                    "unexpected warning for {}",
                    String::from_utf8_lossy(plain)
                );
            }
        }

        #[test]
        fn absolute_symlink_into_world_writable_parent_is_refused() {
            let dir = crate::test_util::temp_dir_unique("config-permissions-sym");
            let safe = dir.join("safe");
            let open = dir.join("open");
            let target = open.join("leaf");
            std::fs::create_dir(&safe).unwrap();
            std::fs::create_dir(&open).unwrap();
            std::fs::create_dir(&target).unwrap();
            // The refusal names the real path: macOS reaches its temp directory through /var,
            // a symlink to /private/var.
            let open = std::fs::canonicalize(&open).unwrap();
            std::fs::set_permissions(&safe, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();

            let link = safe.join("link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(link.is_absolute(), "{link:?}");

            let err = check_dir_not_world_writable(&link).unwrap_err();
            assert!(
                matches!(
                    &err,
                    ConfigError::WorldWritableDir {
                        path,
                        mode: 0o777,
                    } if *path == open
                ),
                "{err:?}"
            );

            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
            check_dir_not_world_writable(&link).unwrap();
        }

        #[test]
        fn missing_dir_under_world_writable_non_sticky_ancestor_is_refused() {
            let dir = crate::test_util::temp_dir_unique("config-permissions-missing");
            let open = dir.join("open");
            std::fs::create_dir(&open).unwrap();
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();

            let missing = open.join("new_bin").join("nested");
            let err = check_dir_or_ancestors_not_world_writable(&missing).unwrap_err();
            assert!(
                matches!(
                    &err,
                    ConfigError::WorldWritableDir {
                        path,
                        mode: 0o777,
                    } if *path == open
                ),
                "{err:?}"
            );

            // Sticky ancestor keeps a new directory safe from rename attacks.
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
            check_dir_or_ancestors_not_world_writable(&missing).unwrap();
        }
    }
}
