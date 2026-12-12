//! Duct-backed process execution wrapper (PKG-01, PKG-05): explicit argv,
//! never a shell; env composed before spawn, bounded capture, timeout kill.

#![expect(
    clippy::excessive_nesting,
    reason = "intentional deep branching for redaction and version parsing"
)]

/// Shell metachars rejected in any superai-executed argument, command, or
/// locator; one list so a newly spelled bypass is fixed once.
pub(crate) const SHELL_METACHARS: &[&str] = &[
    "`", "$(", "${", "&&", "||", ";", "|", ">", "<", "&", "!", "\"", "'", "\n", "\r",
];

/// The first metachar `value` contains, if any.
pub(crate) fn shell_metachar_in(value: &str) -> Option<&'static str> {
    SHELL_METACHARS
        .iter()
        .copied()
        .find(|pat| value.contains(*pat))
}

/// True when `value` contains any shell metachar. Windows treats a backslash
/// as a path separator, so native-locator callers check it themselves.
pub(crate) fn contains_shell_metachars(value: &str) -> bool {
    shell_metachar_in(value).is_some()
}

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{PipeReader, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::PoisonError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::{CoreError, RedactedString};

/// Maximum combined stdout+stderr captured per command (1 MiB).
pub const MAX_OUTPUT_BYTES: usize = 1_048_576;

/// Default wall-clock timeout for process execution.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

// A killed or exited child that backgrounded a descendant still holds the
// capture pipes; the post-kill reap is grace-bounded so the orphan's
// lifetime never extends a probe past its budget.
const REAP_GRACE: Duration = Duration::from_millis(500);

// One read from a child's stream; crossing the cap overshoots by at most
// two of these, one per stream.
const READ_CHUNK: usize = 8 * 1024;

/// Flags whose following value is redacted; long-form only, since short
/// flags like `-p` alias to non-secret meanings across tools.
pub const REDACT_FLAGS: &[&str] = &[
    "--password",
    "--passwd",
    "--token",
    "--access-token",
    "--api-token",
    "--auth-token",
    "--refresh-token",
    "--api-key",
    "--apikey",
    "--secret",
    "--client-secret",
    "--key",
    "--private-key",
    "--ssh-key",
    "--passphrase",
    "--password-command",
    "--email",
    "--otp",
];

// Fragments matched against the upper-cased name of an env var whose value
// is then scrubbed like a flag value; `auth` is matched separately.
const REDACT_ENV_KEYS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "APIKEY",
    "PRIVATE_KEY",
    "PASSPHRASE",
    "PASSCOMMAND",
    "AUTHORIZATION",
    "OAUTH",
    "BEARER",
    "GH_",
    "CREDENTIAL",
    "ACCESS_KEY",
    "ACCESSKEY",
];

// A shorter value would take ordinary words out of the output far more
// often than it hides a secret.
const MIN_SCRUB_LEN: usize = 3;

/// Captured output of a completed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    /// Captured standard output (UTF-8 lossy).
    pub stdout: String,
    /// Captured standard error (UTF-8 lossy).
    pub stderr: String,
    /// Exit code if the process exited normally.
    pub exit_code: Option<i32>,
    /// Whether the process exited with code 0.
    pub success: bool,
}

impl ProcessOutput {
    /// Create a new output from components.
    pub fn new(stdout: String, stderr: String, exit_code: Option<i32>) -> Self {
        let success = exit_code.is_some_and(|c| c == 0);
        Self {
            stdout,
            stderr,
            exit_code,
            success,
        }
    }

    /// Return trimmed stdout.
    pub fn stdout_trimmed(&self) -> &str {
        self.stdout.trim()
    }
}

/// Options for [`run_command`].
#[derive(Debug, Clone)]
pub struct ExecuteOpts {
    /// Wall-clock timeout. `None` inherits [`DEFAULT_TIMEOUT`].
    pub timeout: Option<Duration>,
    /// Working directory for the child.
    pub cwd: Option<PathBuf>,
    /// Extra env vars to set; they survive `clear_env`, but a matching
    /// `env_remove` entry wins.
    pub env: Vec<(String, String)>,
    /// Env vars removed after the `env` additions are applied.
    pub env_remove: Vec<String>,
    /// Start the child from an empty environment instead of the inherited one.
    pub clear_env: bool,
    /// Combined byte cap on captured stdout+stderr; a child that crosses it
    /// is killed.
    pub output_limit: Option<usize>,
    /// Redact sensitive flag values, secret-named `env` entries and echoed
    /// credentials in error messages and output; inherited variables add none.
    pub redact: bool,
}

impl Default for ExecuteOpts {
    fn default() -> Self {
        Self {
            timeout: Some(DEFAULT_TIMEOUT),
            cwd: None,
            env: Vec::new(),
            env_remove: Vec::new(),
            clear_env: false,
            output_limit: Some(MAX_OUTPUT_BYTES),
            redact: false,
        }
    }
}

/// Redact sensitive flag values: a flag in `flags` redacts the following
/// arg, and `--flag=value` becomes `--flag=***`.
pub fn redact_args(args: &[String], flags: &[&str]) -> Vec<String> {
    let mut result = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            result.push("***".to_owned());
            redact_next = false;
            continue;
        }
        let mut handled = false;
        for flag in flags {
            // Borrow-compare instead of formatting `{flag}=` per pair.
            let Some(rest) = arg.strip_prefix(*flag).and_then(|r| r.strip_prefix('=')) else {
                continue;
            };
            if rest.is_empty() {
                redact_next = true;
                result.push(arg.clone());
            } else {
                result.push(format!("{flag}=***"));
            }
            handled = true;
            break;
        }
        if handled {
            continue;
        }
        if flags.contains(&arg.as_str()) {
            redact_next = true;
        }
        result.push(arg.clone());
    }
    result
}

/// Display a command with redacted args for logging.
pub fn display_command(executable: &str, args: &[String], redact: bool) -> String {
    let shown = if redact {
        redact_args(args, REDACT_FLAGS)
    } else {
        args.to_vec()
    };
    let mut out = executable.to_owned();
    for arg in shown {
        out.push(' ');
        out.push_str(&arg);
    }
    out
}

/// The flag values `redact_args` masks in `args` plus secret-named `env`
/// values, blank and too-short ones left out, longest first.
pub(crate) fn sensitive_values(args: &[String], env: &[(String, String)]) -> Vec<String> {
    let mut found: Vec<&str> = Vec::new();
    let mut takes_value = false;
    for arg in args {
        if takes_value {
            found.push(arg);
            takes_value = false;
            continue;
        }
        let inline = REDACT_FLAGS.iter().find_map(|flag| {
            arg.strip_prefix(*flag)
                .and_then(|rest| rest.strip_prefix('='))
        });
        match inline {
            // `--flag=` leaves the value to the next argument.
            Some("") => takes_value = true,
            Some(value) => found.push(value),
            None => takes_value = REDACT_FLAGS.contains(&arg.as_str()),
        }
    }
    for (name, value) in env {
        let upper = name.to_uppercase();
        if has_auth_fragment(upper.as_bytes())
            || REDACT_ENV_KEYS.iter().any(|key| upper.contains(key))
        {
            found.push(value);
        }
    }
    found.retain(|value| value.len() >= MIN_SCRUB_LEN && !value.trim().is_empty());
    found.sort_unstable();
    found.dedup();
    found.sort_by_key(|value| Reverse(value.len()));
    found.iter().map(|&value| value.to_owned()).collect()
}

/// Replace every `values` entry in `text` with the redaction placeholder.
pub(crate) fn scrub(mut text: String, values: &[String]) -> String {
    for value in values {
        if text.contains(value.as_str()) {
            text = text.replace(value.as_str(), RedactedString::placeholder());
        }
    }
    text
}

/// Key fragments whose `=` or `:` value in child output is masked under
/// `redact`, with `-` and `_` gone; `auth` is matched separately.
const ECHOED_KEY_FRAGMENTS: &[&str] = &[
    "PASSWORD",
    "PASSWD",
    "TOKEN",
    "SECRET",
    "APIKEY",
    "AUTHORIZATION",
    "OAUTH",
    "PASSPHRASE",
    "PRIVATEKEY",
    "ACCESSKEY",
    "CREDENTIAL",
    "OTP",
];

/// Scheme words kept in front of the credential in an echoed value.
const ECHOED_SCHEMES: &[&str] = &[
    "apikey",
    "basic",
    "bearer",
    "dpop",
    "negotiate",
    "oauth",
    "token",
];

/// Bound the key back-scan so a long line full of `:` or `=` stays linear.
const MAX_ECHOED_KEY_LEN: usize = 128;

fn token_end(bytes: &[u8], start: usize) -> usize {
    bytes
        .get(start..)
        .unwrap_or_default()
        .iter()
        .position(|b| b.is_ascii_whitespace() || b"\"',;".contains(b))
        .map_or(bytes.len(), |at| start + at)
}

fn is_space_or_quote(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == b'"' || byte == b'\''
}

/// The value from `at`, past whitespace and at most one opening quote: to
/// the closing quote when quoted, else to a delimiter or the line end.
fn value_span(bytes: &[u8], mut at: usize, to_line_end: bool) -> Option<(usize, usize)> {
    let line_end = bytes.trim_ascii_end().len();
    while matches!(bytes.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    let quote = match bytes.get(at) {
        Some(&quote @ (b'"' | b'\'')) => {
            at += 1;
            Some(quote)
        }
        _ => None,
    };
    if at >= line_end && quote.is_none() {
        return None;
    }
    let end = match quote {
        Some(quote) => (at..line_end)
            .find(|&i| bytes.get(i) == Some(&quote) && bytes.get(i.wrapping_sub(1)) != Some(&b'\\'))
            .unwrap_or(line_end),
        None if to_line_end => line_end,
        None => token_end(bytes, at),
    };
    Some((at, end))
}

fn position_from(bytes: &[u8], from: usize, wanted: impl Fn(u8) -> bool) -> Option<usize> {
    bytes
        .get(from..)
        .unwrap_or_default()
        .iter()
        .position(|b| wanted(*b))
        .map(|at| from + at)
}

/// The credential of the next URL, `scheme://userinfo@`, from `from`:
/// the password after `user:`, else the whole token-as-username userinfo.
fn url_credential(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut at = from;
    while let Some(colon) = position_from(bytes, at, |b| b == b':') {
        at = colon + 1;
        if bytes.get(at..at + 2) != Some(b"//") {
            continue;
        }
        let authority = at + 2;
        let end = position_from(bytes, authority, |b| {
            matches!(b, b'/' | b'?' | b'#') || is_space_or_quote(b)
        })
        .unwrap_or(bytes.len());
        let Some(auth) = bytes.get(authority..end) else {
            at = end;
            continue;
        };
        let Some(host_rel) = auth.iter().rposition(|&b| b == b'@') else {
            at = end;
            continue;
        };
        let host = authority + host_rel;
        let start = auth
            .get(..host_rel)
            .and_then(|userinfo| userinfo.iter().position(|&b| b == b':'))
            .map_or(authority, |sep_rel| authority + sep_rel + 1);
        if start < host {
            return Some((start, host));
        }
        at = end;
    }
    None
}

/// The token after the next `Bearer` or `Basic` from `from`.
fn scheme_token(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    (from..bytes.len()).find_map(|at| {
        let rest = bytes.get(at..)?;
        let word = [b"bearer".as_slice(), b"basic".as_slice()]
            .into_iter()
            .find(|word| {
                rest.get(..word.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(word))
            })?;
        let standalone = at == 0 || !bytes.get(at - 1).is_some_and(u8::is_ascii_alphanumeric);
        let after = at + word.len();
        if !standalone || !matches!(bytes.get(after), Some(b' ' | b'\t')) {
            return None;
        }
        value_span(bytes, after, false)
    })
}

/// The key with its `-` and `_` gone. Stripped once per key: matched from
/// every byte of the raw key, a fragment would rescan it for each start.
fn bare_key(key: &[u8]) -> Vec<u8> {
    key.iter()
        .copied()
        .filter(|&b| !matches!(b, b'-' | b'_'))
        .collect()
}

/// `fragment` occurs in the key [`bare_key`] gives, ASCII-case-insensitively.
fn key_holds(key: &[u8], fragment: &[u8]) -> bool {
    fragment.len() <= key.len()
        && key
            .windows(fragment.len())
            .any(|window| window.eq_ignore_ascii_case(fragment))
}

/// Whether the key carries an `auth` fragment: an `auth` not followed
/// by `o`, or an `authorization` or `oauth` substring, in any case.
fn has_auth_fragment(key: &[u8]) -> bool {
    key_holds(key, b"authorization")
        || key_holds(key, b"oauth")
        || key.windows(4).enumerate().any(|(at, window)| {
            window.eq_ignore_ascii_case(b"auth") && !matches!(key.get(at + 4), Some(b'o' | b'O'))
        })
}

/// The key before the `=` or `:` at `sep`, past a closing quote and
/// horizontal whitespace; `None` when no key precedes.
fn key_before(bytes: &[u8], sep: usize) -> Option<&[u8]> {
    let mut end = sep;
    let mut closed = false;
    while let Some(&b) = bytes.get(end.wrapping_sub(1)) {
        let is_quote = matches!(b, b'"' | b'\'');
        if !(matches!(b, b' ' | b'\t') || (is_quote && !closed)) {
            break;
        }
        closed |= is_quote;
        end -= 1;
    }
    let floor = end.saturating_sub(MAX_ECHOED_KEY_LEN);
    let start = (floor..end)
        .rev()
        .take_while(|&i| {
            bytes
                .get(i)
                .is_some_and(|b| !is_space_or_quote(*b) && !b",{([:=;})]&?".contains(b))
        })
        .last()?;
    bytes.get(start..end)
}

/// The value after the next secret-named `key=value` or `key: value` from
/// `from`, past a scheme word in front, which stays.
fn key_value(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    (from..bytes.len()).find_map(|sep| {
        let Some(&(b'=' | b':')) = bytes.get(sep) else {
            return None;
        };
        let raw_key = key_before(bytes, sep)?;
        let auth = has_auth_fragment(raw_key);
        let key = bare_key(raw_key);
        if !auth
            && !ECHOED_KEY_FRAGMENTS
                .iter()
                .any(|fragment| key_holds(&key, fragment.as_bytes()))
        {
            return None;
        }
        let (start, end) = value_span(bytes, sep + 1, true)?;
        let quoted = bytes
            .get(sep + 1..start)
            .is_some_and(|skipped| skipped.iter().any(|&b| matches!(b, b'"' | b'\'')));
        let word_end = token_end(bytes, start);
        let is_scheme = !quoted
            && ECHOED_SCHEMES.iter().any(|scheme| {
                bytes
                    .get(start..word_end)
                    .is_some_and(|word| word.eq_ignore_ascii_case(scheme.as_bytes()))
            });
        if !is_scheme {
            return Some((start, end));
        }
        value_span(bytes, word_end, true)
    })
}

/// Replace every span `find` admits with the placeholder, scanning on after
/// each; a span under [`MIN_SCRUB_LEN`] bytes stays.
fn mask_spans(line: &str, find: impl Fn(&[u8], usize) -> Option<(usize, usize)>) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let (mut copied, mut next) = (0, 0);
    while let Some((start, end)) = find(bytes, next) {
        let span = line.get(start..end).unwrap_or_default();
        if span != RedactedString::placeholder() && end.saturating_sub(start) >= MIN_SCRUB_LEN {
            out.push_str(line.get(copied..start).unwrap_or_default());
            out.push_str(RedactedString::placeholder());
            copied = end;
        }
        next = end;
    }
    out.push_str(line.get(copied..).unwrap_or_default());
    out
}

/// Mask the credentials a child echoes from its own files, which no argv or
/// env value names: a URL password, a `Bearer` or `Basic` token, a secret-named value.
pub(crate) fn scrub_echoed(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let line = mask_spans(line, url_credential);
            let line = mask_spans(&line, scheme_token);
            mask_spans(&line, key_value)
        })
        .collect()
}

/// [`scrub`] then [`scrub_echoed`]; with `redact` off `text` comes back as is.
pub(crate) fn scrub_stream(text: String, values: &[String], redact: bool) -> String {
    if !redact {
        return text;
    }
    scrub_echoed(&scrub(text, values))
}

/// Both captured streams, sensitive values of `args` and `env` replaced and
/// echoed credentials masked; with `redact` off they come back as captured.
fn scrub_output(
    stdout: String,
    stderr: String,
    args: &[String],
    env: &[(String, String)],
    redact: bool,
) -> (String, String) {
    if !redact {
        return (stdout, stderr);
    }
    let values = sensitive_values(args, env);
    (
        scrub_stream(stdout, &values, redact),
        scrub_stream(stderr, &values, redact),
    )
}

/// Fold ASCII a-z to A-Z across UTF-16 units; every other unit (non-ASCII,
/// surrogates) passes through. Pure so the Windows fold is tested everywhere.
#[cfg(any(windows, test))]
fn fold_wide_ascii_uppercase(units: &[u16]) -> Vec<u16> {
    units
        .iter()
        .map(|&u| match u {
            // 0x61..=0x7A is ASCII a-z; subtracting 0x20 folds it to A-Z.
            0x61..=0x7A => u - 0x20,
            _ => u,
        })
        .collect()
}

/// Canonical env-map key: Windows env names are ASCII-case-insensitive, so
/// fold them there; other platforms match exactly.
#[cfg(windows)]
fn env_map_key(name: &OsStr) -> OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = name.encode_wide().collect();
    OsString::from_wide(&fold_wide_ascii_uppercase(&wide))
}

#[cfg(not(windows))]
fn env_map_key(name: &OsStr) -> OsString {
    name.to_os_string()
}

/// Compose the child env: inherited (or empty when `clear_env`), then the
/// `env` additions, then `env_remove`, which wins on the same key.
fn compose_child_env(opts: &ExecuteOpts) -> BTreeMap<OsString, OsString> {
    let mut env: BTreeMap<OsString, OsString> = if opts.clear_env {
        BTreeMap::new()
    } else {
        std::env::vars_os()
            .map(|(k, v)| (env_map_key(&k), v))
            .collect()
    };
    for (key, val) in &opts.env {
        env.insert(env_map_key(OsStr::new(key)), OsString::from(val));
    }
    for key in &opts.env_remove {
        env.remove(&env_map_key(OsStr::new(key)));
    }
    env
}

fn child_path_var(opts: &ExecuteOpts) -> Option<OsString> {
    let path_key = env_map_key(OsStr::new("PATH"));
    let removed = opts
        .env_remove
        .iter()
        .any(|key| env_map_key(OsStr::new(key)) == path_key);
    if removed {
        return None;
    }
    if let Some((_, value)) = opts
        .env
        .iter()
        .rev()
        .find(|(key, _)| env_map_key(OsStr::new(key)) == path_key)
    {
        return Some(OsString::from(value));
    }
    if opts.clear_env {
        return None;
    }
    std::env::var_os("PATH")
}

/// Whether `path` names an executable file (unix demands the execute bit;
/// Windows tests existence only, matching the adapter PATH helpers).
fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|m| m.is_file())
    }
}

/// First PATH entry holding an executable `name` (`.exe` also probed on
/// Windows). Empty entries are skipped: POSIX reads them as the cwd.
fn first_path_match(path_var: &OsStr, name: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if is_executable_file(&exe) {
                return Some(exe);
            }
        }
    }
    None
}

fn resolve_executable(executable: &str, path_var: Option<&OsStr>) -> Result<PathBuf, CoreError> {
    let path = Path::new(executable);
    if path
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(CoreError::Validation {
            field: "executable".to_owned(),
            reason: format!(
                "executable `{executable}` must not resolve relative to the working directory"
            ),
        });
    }
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    if executable.contains('/') || executable.contains('\\') {
        return Err(CoreError::Validation {
            field: "executable".to_owned(),
            reason: format!(
                "executable `{executable}` must not resolve relative to the working directory"
            ),
        });
    }
    let path_var = path_var.ok_or_else(|| CoreError::BinaryDetection {
        binary: executable.to_owned(),
        reason: "PATH is not set; refusing to guess a search path for a bare name".to_owned(),
    })?;
    first_path_match(path_var, executable).ok_or_else(|| CoreError::BinaryDetection {
        binary: executable.to_owned(),
        reason: format!(
            "`{executable}` not found on PATH (first match; the working directory is never searched)"
        ),
    })
}

/// Run a command with explicit argv (no shell), bounded capture, timeout,
/// redaction. Env: inherited (or empty), additions, then `env_remove` wins.
pub fn run_command(
    executable: &str,
    args: &[String],
    opts: &ExecuteOpts,
) -> Result<ProcessOutput, CoreError> {
    if executable.is_empty() {
        return Err(CoreError::Validation {
            field: "executable".to_owned(),
            reason: "executable must not be empty".to_owned(),
        });
    }
    if executable.contains('\0') {
        return Err(CoreError::Validation {
            field: "executable".to_owned(),
            reason: "executable must not contain NUL".to_owned(),
        });
    }
    for (index, arg) in args.iter().enumerate() {
        if arg.contains('\0') {
            // Under redaction the argument may be the secret itself.
            let reason = if opts.redact {
                format!("argument at index {index} must not contain NUL")
            } else {
                format!("arg must not contain NUL: `{arg}`")
            };
            return Err(CoreError::Validation {
                field: "arg".to_owned(),
                reason,
            });
        }
    }

    // Bare names resolve against the child's PATH, which only differs from
    // the ambient one when the opts touch it.
    let path_var = child_path_var(opts);
    let resolved = resolve_executable(executable, path_var.as_deref())?;

    let mut cmd = duct::cmd(resolved.as_os_str(), args);

    if let Some(cwd) = opts.cwd.as_ref() {
        cmd = cmd.dir(cwd);
    }

    // Duct's env wraps apply in reverse build order; one composed map is
    // its only env input so compose_child_env decides precedence.
    if opts.clear_env || !opts.env.is_empty() || !opts.env_remove.is_empty() {
        cmd = cmd.full_env(compose_child_env(opts));
    }

    let timeout = opts.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let limit = opts.output_limit.unwrap_or(MAX_OUTPUT_BYTES);
    let display = display_command(executable, args, opts.redact);
    let (stdout_raw, stderr_raw, exit_code) =
        run_capped(&cmd, executable, &display, timeout, limit)?;

    let stdout = String::from_utf8_lossy(&stdout_raw).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_raw).into_owned();
    let (stdout, stderr) = scrub_output(stdout, stderr, args, &opts.env, opts.redact);

    Ok(ProcessOutput::new(stdout, stderr, exit_code))
}

/// Seam for running child processes with explicit argv and bounded options.
pub trait ProcessRunner: Send + Sync + std::fmt::Debug {
    /// Run `executable` with `args` under `opts`.
    fn run(
        &self,
        executable: &str,
        args: &[String],
        opts: &ExecuteOpts,
    ) -> Result<ProcessOutput, CoreError>;
}

/// Production [`ProcessRunner`] backed by [`run_command`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProcessRunner;

impl ProcessRunner for SystemProcessRunner {
    fn run(
        &self,
        executable: &str,
        args: &[String],
        opts: &ExecuteOpts,
    ) -> Result<ProcessOutput, CoreError> {
        run_command(executable, args, opts)
    }
}

/// One byte tally for both output streams of a child. The reader that
/// pushes it past `limit` kills the child at once; the main thread reaps.
struct OutputCap {
    handle: duct::Handle,
    limit: usize,
    bytes: AtomicUsize,
    kill_refused: Mutex<Option<std::io::Error>>,
}

impl OutputCap {
    /// Charge `n` read bytes; true when this read pushed the total past
    /// the cap, which kills the child.
    fn charge(&self, n: usize) -> bool {
        let prev = self.bytes.fetch_add(n, Ordering::AcqRel);
        if prev.saturating_add(n) > self.limit {
            self.stop_child();
            true
        } else {
            false
        }
    }

    /// The tally decides: it never shrinks, so past `limit` means crossed.
    fn over_limit(&self) -> bool {
        self.bytes.load(Ordering::Acquire) > self.limit
    }

    /// Kill the child from whichever reader crossed; a refusal is kept for
    /// the main thread, the only one that can report it.
    fn stop_child(&self) {
        if let Err(e) = self.handle.kill() {
            *self
                .kill_refused
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(e);
        }
    }

    /// The cap error, after a bounded reap; a refused kill or a reap that
    /// did not confirm the child gone is appended to the reason.
    fn exceeded(&self, executable: &str, display: &str) -> CoreError {
        let kill_note = match self
            .kill_refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            Some(e) => format!(" (kill failed: {e})"),
            None => String::new(),
        };
        let wait_note = match self.handle.wait_timeout(REAP_GRACE) {
            Ok(Some(_)) => String::new(),
            Ok(None) => " (child not reaped; abandoned)".to_owned(),
            Err(e) => format!(" (wait failed: {e})"),
        };
        CoreError::Verification {
            path: PathBuf::from(executable),
            kind: "output_limit".to_owned(),
            reason: format!(
                "command output limit exceeded: `{display}` (limit: {} bytes, observed: {} bytes){kill_note}{wait_note}",
                self.limit,
                self.bytes.load(Ordering::Acquire)
            ),
        }
    }
}

/// How one stream ended under the cap.
enum StreamEnd {
    /// EOF, with the bytes that stayed under the cap.
    Eof(Vec<u8>),
    /// The cap was crossed: the child is killed and nothing is kept.
    Crossed,
}

/// Read `stream` in bounded chunks and keep what stays under the cap; a
/// read-to-end would buffer a newline-free flood until memory runs out.
fn read_under_cap(stream: &mut PipeReader, cap: &OutputCap) -> std::io::Result<StreamEnd> {
    let mut retained = Vec::new();
    let mut buf = [0u8; READ_CHUNK];
    loop {
        if cap.over_limit() {
            return Ok(StreamEnd::Crossed);
        }
        let n = match stream.read(&mut buf) {
            Ok(0) => return Ok(StreamEnd::Eof(retained)),
            Ok(n) => n,
            Err(e) => return Err(e),
        };
        if cap.charge(n) {
            return Ok(StreamEnd::Crossed);
        }
        retained.extend(buf.iter().take(n).copied());
    }
}

/// Drain one stream on its own thread and report how it ended.
fn spawn_reader(
    mut stream: PipeReader,
    cap: Arc<OutputCap>,
) -> Receiver<std::io::Result<StreamEnd>> {
    let (tx, rx) = mpsc::channel();
    // The send Result is the thread's value: once the main thread has
    // returned a cap or timeout error, its receiver is gone by design.
    std::thread::spawn(move || tx.send(read_under_cap(&mut stream, &cap)));
    rx
}

/// One reader's bytes, or `None` when it stopped at the cap, is still
/// reading at `deadline` behind a pipe-holding descendant, or died.
fn take_stream(
    reader: &Receiver<std::io::Result<StreamEnd>>,
    deadline: std::time::Instant,
) -> std::io::Result<Option<Vec<u8>>> {
    match reader.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        Ok(Ok(StreamEnd::Eof(bytes))) => Ok(Some(bytes)),
        Ok(Err(e)) => Err(e),
        Ok(Ok(StreamEnd::Crossed))
        | Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => Ok(None),
    }
}

/// Without `pipe2` a concurrent spawn can inherit a write end and hold off EOF
/// for good. Every direct spawn takes this lock; `DuctRunner` has its own lock.
pub(crate) fn spawn_under_pipe_lock<T>(spawn: impl FnOnce() -> T) -> T {
    #[cfg(any(target_os = "macos", target_os = "aix", target_os = "haiku"))]
    {
        static PIPE_SPAWN_LOCK: Mutex<()> = Mutex::new(());
        let _guard = PIPE_SPAWN_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        spawn()
    }
    #[cfg(not(any(target_os = "macos", target_os = "aix", target_os = "haiku")))]
    {
        spawn()
    }
}

#[cfg(test)]
const BUSY_RETRIES: u32 = 16;
#[cfg(not(test))]
const BUSY_RETRIES: u32 = 0;

/// Run `start`. In tests `Text file busy` gets more tries: another test's
/// fork copies the handle on an executable just written and run.
pub(crate) fn retrying_busy<T>(start: impl Fn() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut retries = BUSY_RETRIES;
    let mut delay = Duration::from_millis(1);
    loop {
        let started = start();
        if !is_text_file_busy(started.as_ref().err()) || retries == 0 {
            return started;
        }
        retries -= 1;
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(64));
    }
}

/// `ETXTBSY`, the same number on every unix target this crate builds for.
#[cfg(unix)]
fn is_text_file_busy(error: Option<&std::io::Error>) -> bool {
    error.is_some_and(|e| e.raw_os_error() == Some(26))
}

#[cfg(not(unix))]
fn is_text_file_busy(_: Option<&std::io::Error>) -> bool {
    false
}

/// Start `cmd` with both output streams on pipes this process reads; the
/// returned cap owns the child.
fn start_captured(
    cmd: &duct::Expression,
    executable: &str,
    display: &str,
    limit: usize,
) -> Result<(Arc<OutputCap>, PipeReader, PipeReader), CoreError> {
    spawn_under_pipe_lock(|| {
        let open_pipe = |stream: &str| {
            std::io::pipe().map_err(|e| CoreError::BinaryDetection {
                binary: executable.to_owned(),
                reason: format!("failed to spawn `{display}`: {stream} pipe: {e}"),
            })
        };
        let (stdout, out_tx) = open_pipe("stdout")?;
        let (stderr, err_tx) = open_pipe("stderr")?;
        let handle = {
            // Scoped so the parent holds no write end once the child runs.
            retrying_busy(|| {
                cmd.stdin_null()
                    .stdout_file(out_tx.try_clone()?)
                    .stderr_file(err_tx.try_clone()?)
                    .unchecked()
                    .start()
            })
            .map_err(|e| CoreError::BinaryDetection {
                binary: executable.to_owned(),
                reason: format!("failed to spawn `{display}`: {e}"),
            })?
        };
        let cap = OutputCap {
            handle,
            limit,
            bytes: AtomicUsize::new(0),
            kill_refused: Mutex::new(None),
        };
        Ok((Arc::new(cap), stdout, stderr))
    })
}

/// Run `cmd` under `timeout` and the output cap `limit`; returns the raw
/// streams and the exit code.
fn run_capped(
    cmd: &duct::Expression,
    executable: &str,
    display: &str,
    timeout: Duration,
    limit: usize,
) -> Result<(Vec<u8>, Vec<u8>, Option<i32>), CoreError> {
    let (cap, out_pipe, err_pipe) = start_captured(cmd, executable, display, limit)?;
    let handle = &cap.handle;
    let stdout = spawn_reader(out_pipe, Arc::clone(&cap));
    let stderr = spawn_reader(err_pipe, Arc::clone(&cap));

    let deadline = std::time::Instant::now() + timeout;
    let waited = handle.wait_deadline(deadline);
    // The cap is read first: a reader's kill can end the wait on the very
    // deadline, and that is the cap crossing, not a timeout.
    if cap.over_limit() {
        return Err(cap.exceeded(executable, display));
    }
    let output = match waited {
        Ok(Some(output)) => output,
        Ok(None) => {
            let kill_err = handle.kill().err();
            let (wait_note, include_kill_note) = match handle.wait_timeout(REAP_GRACE) {
                Ok(Some(_)) => (String::new(), true),
                Ok(None) => {
                    // NotFound means the child already exited, so the pipe
                    // holder is a descendant; any other kill failure leaves
                    // the child itself alive and holding the pipe.
                    let keep_kill_note = kill_err
                        .as_ref()
                        .is_some_and(|e| e.kind() != std::io::ErrorKind::NotFound);
                    (
                        " (descendant still holds the pipes; abandoned)".to_owned(),
                        keep_kill_note,
                    )
                }
                Err(e) => (format!(" (wait failed: {e})"), true),
            };
            let kill_note = match (&kill_err, include_kill_note) {
                (Some(e), true) => format!(" (kill failed: {e})"),
                _ => String::new(),
            };
            let reason = format!(
                "command timed out after {}s: `{display}`{kill_note}{wait_note}",
                timeout.as_secs()
            );
            return Err(CoreError::BinaryDetection {
                binary: executable.to_owned(),
                reason,
            });
        }
        Err(e) => {
            return Err(CoreError::BinaryDetection {
                binary: executable.to_owned(),
                reason: format!("failed to wait for `{display}`: {e}"),
            });
        }
    };

    let streams = take_stream(&stdout, deadline)
        .and_then(|stdout| take_stream(&stderr, deadline).map(|stderr| (stdout, stderr)));
    let streams = match streams {
        Ok(streams) => streams,
        Err(e) => {
            return Err(CoreError::BinaryDetection {
                binary: executable.to_owned(),
                reason: format!("failed to wait for `{display}`: {e}"),
            });
        }
    };
    // A reader that crossed the cap delivers nothing, and one still reading
    // at the deadline means a descendant holds its pipe.
    if cap.over_limit() {
        return Err(cap.exceeded(executable, display));
    }
    let (Some(stdout_raw), Some(stderr_raw)) = streams else {
        return Err(CoreError::BinaryDetection {
            binary: executable.to_owned(),
            reason: format!(
                "command timed out after {}s: `{display}` (descendant still holds the pipes; abandoned)",
                timeout.as_secs()
            ),
        });
    };
    Ok((stdout_raw, stderr_raw, output.status.code()))
}

/// Run a version probe and parse the first version-like token; `None` on
/// non-zero exit or empty output.
pub fn run_version_probe(executable: &str, args: &[String], opts: &ExecuteOpts) -> Option<String> {
    let output = run_command(executable, args, opts).ok()?;
    if !output.success {
        return None;
    }
    let combined = if output.stdout.trim().is_empty() {
        output.stderr
    } else {
        output.stdout
    };
    extract_version(&combined)
}

/// Strip ANSI escapes (CSI/OSC): hostile version output must not hide or
/// inject content in the extracted version.
fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if n.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' && chars.peek().copied() == Some('\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\x07' {
            out.push(c);
        }
    }
    out
}

/// Extract the first `X.Y.Z`/`vX.Y.Z` token; falls back to the first
/// non-empty line trimmed to 64 chars.
pub fn extract_version(text: &str) -> Option<String> {
    let stripped = strip_ansi_escapes(text);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return None;
    }
    for token in trimmed.split_whitespace() {
        let candidate = token
            .trim_start_matches('v')
            .trim_matches(|c: char| c == ',' || c == ')');
        if candidate.chars().any(|c| c == '.') {
            let has_digit = candidate.chars().any(|c| c.is_ascii_digit());
            let has_dot = candidate.contains('.');
            if has_digit && has_dot {
                let cleaned = candidate
                    .trim_matches(|c: char| {
                        !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '+'
                    })
                    .to_owned();
                if !cleaned.is_empty() {
                    // The 64 bound is BYTES, not chars, and the cut must
                    // back off to a UTF-8 char boundary.
                    let bounded = if cleaned.len() > 64 {
                        let mut end = 64;
                        while end > 0 && !cleaned.is_char_boundary(end) {
                            end -= 1;
                        }
                        cleaned.get(0..end).unwrap_or_default().to_owned()
                    } else {
                        cleaned
                    };
                    return Some(bounded);
                }
            }
        }
    }
    for line in trimmed.lines() {
        let l = line.trim();
        if !l.is_empty() {
            let out = if l.len() > 64 {
                // Respect UTF-8 char boundaries when truncating
                let mut end = 64;
                while end > 0 && !l.is_char_boundary(end) {
                    end -= 1;
                }
                l.get(0..end).unwrap_or(l).to_owned()
            } else {
                l.to_owned()
            };
            return Some(out);
        }
    }
    None
}

/// Recording [`ProcessRunner`] for unit tests.
#[cfg(test)]
pub(crate) mod fake_runner {
    use std::sync::{Arc, Mutex, PoisonError};

    use super::{ExecuteOpts, ProcessOutput, ProcessRunner};
    use crate::error::CoreError;

    /// One invocation recorded by a [`FakeRunner`].
    #[derive(Debug, Clone)]
    pub(crate) struct RecordedCall {
        pub(crate) executable: String,
        pub(crate) args: Vec<String>,
        pub(crate) opts: ExecuteOpts,
    }

    #[derive(Debug)]
    struct Expectation {
        executable: String,
        args: Vec<String>,
        opts: ExecuteOpts,
        response: Result<ProcessOutput, CoreError>,
    }

    #[derive(Debug, Default)]
    struct State {
        expectations: Vec<Expectation>,
        calls: Vec<RecordedCall>,
    }

    /// Test runner returning registered responses and recording every call.
    /// Clones share state so calls remain inspectable after handing the runner away.
    #[derive(Debug, Default)]
    pub(crate) struct FakeRunner {
        state: Arc<Mutex<State>>,
    }

    impl Clone for FakeRunner {
        fn clone(&self) -> Self {
            Self {
                state: Arc::clone(&self.state),
            }
        }
    }

    impl FakeRunner {
        /// Empty fake runner with no registered responses.
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Register one response for a matching call, consumed on first match.
        pub(crate) fn expect(
            &self,
            executable: impl Into<String>,
            args: impl IntoIterator<Item = impl Into<String>>,
            opts: ExecuteOpts,
            response: Result<ProcessOutput, CoreError>,
        ) -> &Self {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.expectations.push(Expectation {
                executable: executable.into(),
                args: args.into_iter().map(Into::into).collect(),
                opts,
                response,
            });
            self
        }

        /// Snapshot of every call recorded so far, in order.
        pub(crate) fn calls(&self) -> Vec<RecordedCall> {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .calls
                .clone()
        }
    }

    /// Match call identity while ignoring runtime policy fields (`timeout`, `output_limit`).
    fn matches_call(
        expected: &Expectation,
        executable: &str,
        args: &[String],
        opts: &ExecuteOpts,
    ) -> bool {
        expected.executable == executable
            && expected.args == args
            && expected.opts.cwd == opts.cwd
            && expected.opts.env == opts.env
            && expected.opts.env_remove == opts.env_remove
            && expected.opts.clear_env == opts.clear_env
            && expected.opts.redact == opts.redact
    }

    impl ProcessRunner for FakeRunner {
        fn run(
            &self,
            executable: &str,
            args: &[String],
            opts: &ExecuteOpts,
        ) -> Result<ProcessOutput, CoreError> {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.calls.push(RecordedCall {
                executable: executable.to_owned(),
                args: args.to_vec(),
                opts: opts.clone(),
            });
            if let Some(pos) = state
                .expectations
                .iter()
                .position(|exp| matches_call(exp, executable, args, opts))
            {
                return state.expectations.remove(pos).response;
            }
            // Match `run_command`'s absent-executable error so manager probes
            // treat unmatched calls as absent rather than fabricating hits.
            Err(CoreError::BinaryDetection {
                binary: executable.to_owned(),
                reason: format!("`{executable}` not found on PATH (unmatched fake call)"),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_flags_inline_and_next_arg() {
        let args = vec![
            "--token".to_owned(),
            "secret123".to_owned(),
            "--verbose".to_owned(),
            "--api-key= hunter2".to_owned(),
            "--api-key=hunter3".to_owned(),
        ];
        let redacted = redact_args(&args, REDACT_FLAGS);
        assert_eq!(redacted.get(1).map(String::as_str), Some("***"));
        // "--api-key= hunter2" has an empty inline value (leading space),
        // so it is kept as-is; only the filled form redacts inline.
        assert_eq!(redacted.get(4).map(String::as_str), Some("--api-key=***"));
    }

    #[test]
    fn display_command_redacts_when_requested() {
        let args = vec!["--token".to_owned(), "abc".to_owned(), "other".to_owned()];
        let shown = display_command("prog", &args, true);
        assert!(shown.contains("***"), "should redact: {shown}");
        assert!(!shown.contains("abc"), "secret leaked: {shown}");
        let plain = display_command("prog", &args, false);
        assert!(plain.contains("abc"));
    }

    #[test]
    fn extract_version_finds_semver() {
        assert_eq!(
            extract_version("claude-code 1.2.3 (build)").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            extract_version("v2.0.0-beta.1").as_deref(),
            Some("2.0.0-beta.1")
        );
        assert_eq!(extract_version("version: 0.1.0").as_deref(), Some("0.1.0"));
    }

    #[test]
    fn extract_version_fallback_truncates() {
        let v = extract_version(&"a".repeat(100)).unwrap();
        assert_eq!(v.len(), 64);
        // 64 bytes lands mid-é (6 bytes per "café-"); the cut backs off to
        // the previous boundary at 63.
        let unicode = extract_version(&"café-".repeat(20)).unwrap();
        assert_eq!(unicode.len(), 63);
    }

    #[test]
    fn extract_version_semver_bound_is_bytes_not_chars() {
        // A multi-byte semver-shaped token must be bounded to 64 BYTES, not
        // 64 chars (found by the QAL-04 detection fuzz family).
        let token = "1.2.3-β".repeat(30); // 8 bytes per rep, 240 bytes, 210 chars
        let text = format!("tool {token}");
        let v = extract_version(&text)
            .unwrap_or_else(|| panic!("semver-shaped token must be extracted: {text:?}"));
        assert!(
            v.len() <= 64,
            "extracted version must be byte-bounded, got {} bytes: {v:?}",
            v.len()
        );
    }

    #[test]
    fn run_command_echo_smoke() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            output_limit: Some(1024 * 1024),
            ..Default::default()
        };
        let out = run_command("echo", &["hello".to_owned()], &opts).unwrap();
        assert!(out.success);
        assert_eq!(out.stdout_trimmed(), "hello");
        assert_eq!(out.exit_code, Some(0));
    }

    #[test]
    fn run_command_rejects_empty_executable() {
        let opts = ExecuteOpts::default();
        let err = run_command("", &[], &opts).unwrap_err();
        assert!(format!("{err}").contains("executable must not be empty"));
    }

    #[test]
    fn run_command_bounded_capture_enforced() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            output_limit: Some(10),
            ..Default::default()
        };
        let large = "x".repeat(100);
        let err = run_command("echo", &[large], &opts).unwrap_err();
        assert!(format!("{err}").contains("output limit exceeded"));
    }

    /// Run a child that records its pid, floods stdout from a SIGPIPE-ignoring
    /// subshell (a plain flood dies of it once the readers stop), then sleeps a minute.
    #[cfg(unix)]
    fn run_flooding_child() -> (CoreError, PathBuf) {
        let pid_file = crate::test_util::temp_dir_unique("output-cap").join("pid");
        let script = format!(
            "echo $$ > '{}'; (trap '' PIPE; i=0; while [ $i -lt 5000 ]; do printf {}; i=$((i+1)); done) 2>/dev/null; sleep 60",
            pid_file.display(),
            "x".repeat(64)
        );
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(30)),
            output_limit: Some(64 * 1024),
            ..Default::default()
        };
        let err = run_command("/bin/sh", &["-c".to_owned(), script], &opts).unwrap_err();
        (err, pid_file)
    }

    #[test]
    #[cfg(unix)]
    fn run_command_stops_a_flooding_child_at_the_cap() {
        let start = std::time::Instant::now();
        let (err, _) = run_flooding_child();
        let elapsed = start.elapsed();
        let CoreError::Verification { kind, reason, .. } = &err else {
            panic!("expected the output cap, got {err}")
        };
        assert_eq!(kind, "output_limit");
        assert!(
            elapsed < Duration::from_secs(10),
            "the cap, not the timeout, must end the run; took {elapsed:?}"
        );
        let observed = reason
            .rsplit("observed: ")
            .next()
            .and_then(|tail| tail.split(' ').next())
            .and_then(|count| count.parse::<usize>().ok())
            .unwrap_or_else(|| panic!("no byte count in: {reason}"));
        assert!(
            observed <= 64 * 1024 + 2 * READ_CHUNK,
            "the flood ran on past the cap: {reason}"
        );
    }

    /// A killed child that was not reaped would still have a `/proc` entry.
    #[test]
    #[cfg(target_os = "linux")]
    fn run_command_leaves_no_flooding_child_behind() {
        let (err, pid_file) = run_flooding_child();
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap_or_else(|e| panic!("the child never wrote its pid: {e}"));
        assert!(
            !Path::new(&format!("/proc/{}", pid.trim())).exists(),
            "child {} outlived the cap: {err}",
            pid.trim()
        );
    }

    /// Three KiB on each side stay under a 4 KiB cap alone, so only the one
    /// tally for both can cut the child before it sleeps past the timeout.
    #[test]
    #[cfg(unix)]
    fn run_command_output_cap_counts_both_streams_together() {
        // exec makes the sleep the child itself, so the kill leaves no orphan.
        let script = format!(
            "printf %s {}; printf %s {} >&2; exec sleep 60",
            "o".repeat(3 * 1024),
            "e".repeat(3 * 1024)
        );
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(30)),
            output_limit: Some(4 * 1024),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        let err = run_command("/bin/sh", &["-c".to_owned(), script], &opts).unwrap_err();
        let elapsed = start.elapsed();
        let CoreError::Verification { kind, .. } = &err else {
            panic!("expected the output cap, got {err}")
        };
        assert_eq!(kind, "output_limit");
        assert!(
            elapsed < Duration::from_secs(10),
            "the cap, not the timeout, must end the run; took {elapsed:?}"
        );
    }

    /// Output a descendant writes after the child's clean exit is still
    /// output: the cap holds, and partial output is never a result.
    #[test]
    #[cfg(unix)]
    fn run_command_caps_output_a_descendant_writes_after_the_child_exits() {
        let script = format!("(sleep 0.3; printf {} ) & echo hi", "x".repeat(200));
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            output_limit: Some(10),
            ..Default::default()
        };
        let err = run_command("/bin/sh", &["-c".to_owned(), script], &opts).unwrap_err();
        let CoreError::Verification { kind, .. } = &err else {
            panic!("expected the output cap, got {err}")
        };
        assert_eq!(kind, "output_limit");
    }

    /// A descendant that closes the pipe before the deadline is collected
    /// rather than abandoned, and the child's own exit status stands.
    #[test]
    #[cfg(unix)]
    fn run_command_collects_output_a_short_lived_descendant_writes() {
        let script = "(sleep 0.3; echo late) & echo hi".to_owned();
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let out = run_command("/bin/sh", &["-c".to_owned(), script], &opts).unwrap();
        assert!(out.success, "the child itself exited cleanly: {out:?}");
        assert_eq!(out.stdout, "hi\nlate\n");
    }

    #[test]
    #[cfg(unix)]
    fn run_command_captures_both_streams_apart() {
        // Eight bytes in total: exactly at the cap passes, with all of it.
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            output_limit: Some(8),
            ..Default::default()
        };
        let script = "echo out; echo err >&2".to_owned();
        let out = run_command("/bin/sh", &["-c".to_owned(), script], &opts).unwrap();
        assert_eq!(out.stdout, "out\n");
        assert_eq!(out.stderr, "err\n");
    }

    #[test]
    fn run_command_no_shell_interpolation() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let token = "$(whoami) && echo pwned | cat".to_owned();
        let out = run_command("echo", std::slice::from_ref(&token), &opts).unwrap();
        assert!(out.success);
        assert_eq!(out.stdout_trimmed(), token);
    }

    #[test]
    fn run_command_timeout_kills() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_millis(200)),
            ..Default::default()
        };
        let err = run_command("sleep", &["2".to_owned()], &opts).unwrap_err();
        assert!(format!("{err}").contains("timed out"));
    }

    /// A child that backgrounds a descendant holds the capture pipes past
    /// its own exit; the timeout must bound wall time at the orphan's
    /// expense, not the other way around.
    #[test]
    #[cfg(unix)]
    fn run_command_timeout_bounds_orphan_pipe_holders() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_millis(300)),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        let script = "sleep 5 & echo hi".to_owned();
        let err = run_command("/bin/sh", &["-c".to_owned(), script], &opts).unwrap_err();
        let text = format!("{err}");
        let elapsed = start.elapsed();
        assert!(
            text.contains("timed out"),
            "expected a timeout refusal, got: {err}"
        );
        assert!(
            text.contains("abandoned"),
            "the pipe-hold cause must lead the message, got: {err}"
        );
        // The child exits before the kill lands (NotFound), so the doomed
        // kill must not be blamed ahead of the abandonment note.
        assert!(
            !text.contains("kill failed"),
            "an already-dead child's kill failure is noise, got: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "wall time must be bounded near the budget, took {elapsed:?}"
        );
    }

    /// Probes never need stdin: a child that would prompt gets EOF instead of
    /// the parent's terminal.
    #[test]
    #[cfg(target_os = "linux")]
    fn run_command_gives_the_child_a_null_stdin() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let script = "printf 'stdin=%s' \"$(readlink /proc/self/fd/0)\"".to_owned();
        let out = run_command("/bin/sh", &["-c".to_owned(), script], &opts).unwrap();
        assert!(
            out.stdout.contains("stdin=/dev/null"),
            "the child must observe a null stdin, got: {}",
            out.stdout
        );
    }

    #[test]
    #[cfg(unix)]
    fn run_command_env_remove_drops_variable_from_child() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            env: vec![
                ("SUPERAI_TEST_KEEP".to_owned(), "yes".to_owned()),
                // Injected so the drop is provable even with no ambient HOME.
                ("HOME".to_owned(), "must-not-reach-child".to_owned()),
            ],
            env_remove: vec!["HOME".to_owned()],
            ..Default::default()
        };
        // /bin/sh -c prints one marker per pinned fact; BSD printenv rejects
        // multiple operands, so env inspection must not lean on it.
        let script = "if [ -z \"${HOME+x}\" ]; then echo home-dropped; fi; \
                      if [ -n \"${SUPERAI_TEST_KEEP+x}\" ]; then echo keep=${SUPERAI_TEST_KEEP}; fi";
        let out = run_command("/bin/sh", &["-c".to_owned(), script.to_owned()], &opts).unwrap();
        assert_eq!(
            out.stdout, "home-dropped\nkeep=yes\n",
            "HOME must be removed while the other addition reaches the child"
        );
    }

    #[test]
    fn fold_wide_ascii_uppercase_folds_ascii_only() {
        // Windows env keys match ASCII-case-insensitively: both spellings of
        // one name must fold to a single key.
        let lower: Vec<u16> = "path".encode_utf16().collect();
        let upper: Vec<u16> = "PATH".encode_utf16().collect();
        assert_eq!(
            fold_wide_ascii_uppercase(&lower),
            fold_wide_ascii_uppercase(&upper)
        );
        // Non-ASCII units (latin-1, CJK, a lone surrogate) pass through.
        assert_eq!(
            fold_wide_ascii_uppercase(&[0xE9, 0x4E2D, 0xD83D, 0x30]),
            vec![0xE9, 0x4E2D, 0xD83D, 0x30]
        );
    }

    #[test]
    fn compose_child_env_clear_start_adds_then_removes() {
        let opts = ExecuteOpts {
            env: vec![
                ("SUPERAI_TEST_DUP".to_owned(), "leaked".to_owned()),
                ("SUPERAI_TEST_ADD".to_owned(), "kept".to_owned()),
            ],
            env_remove: vec!["SUPERAI_TEST_DUP".to_owned()],
            clear_env: true,
            ..Default::default()
        };
        let env = compose_child_env(&opts);
        assert_eq!(
            env.get(OsStr::new("SUPERAI_TEST_ADD")),
            Some(&OsString::from("kept"))
        );
        assert!(
            !env.contains_key(OsStr::new("SUPERAI_TEST_DUP")),
            "env_remove must beat an env addition on the same key"
        );
    }

    #[test]
    #[cfg(unix)]
    fn run_command_env_additions_survive_clear_env() {
        // End-to-end pin: additions survive clear_env, env_remove wins on a
        // same key. sh fabricates PATH at startup, so the PATH pin uses printenv.
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            env: vec![
                ("SUPERAI_TEST_DUP".to_owned(), "leaked".to_owned()),
                ("SUPERAI_TEST_ADD".to_owned(), "reaches-child".to_owned()),
            ],
            env_remove: vec!["SUPERAI_TEST_DUP".to_owned()],
            clear_env: true,
            ..Default::default()
        };
        let script = "if [ -n \"${SUPERAI_TEST_ADD+x}\" ]; then echo add=${SUPERAI_TEST_ADD}; fi; \
                      if [ -z \"${SUPERAI_TEST_DUP+x}\" ]; then echo dup-removed; fi";
        let out = run_command("/bin/sh", &["-c".to_owned(), script.to_owned()], &opts).unwrap();
        assert_eq!(
            out.stdout, "add=reaches-child\ndup-removed\n",
            "addition must survive clear_env and same-key removal must win"
        );
        // Bare `printenv` would need the ambient PATH this fix refuses to
        // leak, so resolve it absolutely from the test runner's PATH.
        let ambient = std::env::var_os("PATH").expect("the test runner provides PATH");
        let printenv = std::env::split_paths(&ambient)
            .map(|dir| dir.join("printenv"))
            .find(|candidate| candidate.is_file())
            .expect("printenv on the test runner PATH");
        let printenv = printenv.to_string_lossy().into_owned();
        let out = run_command(&printenv, &["PATH".to_owned()], &opts).unwrap();
        assert!(
            out.stdout.is_empty(),
            "inherited PATH must stay cleared, got {:?}",
            out.stdout
        );
    }

    #[test]
    #[cfg(unix)]
    fn run_command_inherits_ambient_env_when_clear_env_false() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            env: vec![("SUPERAI_TEST_KEEP".to_owned(), "yes".to_owned())],
            ..Default::default()
        };
        let script =
            "if [ -n \"${SUPERAI_TEST_KEEP+x}\" ]; then echo keep=${SUPERAI_TEST_KEEP}; fi";
        let out = run_command("/bin/sh", &["-c".to_owned(), script.to_owned()], &opts).unwrap();
        assert_eq!(
            out.stdout, "keep=yes\n",
            "the addition must reach the child"
        );
        // printenv (not a shell probe: sh fabricates PATH) proves the
        // ambient PATH VALUE reached the child env unchanged.
        let ambient = std::env::var_os("PATH").expect("the test runner provides PATH");
        let out = run_command("printenv", &["PATH".to_owned()], &opts).unwrap();
        assert_eq!(
            out.stdout.trim(),
            ambient.to_string_lossy(),
            "ambient PATH must reach the child unchanged"
        );
    }

    #[test]
    #[cfg(unix)]
    fn run_command_resolves_bare_name_to_first_path_match() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_util::temp_dir_unique("path-order");
        for (sub, marker) in [("a", "from-a"), ("b", "from-b")] {
            let bin_dir = dir.join(sub);
            std::fs::create_dir_all(&bin_dir).unwrap();
            let probe = bin_dir.join("superai-path-order-probe");
            std::fs::write(&probe, format!("#!/bin/sh\necho {marker}\n")).unwrap();
            std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The env addition PATH (not the ambient PATH) governs resolution,
        // and the FIRST directory wins.
        let joined = format!("{}:{}", dir.join("a").display(), dir.join("b").display());
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            env: vec![("PATH".to_owned(), joined)],
            ..Default::default()
        };
        let out = run_command("superai-path-order-probe", &[], &opts).unwrap();
        assert_eq!(out.stdout_trimmed(), "from-a");
    }

    #[test]
    #[cfg(unix)]
    fn run_command_never_resolves_a_bare_name_from_the_working_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_util::temp_dir_unique("path-cwd");
        std::fs::create_dir_all(&dir).unwrap();
        let probe = dir.join("superai-path-cwd-probe");
        std::fs::write(&probe, "#!/bin/sh\necho ran\n").unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // POSIX reads an empty PATH entry as the working directory; the
        // explicit lookup must skip it even with the probe sitting in cwd.
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            cwd: Some(dir),
            env: vec![("PATH".to_owned(), String::from(":"))],
            ..Default::default()
        };
        let err = run_command("superai-path-cwd-probe", &[], &opts).unwrap_err();
        assert!(
            format!("{err}").contains("not found on PATH"),
            "expected a PATH-resolution refusal, got: {err}"
        );
        assert!(probe.exists());
    }

    #[cfg(unix)]
    fn fork_until(stop: &std::sync::atomic::AtomicBool) {
        use std::process::{Command, Stdio};
        while !stop.load(Ordering::Relaxed) {
            let mut child =
                spawn_under_pipe_lock(|| Command::new("/bin/sh").stdin(Stdio::null()).spawn())
                    .unwrap_or_else(|e| panic!("spawn of /bin/sh: {e}"));
            child.wait().unwrap();
        }
    }

    #[cfg(unix)]
    fn write_and_run(script: &Path) {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};
        std::fs::write(script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = spawn_under_pipe_lock(|| {
            retrying_busy(|| Command::new(script).stdin(Stdio::null()).spawn())
        })
        .unwrap_or_else(|e| panic!("an executable just written was refused: {e}"));
        child.wait().unwrap();
    }

    /// Stops the forker threads when the scope ends, by panic too.
    #[cfg(unix)]
    struct StopFlag(Arc<std::sync::atomic::AtomicBool>);

    #[cfg(unix)]
    impl Drop for StopFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    #[cfg(unix)]
    fn an_executable_just_written_runs_while_other_threads_spawn() {
        use std::sync::atomic::AtomicBool;
        let script = crate::test_util::temp_dir_unique("spawn-busy").join("just-written");
        let stop = Arc::new(AtomicBool::new(false));
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        std::thread::scope(|scope| {
            let _stop_on_exit = StopFlag(Arc::clone(&stop));
            for _ in 0..3 {
                let stop = Arc::clone(&stop);
                scope.spawn(move || fork_until(&stop));
            }
            while std::time::Instant::now() < deadline {
                write_and_run(&script);
            }
        });
    }

    #[test]
    fn run_command_refuses_dot_relative_executable() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let err = run_command("./probe", &[], &opts).unwrap_err();
        assert!(
            format!("{err}").contains("working directory"),
            "expected a relative-path refusal, got: {err}"
        );
    }

    #[test]
    fn run_command_bare_name_absent_from_path_is_a_typed_error() {
        let opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let err = run_command("superai-no-such-tool-xyz", &[], &opts).unwrap_err();
        assert!(
            format!("{err}").contains("not found on PATH"),
            "expected the PATH-resolution error, got: {err}"
        );
    }

    /// Run `echo` over `args` with redaction on; its stdout line.
    fn redacted_echo(args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let opts = ExecuteOpts {
            redact: true,
            ..Default::default()
        };
        run_command("echo", &args, &opts).unwrap().stdout
    }

    /// `sh -c` prints the value after `--token` (`$2`) on both streams.
    #[cfg(unix)]
    fn token_echo(redact: bool) -> ProcessOutput {
        let args = [
            "-c".to_owned(),
            "echo auth failed for $2 >&2; echo issued $2".to_owned(),
            "sh".to_owned(),
            "--token".to_owned(),
            "hunter2-secret".to_owned(),
        ];
        let opts = ExecuteOpts {
            redact,
            ..Default::default()
        };
        run_command("/bin/sh", &args, &opts).unwrap()
    }

    #[test]
    #[cfg(unix)]
    fn run_command_redacts_sensitive_values_from_both_streams() {
        let out = token_echo(true);
        assert_eq!(out.stderr, "auth failed for [REDACTED]\n");
        assert_eq!(out.stdout, "issued [REDACTED]\n");
    }

    #[test]
    #[cfg(unix)]
    fn run_command_redact_off_returns_the_raw_streams() {
        let out = token_echo(false);
        assert_eq!(out.stderr, "auth failed for hunter2-secret\n");
        assert_eq!(out.stdout, "issued hunter2-secret\n");
    }

    #[test]
    #[cfg(unix)]
    fn run_command_redacts_secret_named_env_values_only() {
        let opts = ExecuteOpts {
            clear_env: true,
            env: vec![
                ("API_TOKEN".to_owned(), "env-secret-123".to_owned()),
                ("HOME".to_owned(), "/home/superai-test".to_owned()),
            ],
            redact: true,
            ..Default::default()
        };
        let script = "echo home=$HOME token=$API_TOKEN".to_owned();
        let out = run_command("/bin/sh", &["-c".to_owned(), script], &opts).unwrap();
        assert_eq!(out.stdout, "home=/home/superai-test token=[REDACTED]\n");
    }

    #[test]
    fn sensitive_values_masks_an_auth_fragment_and_spares_author() {
        let values = sensitive_values(
            &[],
            &[
                ("GIT_AUTHOR_NAME".to_owned(), "Jane Doe".to_owned()),
                (
                    "ANTHROPIC_AUTH_TOKEN".to_owned(),
                    "anthropic-secret".to_owned(),
                ),
                ("X_AUTH".to_owned(), "x-auth-secret".to_owned()),
                (
                    "AUTHORIZATION".to_owned(),
                    "authorization-secret".to_owned(),
                ),
                ("OAUTH_TOKEN".to_owned(), "oauth-token-secret".to_owned()),
                ("AUTHKEY".to_owned(), "authkey-secret".to_owned()),
                ("AUTHCODE".to_owned(), "authcode-secret".to_owned()),
                ("OAUTH2".to_owned(), "oauth2-secret".to_owned()),
            ],
        );
        assert!(
            !values.contains(&"Jane Doe".to_owned()),
            "GIT_AUTHOR_NAME is not a secret: {values:?}"
        );
        for secret in [
            "anthropic-secret",
            "x-auth-secret",
            "authorization-secret",
            "oauth-token-secret",
            "authkey-secret",
            "authcode-secret",
            "oauth2-secret",
        ] {
            assert!(values.contains(&secret.to_owned()), "{secret}: {values:?}");
        }
    }

    #[test]
    fn run_command_leaves_short_and_blank_values_alone() {
        let args = ["--token", "ab", "--secret", "   ", "ab cd abc"];
        assert_eq!(redacted_echo(&args), format!("{}\n", args.join(" ")));
    }

    #[test]
    fn run_command_scrubs_the_inline_forms() {
        assert_eq!(
            redacted_echo(&["--api-key=hunter3"]),
            "--api-key=[REDACTED]\n"
        );
        assert_eq!(
            redacted_echo(&["--token=", "hunter2-secret"]),
            "--token= [REDACTED]\n"
        );
    }

    /// `abcdef` holds `abc`: the longer value goes first, or its tail stays.
    #[test]
    fn run_command_scrubs_the_longest_value_first() {
        assert_eq!(
            redacted_echo(&["--token", "abcdef", "--secret", "abc"]),
            "--token [REDACTED] --secret [REDACTED]\n"
        );
    }

    /// The token flag spellings npm and the registry CLIs take, and the
    /// one-time password, lose their value like the original list.
    #[test]
    fn run_command_scrubs_the_token_flag_spellings_and_the_otp() {
        assert_eq!(
            redacted_echo(&[
                "--auth-token",
                "ghp_zzz999yyy",
                "--refresh-token",
                "rt_abcdef",
                "--otp=123456",
            ]),
            "--auth-token [REDACTED] --refresh-token [REDACTED] --otp=[REDACTED]\n"
        );
    }

    /// A token the child reads from its own files and echoes is masked by shape; an
    /// `author` key is not a secret key, so its line stands. With `redact` off it is raw.
    #[cfg(unix)]
    #[test]
    fn run_command_masks_credentials_a_child_echoes_from_its_own_config() {
        let dir = crate::test_util::temp_dir_unique("echoed-credentials");
        let file = dir.join("npm.log");
        let raw = concat!(
            "npm error //registry.npmjs.org/:_authToken=npm_axbyczd123 is invalid\n",
            "Looking in indexes: https://user:hunter2-secret@pypi.example.com/simple\n",
            "Authorization: Bearer abc.def.ghi\n",
            "{\"token\": \"ghp_zzz999yyy\"}\n",
            "missing key in keyring\n",
            "author: Jo\n",
            "Author: Jane Doe\n",
            "author=Jane Doe\n",
            "Authorization: Jane Doe\n",
            "Authorization: token ghp_zzz999yyy\n",
            "password = hunter2-secret\n",
            "password: \"correct horse battery staple\"\n",
        );
        let masked = concat!(
            "npm error //registry.npmjs.org/:_authToken=[REDACTED]\n",
            "Looking in indexes: https://user:[REDACTED]@pypi.example.com/simple\n",
            "Authorization: Bearer [REDACTED]\n",
            "{\"token\": \"[REDACTED]\"}\n",
            "missing key in keyring\n",
            "author: Jo\n",
            "Author: Jane Doe\n",
            "author=Jane Doe\n",
            "Authorization: [REDACTED]\n",
            "Authorization: token [REDACTED]\n",
            "password = [REDACTED]\n",
            "password: \"[REDACTED]\"\n",
        );
        std::fs::write(&file, raw).unwrap();
        let run = |redact: bool| {
            run_command(
                "cat",
                &[file.display().to_string()],
                &ExecuteOpts {
                    redact,
                    ..Default::default()
                },
            )
            .unwrap()
            .stdout
        };
        assert_eq!(run(true), masked);
        assert_eq!(run(false), raw);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Quoted scheme tokens, credential URLs after plain URLs and values
    /// under an `auth` key segment are masked; empty quotes stay.
    #[test]
    fn scrub_echoed_handles_quoted_schemes_and_later_credential_urls() {
        let raw = concat!(
            "Authorization: Bearer \"abc.def.ghi\"\n",
            "Authorization: Basic 'xyz.123'\n",
            "Authorization: Bearer \"\" keepme\n",
            "basically fine\n",
            "basic_auth_mode=off\n",
            "Looking in indexes: https://pypi.org/simple https://user:hunter2-secret@extra.example.com/simple\n",
            "mirror https://user@plain.example.com/p https://u:pass-two@priv.example.com/p\n",
        );
        let expected = concat!(
            "Authorization: Bearer \"[REDACTED]\"\n",
            "Authorization: Basic '[REDACTED]'\n",
            "Authorization: Bearer \"\" keepme\n",
            "basically fine\n",
            "basic_auth_mode=[REDACTED]\n",
            "Looking in indexes: https://pypi.org/simple https://user:[REDACTED]@extra.example.com/simple\n",
            "mirror https://[REDACTED]@plain.example.com/p https://u:[REDACTED]@priv.example.com/p\n",
        );
        assert_eq!(scrub_echoed(raw), expected);
    }

    #[test]
    fn scrub_echoed_masks_a_token_used_as_the_url_username() {
        assert_eq!(
            scrub_echoed("clone https://ghp_SECRET123@github.com/org/repo.git failed\n"),
            "clone https://[REDACTED]@github.com/org/repo.git failed\n"
        );
    }

    #[test]
    fn child_path_var_never_leaks_the_ambient_path_into_a_cleared_env() {
        let cleared = ExecuteOpts {
            clear_env: true,
            ..ExecuteOpts::default()
        };
        assert_eq!(child_path_var(&cleared), None);
        let removed = ExecuteOpts {
            env: vec![("PATH".to_owned(), "/explicit/bin".to_owned())],
            env_remove: vec!["PATH".to_owned()],
            ..ExecuteOpts::default()
        };
        assert_eq!(child_path_var(&removed), None);
        let explicit = ExecuteOpts {
            clear_env: true,
            env: vec![("PATH".to_owned(), "/explicit/bin".to_owned())],
            ..ExecuteOpts::default()
        };
        assert_eq!(
            child_path_var(&explicit),
            Some(OsString::from("/explicit/bin"))
        );
    }

    #[test]
    fn resolve_executable_rejects_a_relative_path_with_a_separator() {
        for exe in ["sub/tool", "sub\\tool"] {
            let err = resolve_executable(exe, None).unwrap_err();
            assert!(
                format!("{err}").contains(exe),
                "{exe} must be rejected by name, got {err}"
            );
        }
    }

    /// Spaces, a tab or a closing quote between a secret-named key and its
    /// `=` or `:` do not keep the value in clear.
    #[test]
    fn scrub_echoed_masks_a_value_spaced_from_its_key() {
        let cases = [
            ("password = hunter2-secret\n", "password = [REDACTED]\n"),
            ("API_KEY\t=\tabc123xyz\n", "API_KEY\t=\t[REDACTED]\n"),
            ("password : hunter2-secret\n", "password : [REDACTED]\n"),
            (
                "\"token\" = \"ghp_ABC123xyz\"\n",
                "\"token\" = \"[REDACTED]\"\n",
            ),
            (
                concat!(
                    "[pypi]\n",
                    "index-url = https://user:hunter2-secret@pypi.example.com/simple\n",
                    "password = hunter2-secret\n",
                ),
                concat!(
                    "[pypi]\n",
                    "index-url = https://user:[REDACTED]@pypi.example.com/simple\n",
                    "password = [REDACTED]\n",
                ),
            ),
        ];
        for (raw, expected) in cases {
            assert_eq!(scrub_echoed(raw), expected, "{raw:?}");
        }
    }

    /// A scheme word in front stays and hands over to the credential; after
    /// `key:` a word that is no scheme is masked with the rest of the line.
    #[test]
    fn scrub_echoed_masks_the_credential_of_every_scheme() {
        let cases = [
            (
                "Authorization: token ghp_ABC123xyz\n",
                "Authorization: token [REDACTED]\n",
            ),
            (
                "authorization: OAuth npx_1234567890abcdef\n",
                "authorization: OAuth [REDACTED]\n",
            ),
            (
                "Authorization: ApiKey abc123xyz\n",
                "Authorization: ApiKey [REDACTED]\n",
            ),
            (
                "Authorization: Negotiate a87421000492aa874209af8bc028\n",
                "Authorization: Negotiate [REDACTED]\n",
            ),
            (
                "Authorization: DPoP eyJhbGciOiJFUzI1NiJ9.c2lnbmF0dXJl\n",
                "Authorization: DPoP [REDACTED]\n",
            ),
            (
                concat!(
                    "Authorization: Hawk id=\"dh37fgj492je\", ",
                    "mac=\"6R4rV5iE+NPoym+WwvHzbkBYrzCp8aKAPoR5sE=\"\n",
                ),
                "Authorization: [REDACTED]\n",
            ),
            (
                "Authorization = Zzz cred-123\n",
                "Authorization = [REDACTED]\n",
            ),
            (
                "{\"Authorization\": \"token ghp_ABC123xyz\"}\n",
                "{\"Authorization\": \"[REDACTED]\"}\n",
            ),
            ("X-Auth: Zzz cred-123\n", "X-Auth: [REDACTED]\n"),
            ("X-Auth: Bearer abc123xyz\n", "X-Auth: Bearer [REDACTED]\n"),
        ];
        for (raw, expected) in cases {
            assert_eq!(scrub_echoed(raw), expected, "{raw:?}");
        }
    }

    /// A quoted value is masked whole, whatever it holds, and so is the rest
    /// of the line after `key=` or `key:` unless too short to mask, as `ok`.
    #[test]
    fn scrub_echoed_masks_a_quoted_value_whole_and_a_secret_line_to_its_end() {
        let cases = [
            (
                "password: \"correct horse battery staple\"\n",
                "password: \"[REDACTED]\"\n",
            ),
            (
                "password: 'correct horse battery staple' rejected\n",
                "password: '[REDACTED]' rejected\n",
            ),
            (
                "password = \"correct horse battery staple\"\n",
                "password = \"[REDACTED]\"\n",
            ),
            (
                "password: correct horse battery staple\r\n",
                "password: [REDACTED]\r\n",
            ),
            (
                "{\"password\": \"pa\\\"ss word\", \"n\": 1}\n",
                "{\"password\": \"[REDACTED]\", \"n\": 1}\n",
            ),
            (
                "password: \"unterminated hunter2\n",
                "password: \"[REDACTED]\n",
            ),
            (
                "Authorization: Bearer \"abc def.ghi\"\n",
                "Authorization: Bearer \"[REDACTED]\"\n",
            ),
            ("token: ghp_ABC123xyz is invalid\n", "token: [REDACTED]\n"),
            ("token=ghp_ABC123xyz is invalid\n", "token=[REDACTED]\n"),
            ("secret: ok\n", "secret: ok\n"),
            (
                "{\"token\": \"Bearer ghp_ABC123xyz\"}\n",
                "{\"token\": \"[REDACTED]\"}\n",
            ),
            (
                "password: \"basic instinct\"\n",
                "password: \"[REDACTED]\"\n",
            ),
        ];
        for (raw, expected) in cases {
            assert_eq!(scrub_echoed(raw), expected, "{raw:?}");
        }
    }

    /// An `auth` fragment masks unless an `o` follows it, so `author` stands
    /// and `authkey`, `oauth2` and `myauth` mask after either separator.
    #[test]
    fn scrub_echoed_matches_an_auth_fragment_and_spares_author() {
        let cases = [
            ("Author: Jane Doe\n", "Author: Jane Doe\n"),
            ("author=Jane Doe\n", "author=Jane Doe\n"),
            ("authority: example.com\n", "authority: example.com\n"),
            ("GIT_AUTHOR_NAME=Jane Doe\n", "GIT_AUTHOR_NAME=Jane Doe\n"),
            ("auth=abc123xyz\n", "auth=[REDACTED]\n"),
            ("authkey=abc123xyz\n", "authkey=[REDACTED]\n"),
            ("AuthKey: abc123xyz\n", "AuthKey: [REDACTED]\n"),
            ("authcode=abc123xyz\n", "authcode=[REDACTED]\n"),
            ("oauth2=abc123xyz\n", "oauth2=[REDACTED]\n"),
            ("Authorization: Jane Doe\n", "Authorization: [REDACTED]\n"),
            (
                "AUTHORIZATION=Bearer abc def\n",
                "AUTHORIZATION=Bearer [REDACTED]\n",
            ),
            ("auth_token=abc def\n", "auth_token=[REDACTED]\n"),
            (
                "auth_token = Bearer abc def\n",
                "auth_token = Bearer [REDACTED]\n",
            ),
            ("oauth=abc123xyz\n", "oauth=[REDACTED]\n"),
            ("myauth=abc123xyz\n", "myauth=[REDACTED]\n"),
            ("basic_auth_mode=off\n", "basic_auth_mode=[REDACTED]\n"),
            (
                "ANTHROPIC_AUTH_TOKEN=abc123xyz\n",
                "ANTHROPIC_AUTH_TOKEN=[REDACTED]\n",
            ),
            ("X-Auth: Bearer abc123xyz\n", "X-Auth: Bearer [REDACTED]\n"),
        ];
        for (raw, expected) in cases {
            assert_eq!(scrub_echoed(raw), expected, "{raw:?}");
        }
    }

    /// A key reads the same with `-` where it has `_`, or with neither.
    #[test]
    fn scrub_echoed_reads_hyphens_and_underscores_in_a_key_alike() {
        let cases = [
            ("X-Api-Key: abc123xyz\n", "X-Api-Key: [REDACTED]\n"),
            (
                "private-key = hunter2-secret\n",
                "private-key = [REDACTED]\n",
            ),
            ("apikey: abc123xyz\n", "apikey: [REDACTED]\n"),
            (
                "index-url = https://pypi.org/simple\n",
                "index-url = https://pypi.org/simple\n",
            ),
        ];
        for (raw, expected) in cases {
            assert_eq!(scrub_echoed(raw), expected, "{raw:?}");
        }
    }

    /// An AWS access key ID, a credential and a one-time password are masked
    /// by their key alone.
    #[test]
    fn scrub_echoed_masks_access_keys_credentials_and_one_time_passwords() {
        let cases = [
            (
                "AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\n",
                "AWS_ACCESS_KEY_ID=[REDACTED]\n",
            ),
            ("credential = abc123xyz\n", "credential = [REDACTED]\n"),
            ("otp = 123456\n", "otp = [REDACTED]\n"),
        ];
        for (raw, expected) in cases {
            assert_eq!(scrub_echoed(raw), expected, "{raw:?}");
        }
    }

    /// A 510 KiB line of separators, spaced keys or plain URLs stays linear
    /// in `scrub_echoed` instead of stalling the parent for minutes.
    #[test]
    fn scrub_echoed_stays_linear_on_separator_and_url_floods() {
        let mut sep_flood = "ab:".repeat(170_000);
        sep_flood.push_str("token=hunter2-tail\n");
        let mut url_flood = "http://a ".repeat(56_000);
        url_flood.push_str("https://u:hunter2-url@ex.com/p\n");
        let space_flood = "ab :".repeat(128_000);

        let started = std::time::Instant::now();
        let scrubbed_sep = scrub_echoed(&sep_flood);
        let scrubbed_url = scrub_echoed(&url_flood);
        let scrubbed_space = scrub_echoed(&space_flood);
        let elapsed = started.elapsed();

        assert_eq!(scrubbed_space, space_flood);
        assert!(scrubbed_sep.ends_with("token=[REDACTED]\n"));
        assert!(!scrubbed_sep.contains("hunter2-tail"));
        assert!(scrubbed_url.ends_with("https://u:[REDACTED]@ex.com/p\n"));
        assert!(!scrubbed_url.contains("hunter2-url"));
        // Room for a debug build of the whole suite on a slow, shared runner.
        assert!(
            elapsed < Duration::from_secs(10),
            "510 KiB floods must stay linear, took {elapsed:?}"
        );
    }

    #[test]
    fn run_command_nul_argument_is_not_echoed_under_redaction() {
        let args = ["--token".to_owned(), "hunter2\u{0}secret".to_owned()];
        let opts = ExecuteOpts {
            redact: true,
            ..Default::default()
        };
        let err = run_command("echo", &args, &opts).unwrap_err();
        let text = format!("{err}");
        assert!(
            text.contains("argument at index 1 must not contain NUL"),
            "the refusal must name the position, got: {text}"
        );
        assert!(!text.contains("hunter2"), "{text}");

        let err = run_command("echo", &args, &ExecuteOpts::default()).unwrap_err();
        assert!(
            format!("{err}").contains("arg must not contain NUL: `hunter2\u{0}secret`"),
            "without redaction the argument is still named: {err}"
        );
    }

    #[test]
    fn fake_runner_answers_matching_call_and_records_full_opts() {
        let fake = fake_runner::FakeRunner::new();
        fake.expect(
            "tool",
            ["--version"],
            ExecuteOpts::default(),
            Ok(ProcessOutput::new(
                "tool 1.2.3\n".to_owned(),
                String::new(),
                Some(0),
            )),
        );
        let observer = fake.clone();
        let runner: Arc<dyn ProcessRunner> = Arc::new(fake);

        let call_opts = ExecuteOpts {
            timeout: Some(Duration::from_secs(9)),
            output_limit: Some(4096),
            ..Default::default()
        };
        let out = runner
            .run("tool", &["--version".to_owned()], &call_opts)
            .unwrap();
        assert!(out.success);
        assert_eq!(out.stdout_trimmed(), "tool 1.2.3");

        // The expectation was consumed on the first match.
        let err = runner
            .run("tool", &["--version".to_owned()], &call_opts)
            .unwrap_err();
        assert!(
            matches!(&err, CoreError::BinaryDetection { binary, reason }
                if binary == "tool" && reason.contains("not found on PATH")),
            "second call must fail as absent executable: {err}"
        );

        let calls = observer.calls();
        assert_eq!(calls.len(), 2);
        let first = calls.first().unwrap();
        assert_eq!(first.executable, "tool");
        assert_eq!(first.args, ["--version"]);
        assert_eq!(first.opts.timeout, Some(Duration::from_secs(9)));
        assert_eq!(first.opts.output_limit, Some(4096));
    }

    #[test]
    fn fake_runner_ignores_timeout_and_output_limit_when_matching() {
        let fake = fake_runner::FakeRunner::new();
        fake.expect(
            "probe",
            ["--check"],
            ExecuteOpts {
                timeout: Some(Duration::from_secs(1)),
                output_limit: Some(64),
                ..Default::default()
            },
            Ok(ProcessOutput::new(
                "first".to_owned(),
                String::new(),
                Some(0),
            )),
        )
        .expect(
            "probe",
            ["--check"],
            ExecuteOpts {
                timeout: Some(Duration::from_secs(90)),
                output_limit: Some(1_000_000),
                ..Default::default()
            },
            Ok(ProcessOutput::new(
                "second".to_owned(),
                String::new(),
                Some(0),
            )),
        );

        let call_opts = ExecuteOpts {
            timeout: None,
            output_limit: None,
            ..Default::default()
        };
        let first = fake
            .run("probe", &["--check".to_owned()], &call_opts)
            .unwrap();
        let second = fake
            .run("probe", &["--check".to_owned()], &call_opts)
            .unwrap();
        assert_eq!(first.stdout, "first");
        assert_eq!(second.stdout, "second");
    }

    #[test]
    fn fake_runner_rejects_differing_env_or_args_as_not_found() {
        let expected_opts = ExecuteOpts {
            env: vec![("KEY".to_owned(), "v1".to_owned())],
            clear_env: true,
            ..Default::default()
        };
        let fake = fake_runner::FakeRunner::new();
        fake.expect(
            "mgr",
            ["list"],
            expected_opts.clone(),
            Ok(ProcessOutput::new("ok".to_owned(), String::new(), Some(0))),
        );

        let wrong_args = fake
            .run("mgr", &["status".to_owned()], &expected_opts)
            .unwrap_err();
        assert!(
            matches!(&wrong_args, CoreError::BinaryDetection { reason, .. }
                if reason.contains("not found on PATH")),
            "differing args must not match: {wrong_args}"
        );

        let wrong_env_opts = ExecuteOpts {
            env: vec![("KEY".to_owned(), "v2".to_owned())],
            clear_env: true,
            ..Default::default()
        };
        let wrong_env = fake
            .run("mgr", &["list".to_owned()], &wrong_env_opts)
            .unwrap_err();
        assert!(
            matches!(&wrong_env, CoreError::BinaryDetection { reason, .. }
                if reason.contains("not found on PATH")),
            "differing env must not match: {wrong_env}"
        );

        // Non-matching calls must not consume the registered response.
        let matched = fake
            .run("mgr", &["list".to_owned()], &expected_opts)
            .unwrap();
        assert_eq!(matched.stdout, "ok");
    }
}
