//! JSONC reads strip comments/trailing commas before the strict parse;
//! changing writes on files carrying that material are refused (DOC-05).

use std::borrow::Cow;
use std::path::Path;

use memchr::{memchr, memchr2_iter, memchr3_iter};
use serde_json::{Map, Value};

use crate::error::{ConfigError, Result};

/// Strip JSONC extensions (comments + trailing commas) to produce strict JSON.
pub fn strip_jsonc(input: &str) -> String {
    strip_jsonc_cow(input).into_owned()
}

pub(crate) fn strip_jsonc_cow(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    match (memchr(b'/', bytes).is_some(), memchr(b',', bytes).is_some()) {
        (false, false) => Cow::Borrowed(text),
        (false, true) => strip_trailing_commas_cow(text),
        (true, _) => strip_fused_cow(text),
    }
}

fn span(text: &str, start: usize, end: usize) -> &str {
    text.get(start..end).unwrap_or_default()
}

fn escaped_at(bytes: &[u8], quote: usize) -> bool {
    let mut i = quote;
    let mut backslashes = 0u64;
    while i > 0 && bytes.get(i - 1) == Some(&b'\\') {
        backslashes += 1;
        i -= 1;
    }
    backslashes % 2 == 1
}

fn block_comment_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while let Some(rel) = memchr(b'*', bytes.get(i..).unwrap_or_default()) {
        let star = i + rel;
        if bytes.get(star + 1) == Some(&b'/') {
            return Some(star + 2);
        }
        i = star + 1;
    }
    None
}

fn comment_end_at(bytes: &[u8], slash: usize) -> usize {
    match bytes.get(slash + 1) {
        Some(b'/') => memchr(b'\n', bytes.get(slash + 2..).unwrap_or_default())
            .map_or(bytes.len(), |rel| slash + 2 + rel),
        _ => block_comment_end(bytes, slash + 2).unwrap_or(bytes.len()),
    }
}

/// Comment bytes become spaces (newlines stay), so tokens never fuse
/// and line numbers survive; an unterminated block stays verbatim to fail.
fn push_comment_replacement(out: &mut String, text: &str, start: usize, end: usize) {
    let bytes = text.as_bytes();
    let unterminated =
        bytes.get(start + 1) == Some(&b'*') && block_comment_end(bytes, start + 2).is_none();
    if unterminated {
        out.push_str(span(text, start, end));
        return;
    }
    for &b in bytes.get(start..end).unwrap_or_default() {
        out.push(if b == b'\n' { '\n' } else { ' ' });
    }
}

fn has_unterminated_block_comment(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            return block_comment_end(bytes, i + 2).is_none();
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i = comment_end_at(bytes, i);
            continue;
        }
        i += 1;
    }
    false
}

fn comment_pair_at(bytes: &[u8], at: usize) -> bool {
    bytes.get(at) == Some(&b'/') && matches!(bytes.get(at + 1), Some(b'/' | b'*'))
}

fn flush_span(out: &mut String, text: &str, run: usize, end: usize) {
    if out.capacity() == 0 {
        out.reserve(text.len() - run);
    }
    out.push_str(span(text, run, end));
}

pub(crate) fn strip_jsonc_comments_cow(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    if memchr(b'/', bytes).is_none() {
        return Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut run = 0usize;
    let mut in_string = false;
    let mut skip_until = 0usize;
    for p in memchr2_iter(b'"', b'/', bytes) {
        if p < skip_until {
            continue;
        }
        if in_string {
            if bytes.get(p) == Some(&b'"') && !escaped_at(bytes, p) {
                in_string = false;
            }
            continue;
        }
        if bytes.get(p) == Some(&b'"') {
            in_string = true;
            continue;
        }
        if comment_pair_at(bytes, p) {
            flush_span(&mut out, text, run, p);
            let end = comment_end_at(bytes, p);
            push_comment_replacement(&mut out, text, p, end);
            skip_until = end;
            run = end;
        }
    }
    if out.is_empty() && run == 0 {
        return Cow::Borrowed(text);
    }
    flush_span(&mut out, text, run, bytes.len());
    Cow::Owned(out)
}

fn strip_fused_cow(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut run = 0usize;
    let mut in_string = false;
    let mut skip_until = 0usize;
    for p in memchr3_iter(b'"', b'/', b',', bytes) {
        if p < skip_until {
            continue;
        }
        if in_string {
            if bytes.get(p) == Some(&b'"') && !escaped_at(bytes, p) {
                in_string = false;
            }
            continue;
        }
        if bytes.get(p) == Some(&b'"') {
            in_string = true;
            continue;
        }
        if comment_pair_at(bytes, p) {
            flush_span(&mut out, text, run, p);
            let end = comment_end_at(bytes, p);
            push_comment_replacement(&mut out, text, p, end);
            skip_until = end;
            run = end;
            continue;
        }
        if bytes.get(p) != Some(&b',') {
            continue;
        }
        let mut look = p + 1;
        loop {
            match bytes.get(look) {
                Some(b' ' | b'\t' | b'\n' | b'\r') => look += 1,
                Some(b'/') if comment_pair_at(bytes, look) => {
                    look = comment_end_at(bytes, look);
                }
                _ => break,
            }
        }
        if matches!(bytes.get(look), Some(b'}' | b']')) {
            flush_span(&mut out, text, run, p);
            run = p + 1;
        }
    }
    if out.is_empty() && run == 0 {
        return Cow::Borrowed(text);
    }
    flush_span(&mut out, text, run, bytes.len());
    Cow::Owned(out)
}

fn strip_trailing_commas_cow(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut run = 0usize;
    let mut in_string = false;
    for p in memchr2_iter(b',', b'"', bytes) {
        if in_string {
            if bytes.get(p) == Some(&b'"') && !escaped_at(bytes, p) {
                in_string = false;
            }
            continue;
        }
        if bytes.get(p) == Some(&b'"') {
            in_string = true;
            continue;
        }
        let mut look = p + 1;
        while matches!(bytes.get(look), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            look += 1;
        }
        if matches!(bytes.get(look), Some(b'}' | b']')) {
            flush_span(&mut out, text, run, p);
            run = p + 1;
        }
    }
    if out.is_empty() && run == 0 {
        return Cow::Borrowed(text);
    }
    flush_span(&mut out, text, run, bytes.len());
    Cow::Owned(out)
}

fn read_fresh(path: &Path) -> Result<(String, crate::snapshot::Snapshot)> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let snap = crate::snapshot::snapshot_with_bytes(path, text.as_bytes());
            Ok((text, snap))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok((String::new(), crate::snapshot::snapshot(path)))
        }
        Err(e) => Err(ConfigError::io(path, e)),
    }
}

fn load_value_with_snapshot(path: &Path) -> Result<(Value, crate::snapshot::Snapshot)> {
    let (text, snap) = read_fresh(path)?;
    if text.trim().is_empty() {
        return Ok((Value::Object(Map::new()), snap));
    }
    let value = crate::json::parse_strict(&strip_jsonc_cow(&text), path)?;
    Ok((value, snap))
}

/// Read fresh; comments and trailing commas accepted, duplicates rejected.
/// The root must be an object; use [`load_value`] for arbitrary roots.
pub fn load(path: &Path) -> Result<Map<String, Value>> {
    match load_value_with_snapshot(path)?.0 {
        Value::Object(map) => Ok(map),
        _ => Err(ConfigError::NotAnObject {
            path: path.to_path_buf(),
        }),
    }
}

/// Read JSONC as `Value`, preserving an arbitrary root type (array, scalar, …).
pub fn load_value(path: &Path) -> Result<Value> {
    Ok(load_value_with_snapshot(path)?.0)
}

fn ensure_lossless_write(path: &Path) -> Result<()> {
    match std::fs::read_to_string(path) {
        Ok(text) if has_unterminated_block_comment(&text) => {
            Err(ConfigError::lossy_write(path, "jsonc"))
        }
        Ok(text) if strip_jsonc_cow(&text).as_ref() != text => {
            Err(ConfigError::lossy_write(path, "jsonc"))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ConfigError::io(path, e)),
    }
}

fn jsonc_text(path: &Path, value: impl serde::Serialize) -> Result<String> {
    let mut text = serde_json::to_string_pretty(&value).map_err(|source| ConfigError::Json {
        path: path.to_path_buf(),
        source,
    })?;
    text.push('\n');
    Ok(text)
}

/// Back up, then write normalized JSON; refused with `LossyWrite` when the
/// target carries comments or trailing commas (DOC-05).
pub fn store(
    path: &Path,
    config: &Map<String, Value>,
) -> Result<crate::transaction::FileCommitReport> {
    store_expecting(path, config, None)
}

/// [`store`] for any root, returning the boundary's
/// [`FileCommitReport`](crate::transaction::FileCommitReport) (backup, digest
/// and warnings); same lossless-write gate.
pub fn store_value(path: &Path, value: &Value) -> Result<crate::transaction::FileCommitReport> {
    store_value_expecting(path, value, None)
}

pub(crate) fn store_expecting(
    path: &Path,
    config: &Map<String, Value>,
    expected: Option<&crate::snapshot::Snapshot>,
) -> Result<crate::transaction::FileCommitReport> {
    ensure_lossless_write(path)?;
    let text = jsonc_text(path, config)?;
    commit_jsonc(path, &text, expected)
}

/// [`store_value`] refusing a foreign edit made since the read.
pub(crate) fn store_value_expecting(
    path: &Path,
    value: &Value,
    expected: Option<&crate::snapshot::Snapshot>,
) -> Result<crate::transaction::FileCommitReport> {
    ensure_lossless_write(path)?;
    let text = jsonc_text(path, value)?;
    commit_jsonc(path, &text, expected)
}

fn commit_jsonc(
    path: &Path,
    text: &str,
    expected: Option<&crate::snapshot::Snapshot>,
) -> Result<crate::transaction::FileCommitReport> {
    crate::transaction::commit_file_expecting(
        "jsonc-store",
        path,
        text.as_bytes(),
        crate::document::DocumentKind::JsonC,
        expected,
    )
}

/// Read fresh, apply `edit`, write back only if changed; no-ops stay
/// byte-identical, changing edits pass the [`store`] gate.
pub fn edit<F>(path: &Path, edit: F) -> Result<Option<crate::transaction::FileCommitReport>>
where
    F: FnOnce(&mut Map<String, Value>),
{
    let (value, expected) = load_value_with_snapshot(path)?;
    let Value::Object(mut config) = value else {
        return Err(ConfigError::NotAnObject {
            path: path.to_path_buf(),
        });
    };
    let original = config.clone();
    edit(&mut config);
    if config == original {
        return Ok(None);
    }
    store_expecting(path, &config, Some(&expected)).map(Some)
}

/// [`edit`] over [`Value`]; same gate.
pub fn edit_value<F>(path: &Path, edit: F) -> Result<Option<crate::transaction::FileCommitReport>>
where
    F: FnOnce(&mut Value),
{
    let (mut value, expected) = load_value_with_snapshot(path)?;
    let original = value.clone();
    edit(&mut value);
    if value == original {
        return Ok(None);
    }
    store_value_expecting(path, &value, Some(&expected)).map(Some)
}

/// DOC-10 disclosure; files carrying JSONC material never reformat (their
/// writes are refused), extension-free files warn when not normalized.
pub fn formatting_change_warning(text: &str) -> Option<&'static str> {
    if text.trim().is_empty() || strip_jsonc_cow(text).as_ref() != text {
        return None;
    }
    crate::json::formatting_change_warning(text).map(|_| {
        "jsonc codec normalizes whitespace and indentation on changing writes for \
             extension-free files; surrounding formatting will change even where semantics do not"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (crate::test_util::TempDir, std::path::PathBuf) {
        let dir = crate::test_util::temp_dir_unique("config-jsonc");
        let path = dir.join(name);
        (dir, path)
    }

    fn scalar_line_end(bytes: &[u8], slash: usize) -> usize {
        let mut i = slash;
        while let Some(&c) = bytes.get(i) {
            if c == b'\n' {
                break;
            }
            i += 1;
        }
        i
    }

    fn scalar_block_end(bytes: &[u8], slash: usize) -> Option<usize> {
        let mut j = slash + 2;
        while let Some(&c) = bytes.get(j) {
            if c == b'*' && bytes.get(j + 1) == Some(&b'/') {
                return Some(j + 2);
            }
            j += 1;
        }
        None
    }

    fn scalar_lookahead(bytes: &[u8], mut look: usize) -> usize {
        loop {
            match bytes.get(look) {
                Some(b' ' | b'\t' | b'\n' | b'\r') => look += 1,
                Some(b'/') if bytes.get(look + 1) == Some(&b'/') => {
                    look = scalar_line_end(bytes, look);
                }
                Some(b'/') if bytes.get(look + 1) == Some(&b'*') => {
                    look = scalar_block_end(bytes, look).unwrap_or(bytes.len());
                }
                _ => return look,
            }
        }
    }

    fn scalar_string_step(b: u8, escaped: &mut bool, in_string: &mut bool) {
        if *escaped {
            *escaped = false;
        } else if b == b'\\' {
            *escaped = true;
        } else if b == b'"' {
            *in_string = false;
        }
    }

    fn scalar_push_block_spaces(out: &mut Vec<u8>, bytes: &[u8], start: usize, end: usize) {
        for &c in bytes.get(start..end).unwrap_or_default() {
            out.push(if c == b'\n' { b'\n' } else { b' ' });
        }
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "scalar scanner tracks string and comment state inline"
    )]
    fn scalar_strip(input: &str, strip_commas: bool) -> String {
        let bytes = input.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        while let Some(&b) = bytes.get(i) {
            if in_string {
                out.push(b);
                scalar_string_step(b, &mut escaped, &mut in_string);
                i += 1;
                continue;
            }
            if b == b'"' {
                in_string = true;
                out.push(b);
                i += 1;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                let end = scalar_line_end(bytes, i);
                out.resize(out.len() + (end - i), b' ');
                i = end;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                if let Some(end) = scalar_block_end(bytes, i) {
                    scalar_push_block_spaces(&mut out, bytes, i, end);
                    i = end;
                } else {
                    out.extend_from_slice(bytes.get(i..).unwrap_or_default());
                    break;
                }
                continue;
            }
            if strip_commas && b == b',' {
                let look = scalar_lookahead(bytes, i + 1);
                if matches!(bytes.get(look), Some(b'}' | b']')) {
                    i += 1;
                    continue;
                }
            }
            out.push(b);
            i += 1;
        }
        String::from_utf8(out).unwrap_or_default()
    }

    fn scalar_strip_jsonc(text: &str) -> String {
        scalar_strip(text, true)
    }

    fn scalar_strip_comments(text: &str) -> String {
        scalar_strip(text, false)
    }

    #[test]
    fn fast_strip_matches_scalar_on_fixed_corpus() {
        let cases = [
            "",
            "/",
            "//",
            "/*",
            "/**",
            "/**/",
            "/***/",
            "/*/",
            "{}",
            "{,}",
            "{\"a\":1,}",
            "[1,2,]",
            "[1,/*c*/2,]",
            "{\"u\":\"a\\\"/*b*/\",}",
            "{\"url\":\"http://x/y\",}",
            "a // c\r\nb\n",
            "// only comment, no newline",
            "/* unterminated {\"a\":1,}",
            "{\"k\":\"// not comment\", \"j\":/*c*/\"v\",}",
            "{\"é\":1/*中文*/,}",
            "{\"emoji\":\"\u{1F600}\",}",
            "{\"a\": [1, 2 /* x */, ] }",
            "{\"a\":1,,}",
            "[,]",
            "{\"a\":\"b\\\\\",}",
            "{\"a\":\"b\\\"\",}",
            "\r\n{\"a\":1,}\r\n",
            "{\"a\" : 1 , }",
            "\"\\uD83D\\uDE00\"",
            "{\"a\":\"\\u0061\",}",
        ];
        for case in cases {
            assert_eq!(strip_jsonc(case), scalar_strip_jsonc(case), "case {case:?}");
            assert_eq!(
                strip_jsonc_cow(case).as_ref(),
                scalar_strip_jsonc(case),
                "cow case {case:?}"
            );
            assert_eq!(
                strip_jsonc_comments_cow(case).as_ref(),
                scalar_strip_comments(case),
                "comments-only cow case {case:?}"
            );
        }
    }

    #[test]
    fn fast_strip_matches_scalar_on_generated_inputs() {
        fn xorshift(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }
        let tokens = [
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\",
            "//c\n",
            "/*c*/",
            "/",
            "x",
            " ",
            "\r\n",
            "\"s\"",
            "1",
            "é",
            "\u{1F600}",
            "\"a\\\"b\"",
            "\"/*n*/\"",
            "//",
            "*/",
            "/*",
        ];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..2000 {
            let count = usize::try_from(xorshift(&mut state) % 12).unwrap() + 1;
            let mut input = String::new();
            for _ in 0..count {
                let idx = usize::try_from(xorshift(&mut state) % tokens.len() as u64).unwrap();
                input.push_str(tokens[idx]);
            }
            assert_eq!(
                strip_jsonc_cow(&input).as_ref(),
                scalar_strip_jsonc(&input),
                "input {input:?}"
            );
            assert_eq!(
                strip_jsonc_comments_cow(&input).as_ref(),
                scalar_strip_comments(&input),
                "comments-only input {input:?}"
            );
        }
    }

    #[test]
    fn line_comment_swallows_the_cr_of_crlf() {
        let input = "{\"a\":1, // c\r\n\"b\":2}\n";
        assert_eq!(strip_jsonc(input), "{\"a\":1,      \n\"b\":2}\n");
    }

    #[test]
    fn fast_strip_matches_scalar_on_pathological_inputs() {
        let mut escaped_quotes = String::from("\"");
        for _ in 0..2000 {
            escaped_quotes.push('\\');
            escaped_quotes.push('"');
        }
        escaped_quotes.push(',');
        let mut comma_comment_pairs = String::from("[");
        for i in 0..2000 {
            std::fmt::Write::write_fmt(&mut comma_comment_pairs, format_args!("{i}, /* c{i} "))
                .unwrap();
        }
        comma_comment_pairs.push_str("*/ ]");
        let unterminated = "1, /* never closed, ".repeat(1000);
        let star_storm = format!("/*{}*/ 1, ", "*".repeat(4000));
        let crlf_comments = "a: 1, // c\r\n".repeat(1000);
        let cases = [
            escaped_quotes,
            comma_comment_pairs,
            unterminated,
            star_storm,
            crlf_comments,
        ];
        for case in &cases {
            assert_eq!(
                strip_jsonc_cow(case).as_ref(),
                scalar_strip_jsonc(case),
                "pathological input of len {}",
                case.len()
            );
            assert_eq!(
                strip_jsonc_comments_cow(case).as_ref(),
                scalar_strip_comments(case),
                "pathological comments-only input of len {}",
                case.len()
            );
        }
    }

    #[test]
    fn bom_is_not_stripped_in_jsonc() {
        let (_dir, path) = scratch("bom.jsonc");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"{\"a\": 1}");
        std::fs::write(&path, bytes).unwrap();
        match load(&path) {
            Err(ConfigError::Json { .. }) => {}
            other => panic!("expected Json error for BOM-prefixed jsonc, got {other:?}"),
        }
    }

    #[test]
    fn staging_gate_refuses_bom_jsonc_bytes() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"{\"a\": 1}");
        let verdict = crate::document::validate_bytes_for_kind(
            &bytes,
            crate::document::DocumentKind::JsonC,
            Path::new("bom.jsonc"),
        );
        assert!(verdict.is_err(), "staging gate must refuse BOM'd jsonc");
    }

    #[test]
    fn staging_gate_strips_comments_but_not_trailing_commas() {
        let trailing = "{\"a\": 1,}".as_bytes();
        let editor_parse = serde_json::from_str::<Value>(&strip_jsonc("{\"a\": 1,}"));
        assert!(
            editor_parse.is_ok(),
            "editor chain must strip trailing commas"
        );
        let verdict = crate::document::validate_bytes_for_kind(
            trailing,
            crate::document::DocumentKind::JsonC,
            Path::new("trailing.jsonc"),
        );
        assert!(
            verdict.is_err(),
            "staging gate must refuse trailing commas it cannot strip"
        );

        let commented = "{\n  // c\n  \"a\": 1\n}".as_bytes();
        let commented_verdict = crate::document::validate_bytes_for_kind(
            commented,
            crate::document::DocumentKind::JsonC,
            Path::new("commented.jsonc"),
        );
        assert!(
            commented_verdict.is_ok(),
            "staging gate must strip comments it does strip"
        );
    }

    #[test]
    fn formatting_change_warning_edges() {
        assert_eq!(formatting_change_warning(""), None);
        assert_eq!(formatting_change_warning("{\n  \"a\": 1\n}\n"), None);
        assert!(formatting_change_warning("{\"a\":1}").is_some());
        assert_eq!(
            formatting_change_warning("// header\n{\"a\": 1}\n"),
            None,
            "comment-carrying files never reformat: their writes are refused"
        );
        assert_eq!(formatting_change_warning("{\"a\": 1,}\n"), None);
    }

    #[test]
    fn strips_line_comments() {
        let input = "{\n  \"a\": 1, // keep this\n  \"b\": 2 // trailing\n}\n";
        let out = strip_jsonc(input);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["a"], Value::Number(1.into()));
        assert_eq!(v["b"], Value::Number(2.into()));
    }

    #[test]
    fn strips_block_comments() {
        let input = r#"{"a": 1 /* comment */, "b": /* c */ 2}"#;
        let out = strip_jsonc(input);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["a"], Value::Number(1.into()));
        assert_eq!(v["b"], Value::Number(2.into()));
    }

    #[test]
    fn strips_trailing_commas_object_and_array() {
        let input = r#"{"a": 1, "b": 2,}"#;
        let out = strip_jsonc(input);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["b"],
            Value::Number(2.into())
        );

        let input2 = "[1, 2, 3,]";
        let out2 = strip_jsonc(input2);
        let v: Value = serde_json::from_str(&out2).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 3);
    }

    #[test]
    fn preserves_comment_like_content_inside_strings() {
        let input = r#"{"a": "value // not a comment", "b": "value /* also not */"}"#;
        let out = strip_jsonc(input);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["a"], Value::String("value // not a comment".into()));
        assert_eq!(v["b"], Value::String("value /* also not */".into()));
    }

    #[test]
    fn preserves_commas_inside_strings() {
        let input = r#"{"a": "a, b, c", "b": 2,}"#;
        let out = strip_jsonc(input);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["a"], Value::String("a, b, c".into()));
    }

    #[test]
    fn load_accepts_jsonc_with_comments_and_trailing_commas() {
        let (_dir, path) = scratch("with_comments.jsonc");
        std::fs::write(
            &path,
            "{\n  // line comment\n  \"model\": \"opus\", /* block */\n  \"x\": 1,\n}\n",
        )
        .unwrap();
        let map = load(&path).unwrap();
        assert_eq!(map["model"], Value::String("opus".to_owned()));
        assert_eq!(map["x"], Value::Number(1.into()));
    }

    #[test]
    fn load_rejects_duplicate_keys_even_in_jsonc() {
        let (_dir, path) = scratch("dup.jsonc");
        std::fs::write(&path, r#"{"a": 1, "a": 2}"#).unwrap();
        let err = load(&path).unwrap_err();
        match err {
            ConfigError::Json { source, .. } => assert!(source.to_string().contains("duplicate")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_op_preserves_comments_byte_identity() {
        let (_dir, path) = scratch("noop.jsonc");
        let original = "{\n  // keep me\n  \"a\": 1, // comment\n  \"b\": 2,\n}\n";
        std::fs::write(&path, original).unwrap();
        let before = std::fs::read(&path).unwrap();
        edit(&path, |_| {}).unwrap();
        let after = std::fs::read(&path).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn changing_edit_refused_preserving_comments() {
        let (_dir, path) = scratch("change.jsonc");
        let original = "{\"a\":1, // c\n}";
        std::fs::write(&path, original).unwrap();
        let result = edit(&path, |m| {
            m.insert("b".into(), Value::Number(2.into()));
        });
        match result {
            Err(ConfigError::LossyWrite { format, .. }) => assert_eq!(format, "jsonc"),
            other => panic!("expected LossyWrite, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn changing_edit_value_refused_on_comments() {
        let (_dir, path) = scratch("value.jsonc");
        let original = "// header\n{\"a\": 1,}\n";
        std::fs::write(&path, original).unwrap();
        let result = edit_value(&path, |v| {
            if let Value::Object(m) = v {
                m.insert("b".into(), Value::Number(2.into()));
            }
        });
        assert!(matches!(result, Err(ConfigError::LossyWrite { .. })));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn store_refused_when_target_carries_jsonc_extensions() {
        let (_dir, path) = scratch("store.jsonc");
        let original = "{\n  // keep me\n  \"a\": 1,\n}\n";
        std::fs::write(&path, original).unwrap();
        let mut map = Map::new();
        map.insert("a".into(), Value::Number(2.into()));
        match store(&path, &map) {
            Err(ConfigError::LossyWrite { format, .. }) => assert_eq!(format, "jsonc"),
            other => panic!("expected LossyWrite, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let dir_entries = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(dir_entries, 1, "refused write must not create files");
    }

    #[test]
    fn store_allows_missing_target_and_extension_free_target() {
        // Creation: there is no lexical material to destroy.
        let (_dir, path) = scratch("new.jsonc");
        let mut map = Map::new();
        map.insert("a".into(), Value::Number(1.into()));
        store(&path, &map).unwrap();
        assert_eq!(load(&path).unwrap()["a"], Value::Number(1.into()));
        drop(std::fs::remove_file(&path));

        let (_dir, clean) = scratch("clean.json");
        std::fs::write(&clean, "{\"a\":1}").unwrap();
        map.insert("b".into(), Value::Number(2.into()));
        store(&clean, &map).unwrap();
        let loaded = load(&clean).unwrap();
        assert_eq!(loaded["a"], Value::Number(1.into()));
        assert_eq!(loaded["b"], Value::Number(2.into()));
    }

    #[test]
    fn missing_file_loads_as_empty() {
        let (_dir, path) = scratch("absent.jsonc");
        drop(std::fs::remove_file(&path));
        assert!(load(&path).unwrap().is_empty());
    }

    #[test]
    fn trailing_comma_with_comment_between() {
        let input = "{\n  \"a\": 1, // comment\n}\n";
        let out = strip_jsonc(input);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["a"], Value::Number(1.into()));
    }

    #[test]
    fn handles_opencode_kilo_amp_style_fixtures() {
        let input = r#"{
  // Provider config
  "provider": "glm", // glm endpoint
  "models": [
    "glm-4", // latest
    "glm-3",
  ],
  "settings": {
    /* nested */ "temperature": 0.7,
  },
}"#;
        let (_dir, path) = scratch("fixture.jsonc");
        std::fs::write(&path, input).unwrap();
        let map = load(&path).unwrap();
        assert_eq!(map["provider"], Value::String("glm".into()));
        let models = map["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
    }

    /// Each of `store`, `edit` and `edit_value` reports a key written into a
    /// file others can read, stays silent on a private file and on a no-op.
    #[test]
    fn unterminated_block_comment_is_a_parse_error() {
        let (_dir, path) = scratch("unclosed.jsonc");
        std::fs::write(&path, "{\"a\":1} /* unclosed").unwrap();
        match load(&path) {
            Err(ConfigError::Json { .. }) => {}
            other => panic!("expected Json error for an unterminated block, got {other:?}"),
        }
        assert!(
            strip_jsonc("{\"a\":1} /* unclosed").contains("/* unclosed"),
            "the unterminated marker must survive stripping to fail the parse"
        );
        drop(std::fs::remove_file(&path));
    }

    #[test]
    fn block_comment_between_digits_does_not_fuse_them() {
        assert_ne!(strip_jsonc("[1/*c*/2]"), "[12]");
        assert!(
            serde_json::from_str::<Value>(&strip_jsonc("[1/*c*/2]")).is_err(),
            "the comment must separate the digits, not vanish"
        );
        let (_dir, path) = scratch("fused.jsonc");
        std::fs::write(&path, "[1/*c*/2]").unwrap();
        assert!(
            matches!(load_value(&path), Err(ConfigError::Json { .. })),
            "fused digits must be a parse error"
        );
        drop(std::fs::remove_file(&path));
    }

    #[test]
    fn block_comment_replacement_preserves_newlines() {
        let input = "[1,/*a\nb\nc*/2]";
        let stripped = strip_jsonc(input);
        assert_eq!(stripped.matches('\n').count(), input.matches('\n').count());
        assert!(!stripped.contains("/*"), "{stripped}");
        let value: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value.as_array().unwrap().len(), 2);
    }

    #[test]
    fn edit_refuses_when_the_file_changes_during_the_closure() {
        let (_dir, path) = scratch("conflict.jsonc");
        std::fs::write(&path, "{\"a\":1}").unwrap();
        let foreign = path.clone();
        let err = edit(&path, move |config| {
            std::fs::write(&foreign, "{\"a\":2}").unwrap();
            config.insert("b".into(), Value::Number(2.into()));
        })
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::ConcurrentModification { .. }),
            "expected conflict, got {err:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":2}");
        drop(std::fs::remove_file(&path));
    }

    #[cfg(unix)]
    #[test]
    fn store_and_edits_surface_exposure_warning_on_readable_secret_jsonc() {
        use std::os::unix::fs::PermissionsExt;

        // Comment-free, so the changing writes pass the lossless gate.
        let (_dir, path) = scratch("exposed.jsonc");
        std::fs::write(&path, r#"{"model":"opus"}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let exposed = |warnings: &[String]| {
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("644"), "{warnings:?}");
            assert!(!warnings[0].contains("sk-jsonc-never-leak"), "{warnings:?}");
        };

        let mut map = load(&path).unwrap();
        map.insert(
            "api_key".into(),
            Value::String("sk-jsonc-never-leak".into()),
        );
        exposed(&store(&path, &map).unwrap().warnings);

        let edited = edit(&path, |c| {
            c.insert("model".into(), Value::String("sonnet".into()));
        })
        .unwrap()
        .expect("a changing edit reports its write");
        exposed(&edited.warnings);

        let edited_value = edit_value(&path, |v| {
            if let Value::Object(c) = v {
                c.insert("model".into(), Value::String("opus".into()));
            }
        })
        .unwrap()
        .expect("a changing edit reports its write");
        exposed(&edited_value.warnings);

        assert!(
            edit(&path, |_| {}).unwrap().is_none(),
            "a no-op edit writes nothing"
        );
        assert!(
            edit_value(&path, |_| {}).unwrap().is_none(),
            "a no-op edit_value writes nothing"
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let private = store(&path, &map).unwrap();
        assert!(private.warnings.is_empty(), "{:?}", private.warnings);
        let edited = edit(&path, |c| {
            c.insert("model".into(), Value::String("sonnet".into()));
        })
        .unwrap()
        .expect("a changing edit reports its write");
        assert!(edited.warnings.is_empty(), "{:?}", edited.warnings);
        let edited_value = edit_value(&path, |v| {
            if let Value::Object(c) = v {
                c.insert("model".into(), Value::String("opus".into()));
            }
        })
        .unwrap()
        .expect("a changing edit reports its write");
        assert!(
            edited_value.warnings.is_empty(),
            "{:?}",
            edited_value.warnings
        );
    }
}
