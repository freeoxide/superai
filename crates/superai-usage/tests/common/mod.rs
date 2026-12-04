//! Fixture directories for tests, each removed by the thread that asked for it.

#![cfg(test)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The fixtures a thread created through [`temp_dir`]; it removes them when
/// it ends, after a panic too.
struct Fixtures(Vec<PathBuf>);

impl Drop for Fixtures {
    fn drop(&mut self) {
        for dir in &self.0 {
            remove_fixture(dir);
        }
    }
}

thread_local! {
    #[expect(
        clippy::missing_const_for_thread_local,
        reason = "a const initializer never runs the destructor that removes the fixtures"
    )]
    static FIXTURES: RefCell<Fixtures> = RefCell::new(Fixtures(Vec::new()));
}

/// A directory under the temp directory, `superai-<family>-<tag>-<pid>-<counter>`,
/// that the calling thread removes when it ends.
pub(crate) fn temp_dir(family: &str, tag: &str) -> PathBuf {
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "superai-{family}-{tag}-{}-{count}",
        std::process::id()
    ));
    // A dead process may have left this name behind: the pid and the counter can both come round.
    if let Err(e) = std::fs::remove_dir_all(&dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        panic!("temp dir {} could not be cleared: {e}", dir.display());
    }
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("temp dir {}: {e}", dir.display()));
    FIXTURES.with_borrow_mut(|fixtures| fixtures.0.push(dir.clone()));
    dir
}

/// Remove one fixture. A test may have left it without the owner's bits, so
/// those go back on first.
fn remove_fixture(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::symlink_metadata(dir)
            && meta.is_dir()
        {
            let mut permissions = meta.permissions();
            permissions.set_mode(permissions.mode() | 0o700);
            if let Err(e) = std::fs::set_permissions(dir, permissions) {
                eprintln!(
                    "superai-usage: chmod back failed for {}: {e}",
                    dir.display()
                );
            }
        }
    }
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("superai-usage: cleanup failed for {}: {e}", dir.display());
    }
}
