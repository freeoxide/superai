//! Unix mode audits for files that hold secrets and for directories superai
//! writes into. Bits are read through an open descriptor; no mode is changed.

use std::fs::File;
use std::path::Path;

use crate::error::{ConfigError, Result};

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

/// Audit the file at `path`. A missing file is an `Io` error, never clean.
pub fn audit_path(path: &Path) -> Result<ModeAudit> {
    let file = File::open(path).map_err(|e| ConfigError::io(path, e))?;
    audit(&file, path)
}

/// Refuse a directory other users can write to, sticky bit or not: they can
/// still plant a name in it. A missing directory is an `Io` error.
#[cfg(unix)]
pub fn check_dir_not_world_writable(dir: &Path) -> Result<()> {
    // Stat before opening: a FIFO planted at the path would block the open.
    let is_dir = std::fs::metadata(dir)
        .map_err(|e| ConfigError::io(dir, e))?
        .is_dir();
    if !is_dir {
        return Err(ConfigError::io(
            dir,
            std::io::Error::new(std::io::ErrorKind::NotADirectory, "not a directory"),
        ));
    }
    let file = File::open(dir).map_err(|e| ConfigError::io(dir, e))?;
    let mode = descriptor_mode(&file, dir)?;
    // Only the others bit: a group-writable bin directory is a normal setup.
    if mode & 0o002 != 0 {
        return Err(ConfigError::world_writable_dir(dir, mode));
    }
    Ok(())
}

/// Off unix the check passes: a plain directory open fails on Windows, and
/// its ACLs are out of scope.
#[cfg(not(unix))]
pub fn check_dir_not_world_writable(_dir: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    mod unix {
        use super::super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        fn file_at(dir: &Path, name: &str, mode: u32) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, b"API_KEY=not-a-real-key\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }

        #[test]
        fn world_rw_file_reports_both_flags() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let audit = audit_path(&file_at(&dir, "loose", 0o666)).unwrap();
            assert!(audit.readable_by_others, "{audit:?}");
            assert!(audit.writable_by_others, "{audit:?}");
            assert_eq!(audit.mode, 0o666);
        }

        #[test]
        fn owner_only_file_is_clean() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let audit = audit_path(&file_at(&dir, "private", 0o600)).unwrap();
            assert!(!audit.readable_by_others, "{audit:?}");
            assert!(!audit.writable_by_others, "{audit:?}");
        }

        #[test]
        fn group_readable_file_reports_readable_by_others_alone() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let audit = audit_path(&file_at(&dir, "group", 0o640)).unwrap();
            assert!(audit.readable_by_others, "{audit:?}");
            assert!(!audit.writable_by_others, "{audit:?}");
        }

        #[test]
        fn group_writable_file_reports_writable_by_others_alone() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let audit = audit_path(&file_at(&dir, "group", 0o620)).unwrap();
            assert!(!audit.readable_by_others, "{audit:?}");
            assert!(audit.writable_by_others, "{audit:?}");
        }

        #[test]
        fn missing_file_is_a_typed_not_found() {
            let dir = crate::test_util::temp_dir_unique("config-permissions");
            let err = audit_path(&dir.join("absent")).unwrap_err();
            match err {
                ConfigError::Io { path, source } => {
                    assert_eq!(path, dir.join("absent"));
                    assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
                }
                other => panic!("expected Io, got {other:?}"),
            }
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

            let through_path = audit_path(&target).unwrap();
            assert!(through_path.readable_by_others, "{through_path:?}");
            assert!(through_path.writable_by_others, "{through_path:?}");
        }
    }
}
