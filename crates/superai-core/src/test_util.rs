//! Per-test isolated filesystem helper.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The fixtures a thread created through [`temp_dir_unique`]; it removes
/// them when it ends, after a panic too.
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
        "superai-core: cleanup failed for {}: {detail}\n",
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

/// Restores the previous PATH override on drop, including during unwinding.
struct AmbientPathGuard(Option<std::ffi::OsString>);

impl Drop for AmbientPathGuard {
    fn drop(&mut self) {
        drop(crate::adapters::set_path_override_for_test(self.0.take()));
    }
}

/// Run `f` resolving adapter PATH lookups against `path_var` on this thread.
pub(crate) fn with_ambient_path<R>(path_var: &std::ffi::OsStr, f: impl FnOnce() -> R) -> R {
    let previous = crate::adapters::set_path_override_for_test(Some(path_var.to_os_string()));
    let _guard = AmbientPathGuard(previous);
    f()
}

/// Run `f` with adapter PATH lookups resolving nothing.
pub(crate) fn with_empty_ambient_path<R>(f: impl FnOnce() -> R) -> R {
    with_ambient_path(std::ffi::OsStr::new(""), f)
}

/// Remove one fixture. A test may have left it unreadable, as the checks of
/// private files do, so the owner's bits go back on first.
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
    #[cfg(windows)]
    clear_readonly_recursive(dir);
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        record_cleanup_failure(dir, &e.to_string());
    }
}

/// Clear the Windows readonly attribute under `root`: `remove_dir_all`
/// cannot delete readonly files.
#[cfg(windows)]
fn clear_readonly_recursive(root: &Path) {
    fn visit(path: &Path) {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if meta.is_dir() {
            let Ok(entries) = std::fs::read_dir(path) else {
                return;
            };
            for entry in entries.filter_map(Result::ok) {
                visit(&entry.path());
            }
        } else if meta.is_file() {
            clear_readonly(path, meta.permissions());
        }
    }
    visit(root);
}

/// Take the readonly attribute off one file. A `Drop` runs this, so a
/// failure can only be printed.
#[cfg(windows)]
fn clear_readonly(path: &Path, mut permissions: std::fs::Permissions) {
    if !permissions.readonly() {
        return;
    }
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "windows-only path; the readonly attribute is the only permission bit"
    )]
    permissions.set_readonly(false);
    if let Err(e) = std::fs::set_permissions(path, permissions) {
        record_cleanup_failure(path, &format!("clearing readonly failed: {e}"));
    }
}

/// Create a fixture directory, parents included, at most 0755 whatever the
/// umask: a wider one is refused by the launcher and receipt checks on purpose.
pub(crate) fn create_fixture_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o755);
    }
    builder.create(path)
}

/// Create a unique temporary directory for a per-test isolated filesystem
/// (millis + atomic counter + pid + hash). No `HOME` or cwd mutation.
/// The thread that asks for it removes it when it ends, after a panic too.
pub(crate) fn temp_dir_unique(prefix: &str) -> PathBuf {
    fail_if_cleanup_failed_earlier();
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut hasher = DefaultHasher::new();
    millis.hash(&mut hasher);
    count.hash(&mut hasher);
    pid.hash(&mut hasher);
    prefix.hash(&mut hasher);
    let hash = hasher.finish() & 0xffff;
    let safe_prefix = prefix.replace(&['/', '\\'][..], "-");
    let dir = std::env::temp_dir().join(format!(
        "superai-test-{safe_prefix}-{millis}-{pid}-{count:04x}-{hash:04x}"
    ));
    // A test fixture that silently skips creation would fail far away at
    // the first write, so creation errors abort the calling test here.
    if let Err(e) = create_fixture_dir(&dir) {
        panic!("temp dir creation failed for {}: {e}", dir.display());
    }
    FIXTURES.with_borrow_mut(|fixtures| fixtures.0.push(dir.clone()));
    dir
}

/// Set in the child [`also_under_loose_umask`] spawns, so the child runs the
/// test body instead of spawning again.
#[cfg(unix)]
const LOOSE_UMASK_CHILD: &str = "SUPERAI_TEST_LOOSE_UMASK_CHILD";

/// Run the test named `test`, this caller by full name, once more in a child
/// whose umask is `000` and hold that run to passing: only there is a
/// directory the code creates closed told from one the umask closed. The
/// umask belongs to the whole process, so it is never changed here.
#[cfg(unix)]
pub(crate) fn also_under_loose_umask(test: &'static str) {
    if std::env::var_os(LOOSE_UMASK_CHILD).is_some() {
        return;
    }
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("current exe: {e}"));
    let child = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "umask 000 && exec \"$1\" --exact \"$2\"",
            "umask-child",
        ])
        .arg(&exe)
        .arg(test)
        .env(LOOSE_UMASK_CHILD, "1")
        .output()
        .unwrap_or_else(|e| panic!("spawn the loose-umask child: {e}"));
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains("test result: ok. 1 passed"),
        "the loose-umask child failed or ran no test: {stdout}"
    );
}

/// Cross-platform replacement for unix-only `/tmp/...` literals: a unique,
/// created absolute dir (`/tmp` has no drive on Windows).
pub(crate) fn tmp_abs(prefix: &str) -> PathBuf {
    temp_dir_unique(prefix)
}

/// String form of [`tmp_abs`] for `&str` call sites. Rendered through
/// `components` so embedded `/` become native separators on Windows.
pub(crate) fn tmp_abs_str(prefix: &str) -> String {
    let dir = temp_dir_unique(prefix);
    let mut native = PathBuf::new();
    for comp in dir.components() {
        native.push(comp.as_os_str());
    }
    native.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn temp_dir_unique_is_isolated_and_exists() {
        let dir = temp_dir_unique("core-iso");
        assert!(dir.exists());
        assert!(dir.is_dir());
        let file = dir.join("probe.txt");
        std::fs::write(&file, b"hello").unwrap();
        assert!(file.exists());
    }

    /// A fixture goes with the thread that asked for it, whether that thread
    /// ended or panicked.
    #[test]
    fn fixture_goes_when_its_thread_ends() {
        let ended = std::thread::spawn(|| temp_dir_unique("core-thread-end"))
            .join()
            .expect("the thread ended");
        // The path leaves the thread before the panic does; a JoinError carries nothing.
        let (tx, rx) = std::sync::mpsc::channel();
        let panicked = std::thread::spawn(move || {
            let dir = temp_dir_unique("core-thread-panic");
            std::fs::write(dir.join("left.txt"), b"left").unwrap();
            tx.send(dir).unwrap();
            panic!("the test failed");
        })
        .join();
        assert!(panicked.is_err(), "the thread ends by panic");
        let panicked = rx.recv().unwrap();
        for dir in [ended, panicked] {
            assert!(!dir.exists(), "{} outlived its thread", dir.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn fixture_goes_after_the_test_made_it_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::thread::spawn(|| {
            let dir = temp_dir_unique("core-unreadable");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o333)).unwrap();
            dir
        })
        .join()
        .expect("the thread ended");
        assert!(!dir.exists(), "{} outlived its thread", dir.display());
    }

    #[test]
    fn parallel_100_threads_no_collision() {
        let threads: usize = 100;
        let handles: Vec<_> = (0..threads)
            .map(|i| {
                std::thread::spawn(move || {
                    let dir = temp_dir_unique("core-parallel");
                    assert!(dir.exists(), "thread {i} dir missing");
                    let probe = dir.join("t.txt");
                    std::fs::write(&probe, format!("{i}").as_bytes()).unwrap();
                    assert_eq!(std::fs::read_to_string(&probe).unwrap(), format!("{i}"));
                    dir
                })
            })
            .collect();
        let mut seen = HashSet::new();
        for h in handles {
            let dir = h.join().expect("thread panicked");
            assert!(seen.insert(dir.clone()), "duplicate dir {dir:?}");
        }
        assert_eq!(seen.len(), threads);
    }

    #[test]
    fn ambient_path_override_restores_after_panic() {
        with_ambient_path(std::ffi::OsStr::new("outer"), || {
            let caught = std::panic::catch_unwind(|| {
                with_empty_ambient_path(|| panic!("inner fails"));
            });
            assert!(caught.is_err());
            assert_eq!(
                crate::adapters::path_var(),
                Some(std::ffi::OsString::from("outer"))
            );
        });
        assert_eq!(crate::adapters::path_var(), std::env::var_os("PATH"));
    }

    #[test]
    fn cleanup_failure_is_recorded_and_drained() {
        let dir = temp_dir_unique("core-sabotage");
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

    #[test]
    fn slash_prefix_stays_under_temp_dir() {
        let dir = temp_dir_unique("user/.claude-work");
        assert_eq!(dir.parent(), Some(std::env::temp_dir().as_path()));
    }

    #[test]
    fn tmp_abs_returns_absolute_created_dir() {
        for dir in [tmp_abs("core-tmp-abs"), tmp_abs("core-tmp-abs")] {
            assert!(dir.is_absolute(), "tmp_abs must be absolute: {dir:?}");
            assert!(
                dir.exists() && dir.is_dir(),
                "tmp_abs must be created: {dir:?}"
            );
        }
        let s = tmp_abs_str("core-tmp-abs-str");
        assert!(
            Path::new(&s).is_absolute(),
            "tmp_abs_str must be absolute: {s}"
        );
        assert!(
            Path::new(&s).exists(),
            "tmp_abs_str dir must be created: {s}"
        );
    }
}
