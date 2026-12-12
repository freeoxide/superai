//! Fixture directories for tests, each removed by the thread that asked for it.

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
    static FIXTURES: RefCell<Fixtures> = const { RefCell::new(Fixtures(Vec::new())) };
}

static CLEANUP_FAILURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static CLEANUP_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Put a notice on the real stderr: libtest captures what a passing test prints.
fn announce(message: &str) {
    #[cfg(unix)]
    {
        use std::io::Write;
        if let Ok(mut err) = std::fs::OpenOptions::new().append(true).open("/dev/stderr")
            && err.write_all(message.as_bytes()).is_ok()
        {
            return;
        }
    }
    eprint!("{message}");
}

fn record_cleanup_failure(path: &Path, detail: &str) {
    announce(&format!(
        "superai-usage: cleanup failed for {}: {detail}\n",
        path.display()
    ));
    let mut failures = CLEANUP_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    failures.push(format!("{}: {detail}", path.display()));
}

fn take_cleanup_failures() -> Vec<String> {
    let mut failures = CLEANUP_FAILURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::mem::take(&mut *failures)
}

fn fail_if_cleanup_failed_earlier() {
    let _gate = CLEANUP_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let failures = take_cleanup_failures();
    assert!(
        failures.is_empty(),
        "fixture cleanup failed earlier (attribution may be off by one test): {}",
        failures.join("; ")
    );
}

/// A directory under the temp directory, `superai-<family>-<tag>-<pid>-<counter>`,
/// that the calling thread removes when it ends.
pub(crate) fn temp_dir(family: &str, tag: &str) -> PathBuf {
    fail_if_cleanup_failed_earlier();
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let safe_family = family.replace(&['/', '\\'][..], "-");
    let safe_tag = tag.replace(&['/', '\\'][..], "-");
    let dir = std::env::temp_dir().join(format!(
        "superai-{safe_family}-{safe_tag}-{}-{count}",
        std::process::id()
    ));
    // A dead process may have left this name behind: the pid and the counter can both come round.
    if let Err(e) = std::fs::remove_dir_all(&dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        panic!("temp dir {} could not be cleared: {e}", dir.display());
    }
    std::fs::create_dir(&dir).unwrap_or_else(|e| panic!("temp dir {}: {e}", dir.display()));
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
                record_cleanup_failure(dir, &format!("chmod back failed: {e}"));
            }
        }
    }
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        record_cleanup_failure(dir, &e.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_failure_is_recorded_and_drained() {
        let dir = temp_dir("usage-sabotage", "cleanup");
        let path_text = dir.to_string_lossy().into_owned();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"sabotage").unwrap();
        let _gate = CLEANUP_GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        remove_fixture(&dir);
        let failures = take_cleanup_failures();
        assert!(
            failures.iter().any(|failure| failure.contains(&path_text)),
            "the sabotaged fixture path must be recorded: {failures:?}"
        );
        std::fs::remove_file(&dir).unwrap();
        assert!(!dir.exists());
        assert!(
            take_cleanup_failures().is_empty(),
            "the test drains its own failure"
        );
    }
}
