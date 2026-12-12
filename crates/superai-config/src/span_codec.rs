//! Managed spans for text fragments (DOC-08): only bytes inside sentinel
//! spans are editable; everything else is preserved verbatim, fail closed.

use std::collections::HashMap;

use crate::error::{ConfigError, Result};

/// Fail-closed span error: the 1-based line plus a reason naming sentinels, never content.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {reason}")]
pub struct SpanError {
    /// 1-based line number of the offending sentinel, when known.
    pub line: usize,
    /// What failed.
    pub reason: String,
}

impl SpanError {
    fn new(line: usize, reason: impl Into<String>) -> Self {
        Self {
            line: usize::max(line, 1),
            reason: reason.into(),
        }
    }

    /// Wrap into the typed config error for `path`.
    pub fn into_config_error(self, path: &std::path::Path) -> ConfigError {
        ConfigError::InvalidSpans {
            path: path.to_path_buf(),
            reason: format!("line {}: {}", self.line, self.reason),
        }
    }
}

/// A sentinel-delimited region: `begin` is the begin-sentinel line start;
/// `end` is just past the end-sentinel line (newline included).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanRange {
    /// Span name taken from the sentinels.
    pub name: String,
    /// Byte offset of the begin-sentinel line start.
    pub begin: usize,
    /// Byte offset past the end-sentinel line (newline included).
    pub end: usize,
    /// Byte offset just past the begin-sentinel line terminator.
    pub body_start: usize,
    /// Byte offset where the end-sentinel line begins.
    pub body_end: usize,
}

/// Sentinel style: begin `{prefix} superai:begin:{name}`, end
/// `{prefix} superai:end:{name}`, each on its own line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanCodec {
    comment_prefix: String,
}

impl Default for SpanCodec {
    fn default() -> Self {
        Self::new("#")
    }
}

impl SpanCodec {
    /// Sentinels start with `comment_prefix` (non-empty, no newline).
    pub fn new(comment_prefix: &str) -> Self {
        Self {
            comment_prefix: comment_prefix.to_owned(),
        }
    }

    /// The begin-sentinel line for `name`.
    pub fn begin_sentinel(&self, name: &str) -> String {
        format!("{} superai:begin:{}", self.comment_prefix, name)
    }

    /// The end-sentinel line for `name`.
    pub fn end_sentinel(&self, name: &str) -> String {
        format!("{} superai:end:{}", self.comment_prefix, name)
    }

    /// Validate a span name: non-empty, no whitespace, no `:`.
    fn validate_name(name: &str) -> std::result::Result<(), SpanError> {
        if name.is_empty() {
            return Err(SpanError::new(1, "span name must not be empty"));
        }
        if name.chars().any(|c| c.is_whitespace() || c == ':') {
            return Err(SpanError::new(
                1,
                format!("span name `{name}` must not contain whitespace or `:`"),
            ));
        }
        Ok(())
    }

    /// Parse and validate all spans, failing closed on duplicate, partial,
    /// mis-ordered, or overlapping sentinels; ranges come back in order.
    pub fn validate(&self, text: &str) -> std::result::Result<Vec<SpanRange>, SpanError> {
        let mut begins: Vec<(&str, usize, usize, usize)> = Vec::new();
        let mut ends: Vec<(&str, usize, usize, usize)> = Vec::new(); // (name, line, offset, line_end)

        let mut offset = 0usize;
        for (idx, line) in text.split_inclusive('\n').enumerate() {
            let line_no = idx.saturating_add(1);
            if let Some(rest) = strip_sentinel(line, &self.comment_prefix, "superai:begin:") {
                let name = rest.trim_end();
                Self::validate_name(name).map_err(|e| SpanError::new(line_no, e.reason))?;
                begins.push((name, line_no, offset, offset.saturating_add(line.len())));
            } else if let Some(rest) = strip_sentinel(line, &self.comment_prefix, "superai:end:") {
                let name = rest.trim_end();
                Self::validate_name(name).map_err(|e| SpanError::new(line_no, e.reason))?;
                ends.push((name, line_no, offset, offset.saturating_add(line.len())));
            }
            offset = offset.saturating_add(line.len());
        }

        let (begin_pairs, end_counts) = pair_sentinels(&begins, &ends);

        let mut ranges = Vec::new();
        for (idx, (name, line_no, begin_offset, body_start)) in begins.iter().enumerate() {
            let (end_count, single) = begin_pairs.get(idx).copied().unwrap_or((0, None));
            ranges.push(pair_single_span(
                name,
                *line_no,
                *begin_offset,
                *body_start,
                end_count,
                single,
            )?);
        }
        for (idx, (name, line_no, _, _)) in ends.iter().enumerate() {
            let begin_count = end_counts.get(idx).copied().unwrap_or(0);
            match begin_count {
                0 => {
                    return Err(SpanError::new(
                        *line_no,
                        format!("unbalanced span `{name}`: end sentinel has no begin sentinel"),
                    ));
                }
                1 => {}
                _ => {
                    return Err(SpanError::new(
                        *line_no,
                        format!("duplicate begin sentinel for span `{name}`"),
                    ));
                }
            }
        }

        ranges.sort_by_key(|r| r.begin);
        let mut prev_end = 0usize;
        for range in &ranges {
            if range.begin < prev_end {
                return Err(SpanError::new(
                    1,
                    format!(
                        "overlapping or nested spans are not supported (`{}` overlaps a previous span)",
                        range.name
                    ),
                ));
            }
            prev_end = range.end;
        }
        Ok(ranges)
    }

    /// Find the span named `name`, if present and well-formed.
    pub fn find_span(
        &self,
        text: &str,
        name: &str,
    ) -> std::result::Result<Option<SpanRange>, SpanError> {
        Self::validate_name(name)?;
        let ranges = self.validate(text)?;
        Ok(ranges.into_iter().find(|r| r.name == name))
    }

    /// The body between the sentinels of `name`, if the span exists.
    pub fn span_body(
        &self,
        text: &str,
        name: &str,
    ) -> std::result::Result<Option<String>, SpanError> {
        match self.find_span(text, name)? {
            None => Ok(None),
            Some(range) => {
                let body = text
                    .get(range.body_start..range.body_end)
                    .map(|s| s.trim_end_matches(['\r', '\n']).to_owned())
                    .unwrap_or_default();
                Ok(Some(body))
            }
        }
    }

    /// Insert a span at the end of `text`, preserving all bytes as a prefix;
    /// fails closed on duplicates or smuggled sentinel lines.
    pub fn insert_span(
        &self,
        text: &str,
        name: &str,
        body: &str,
    ) -> std::result::Result<String, SpanError> {
        Self::validate_name(name)?;
        if self.find_span(text, name)?.is_some() {
            return Err(SpanError::new(
                1,
                format!("duplicate span `{name}` already exists"),
            ));
        }
        let mut out = String::from(text);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&self.begin_sentinel(name));
        out.push('\n');
        out.push_str(body.trim_matches('\n'));
        out.push('\n');
        out.push_str(&self.end_sentinel(name));
        out.push('\n');
        // Fail closed if the body smuggled sentinels that break validation.
        drop(self.validate(&out)?);
        Ok(out)
    }

    /// Replace the span body; everything outside stays byte-identical.
    pub fn replace_span(
        &self,
        text: &str,
        name: &str,
        body: &str,
    ) -> std::result::Result<String, SpanError> {
        Self::validate_name(name)?;
        let Some(range) = self.find_span(text, name)? else {
            return Err(SpanError::new(1, format!("span `{name}` not found")));
        };
        let mut rebuilt = String::with_capacity(text.len());
        let prefix = text.get(0..range.begin).unwrap_or_default();
        let suffix = text.get(range.end..).unwrap_or_default();
        rebuilt.push_str(prefix);
        rebuilt.push_str(&self.begin_sentinel(name));
        rebuilt.push('\n');
        rebuilt.push_str(body.trim_matches('\n'));
        rebuilt.push('\n');
        rebuilt.push_str(&self.end_sentinel(name));
        // The end line always carries a trailing newline (canonical form); a
        // leading newline in `suffix` is a blank line and stays verbatim.
        rebuilt.push('\n');
        rebuilt.push_str(suffix);
        drop(self.validate(&rebuilt)?);
        Ok(rebuilt)
    }

    /// Remove the complete span (sentinels, body, trailing newline).
    pub fn remove_span(&self, text: &str, name: &str) -> std::result::Result<String, SpanError> {
        Self::validate_name(name)?;
        let Some(range) = self.find_span(text, name)? else {
            return Err(SpanError::new(1, format!("span `{name}` not found")));
        };
        let prefix = text.get(0..range.begin).unwrap_or_default();
        let suffix = text.get(range.end..).unwrap_or_default();
        let mut out = String::with_capacity(text.len());
        out.push_str(prefix);
        out.push_str(suffix);
        drop(self.validate(&out)?);
        Ok(out)
    }

    /// The bytes outside all spans; proves an edit touched only managed content.
    pub fn outside_span_bytes(&self, text: &str) -> std::result::Result<String, SpanError> {
        let ranges = self.validate(text)?;
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for range in &ranges {
            out.push_str(text.get(cursor..range.begin).unwrap_or_default());
            cursor = range.end;
        }
        out.push_str(text.get(cursor..).unwrap_or_default());
        Ok(out)
    }

    /// Whether `a` and `b` carry byte-identical content outside all spans
    /// (span bodies may differ); `a` is validated before `b`, so its failure
    /// surfaces first.
    pub fn outside_span_bytes_equal(
        &self,
        a: &str,
        b: &str,
    ) -> std::result::Result<bool, SpanError> {
        let ranges_a = self.validate(a)?;
        let ranges_b = self.validate(b)?;
        Ok(gaps_equal(Gaps::new(a, &ranges_a), Gaps::new(b, &ranges_b)))
    }
}

struct Gaps<'t> {
    text: &'t str,
    ranges: std::slice::Iter<'t, SpanRange>,
    cursor: usize,
}

impl<'t> Gaps<'t> {
    fn new(text: &'t str, ranges: &'t [SpanRange]) -> Self {
        Self {
            text,
            ranges: ranges.iter(),
            cursor: 0,
        }
    }
}

impl<'t> Iterator for Gaps<'t> {
    type Item = &'t str;

    fn next(&mut self) -> Option<&'t str> {
        match self.ranges.next() {
            Some(range) => {
                let gap = self.text.get(self.cursor..range.begin).unwrap_or_default();
                self.cursor = range.end;
                Some(gap)
            }
            None if self.cursor < self.text.len() => {
                let gap = self.text.get(self.cursor..).unwrap_or_default();
                self.cursor = self.text.len();
                Some(gap)
            }
            None => None,
        }
    }
}

fn gaps_equal(mut ga: Gaps<'_>, mut gb: Gaps<'_>) -> bool {
    let mut chunk_a: &[u8] = &[];
    let mut chunk_b: &[u8] = &[];
    loop {
        while chunk_a.is_empty()
            && let Some(gap) = ga.next()
        {
            chunk_a = gap.as_bytes();
        }
        while chunk_b.is_empty()
            && let Some(gap) = gb.next()
        {
            chunk_b = gap.as_bytes();
        }
        if chunk_a.is_empty() || chunk_b.is_empty() {
            return chunk_a.is_empty() && chunk_b.is_empty();
        }
        let n = usize::min(chunk_a.len(), chunk_b.len());
        let (head_a, tail_a) = chunk_a.split_at(n);
        let (head_b, tail_b) = chunk_b.split_at(n);
        if head_a != head_b {
            return false;
        }
        chunk_a = tail_a;
        chunk_b = tail_b;
    }
}

const LINEAR_PAIRING_SENTINEL_LIMIT: usize = 64;

fn pair_sentinels(
    begins: &[(&str, usize, usize, usize)],
    ends: &[(&str, usize, usize, usize)],
) -> (Vec<(usize, Option<(usize, usize, usize)>)>, Vec<usize>) {
    if begins.len().saturating_add(ends.len()) <= LINEAR_PAIRING_SENTINEL_LIMIT {
        let begin_pairs = begins
            .iter()
            .map(|(name, _, _, _)| scan_end_match(ends, name))
            .collect();
        let end_counts = ends
            .iter()
            .map(|(name, _, _, _)| scan_begin_count(begins, name))
            .collect();
        return (begin_pairs, end_counts);
    }
    let mut ends_by_name: HashMap<&str, Vec<(usize, usize, usize)>> = HashMap::new();
    for (name, line_no, offset, line_end) in ends {
        ends_by_name
            .entry(name)
            .or_default()
            .push((*line_no, *offset, *line_end));
    }
    let mut begin_counts: HashMap<&str, usize> = HashMap::new();
    for (name, _, _, _) in begins {
        *begin_counts.entry(name).or_default() += 1;
    }
    let mut begin_pairs = Vec::with_capacity(begins.len());
    for (name, _, _, _) in begins {
        let matching = ends_by_name.get(*name).map_or(&[][..], Vec::as_slice);
        match matching.len() {
            0 => begin_pairs.push((0, None)),
            1 => {
                let one = matching.first().copied();
                begin_pairs.push((1, one));
            }
            _ => begin_pairs.push((matching.len(), None)),
        }
    }
    let end_counts = ends
        .iter()
        .map(|(name, _, _, _)| begin_counts.get(*name).copied().unwrap_or(0))
        .collect();
    (begin_pairs, end_counts)
}

fn strip_sentinel<'a>(line: &'a str, comment_prefix: &str, directive: &str) -> Option<&'a str> {
    line.strip_prefix(comment_prefix)?
        .strip_prefix(' ')?
        .strip_prefix(directive)
}

fn scan_end_match(
    ends: &[(&str, usize, usize, usize)],
    name: &str,
) -> (usize, Option<(usize, usize, usize)>) {
    let mut count = 0usize;
    let mut single = None;
    for (end_name, line_no, offset, line_end) in ends {
        if *end_name == name {
            count = count.saturating_add(1);
            single = Some((*line_no, *offset, *line_end));
        }
    }
    (count, single)
}

fn scan_begin_count(begins: &[(&str, usize, usize, usize)], name: &str) -> usize {
    begins
        .iter()
        .filter(|(begin_name, _, _, _)| *begin_name == name)
        .count()
}

fn pair_single_span(
    name: &str,
    line_no: usize,
    begin_offset: usize,
    body_start: usize,
    end_count: usize,
    single: Option<(usize, usize, usize)>,
) -> std::result::Result<SpanRange, SpanError> {
    let one = match (end_count, single) {
        (0, _) => {
            return Err(SpanError::new(
                line_no,
                format!("unbalanced span `{name}`: begin sentinel has no end sentinel"),
            ));
        }
        (1, Some(one)) => one,
        _ => {
            return Err(SpanError::new(
                line_no,
                format!("duplicate end sentinel for span `{name}`"),
            ));
        }
    };
    if one.1 < begin_offset {
        return Err(SpanError::new(
            line_no,
            format!("unbalanced span `{name}`: end sentinel precedes begin"),
        ));
    }
    Ok(SpanRange {
        name: name.to_owned(),
        begin: begin_offset,
        end: one.2,
        body_start,
        body_end: one.1,
    })
}

/// Convenience: validate spans in `text` mapped to the typed config error.
pub fn ensure_valid_spans(text: &str, path: &std::path::Path) -> Result<Vec<SpanRange>> {
    SpanCodec::default()
        .validate(text)
        .map_err(|e| e.into_config_error(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_many_distinct_spans_in_position_order() {
        // Pairing is per-name; a fragment stuffed with sentinel lines must
        // still report every span, in order, without cross-name confusion.
        let codec = SpanCodec::default();
        let mut text = String::new();
        for i in 0..500 {
            let name = format!("span{i}");
            let inserted = codec.insert_span(&text, &name, "body").unwrap();
            text = inserted;
        }
        let ranges = codec.validate(&text).unwrap();
        assert_eq!(ranges.len(), 500);
        let offsets: Vec<usize> = ranges.iter().map(|r| r.begin).collect();
        let mut sorted = offsets.clone();
        sorted.sort_unstable();
        assert_eq!(offsets, sorted, "ranges must be position-ordered");
        assert!(codec.find_span(&text, "span499").unwrap().is_some());
    }

    #[test]
    fn insert_find_and_read_span_body() {
        let codec = SpanCodec::default();
        let base = "prelude line\n";
        let text = codec
            .insert_span(base, "managed", "owned body\nsecond line")
            .unwrap();
        assert_eq!(
            text,
            "prelude line\n# superai:begin:managed\nowned body\nsecond line\n# superai:end:managed\n"
        );
        let span = codec.find_span(&text, "managed").unwrap().unwrap();
        assert_eq!(span.name, "managed");
        assert_eq!(
            codec.span_body(&text, "managed").unwrap().unwrap(),
            "owned body\nsecond line"
        );
        assert!(codec.find_span(&text, "absent").unwrap().is_none());
    }

    #[test]
    fn insert_adds_separator_newline_when_missing() {
        let codec = SpanCodec::default();
        let text = codec
            .insert_span("no trailing newline", "x", "body")
            .unwrap();
        assert_eq!(
            text,
            "no trailing newline\n# superai:begin:x\nbody\n# superai:end:x\n"
        );
    }

    #[test]
    fn insert_into_empty_fragment() {
        let codec = SpanCodec::default();
        let text = codec.insert_span("", "x", "body").unwrap();
        assert_eq!(text, "# superai:begin:x\nbody\n# superai:end:x\n");
    }

    #[test]
    fn insert_existing_span_fails_closed() {
        let codec = SpanCodec::default();
        let text = codec.insert_span("", "x", "body").unwrap();
        let err = codec.insert_span(&text, "x", "other").unwrap_err();
        assert!(err.reason.contains("duplicate"), "{}", err.reason);
    }

    #[test]
    fn duplicate_begin_sentinels_fail_closed() {
        let text = "a\n# superai:begin:x\none\n# superai:begin:x\ntwo\n# superai:end:x\n";
        let err = SpanCodec::default().validate(text).unwrap_err();
        assert!(err.reason.contains("duplicate"), "{}", err.reason);
        assert!(err.reason.contains('x'));
    }

    #[test]
    fn duplicate_end_sentinels_fail_closed() {
        let text = "# superai:begin:x\none\n# superai:end:x\n# superai:end:x\n";
        let err = SpanCodec::default().validate(text).unwrap_err();
        assert!(err.reason.contains("duplicate"), "{}", err.reason);
    }

    #[test]
    fn unbalanced_begin_without_end_fails_closed() {
        let err = SpanCodec::default()
            .validate("# superai:begin:x\nbody\n")
            .unwrap_err();
        assert!(err.reason.contains("unbalanced"), "{}", err.reason);
        assert_eq!(err.line, 1);
    }

    #[test]
    fn orphan_end_sentinel_fails_closed() {
        let err = SpanCodec::default()
            .validate("body\n# superai:end:x\n")
            .unwrap_err();
        assert!(err.reason.contains("unbalanced"), "{}", err.reason);
    }

    #[test]
    fn end_before_begin_fails_closed() {
        let text = "# superai:end:x\n# superai:begin:x\n";
        let err = SpanCodec::default().validate(text).unwrap_err();
        assert!(err.reason.contains("unbalanced"), "{}", err.reason);
    }

    #[test]
    fn nested_and_overlapping_spans_fail_closed() {
        let text = "# superai:begin:outer\n# superai:begin:inner\nx\n# superai:end:inner\n# superai:end:outer\n";
        let err = SpanCodec::default().validate(text).unwrap_err();
        assert!(
            err.reason.contains("overlap") || err.reason.contains("nested"),
            "{}",
            err.reason
        );
    }

    #[test]
    fn sentinel_line_smuggled_into_body_fails_on_insert() {
        let codec = SpanCodec::default();
        let base = codec.insert_span("", "x", "body").unwrap();
        let err = codec
            .insert_span(&base, "x", "# superai:begin:x\nsmuggle")
            .unwrap_err();
        assert!(err.reason.contains("duplicate"), "{}", err.reason);
    }

    #[test]
    fn remove_span_preserves_every_outside_byte() {
        let codec = SpanCodec::default();
        let original = "before\n# superai:begin:x\nowned\n# superai:end:x\nafter\n";
        let removed = codec.remove_span(original, "x").unwrap();
        assert_eq!(removed, "before\nafter\n");
        // Round trip: removing an inserted span restores the base text.
        let base = "base text\n";
        let inserted = codec.insert_span(base, "x", "owned").unwrap();
        assert_eq!(codec.remove_span(&inserted, "x").unwrap(), base);
    }

    #[test]
    fn remove_absent_span_errors() {
        let err = SpanCodec::default()
            .remove_span("plain text\n", "x")
            .unwrap_err();
        assert!(err.reason.contains("not found"), "{}", err.reason);
    }

    #[test]
    fn replace_span_preserves_outside_bytes_exactly() {
        let codec = SpanCodec::default();
        let original = "header # keep\n# superai:begin:x\nold body\n# superai:end:x\ntail\n";
        let replaced = codec.replace_span(original, "x", "new body").unwrap();
        assert_eq!(
            replaced,
            "header # keep\n# superai:begin:x\nnew body\n# superai:end:x\ntail\n"
        );
        let two = codec.insert_span(&replaced, "y", "y body").unwrap();
        let replaced_two = codec.replace_span(&two, "y", "changed").unwrap();
        assert!(replaced_two.contains("new body"));
        assert!(replaced_two.contains("changed"));
        assert!(replaced_two.contains("tail"));
    }

    #[test]
    fn outside_span_bytes_excludes_complete_spans_only() {
        let codec = SpanCodec::default();
        let text = "a\n# superai:begin:x\nsecretish\n# superai:end:x\nb\n";
        assert_eq!(codec.outside_span_bytes(text).unwrap(), "a\nb\n");
    }

    #[test]
    fn outside_span_bytes_equal_agrees_with_concatenated_outside_bytes() {
        let codec = SpanCodec::default();
        let mut rng = Rng(0x5eed_1234);
        for case in 0..400u32 {
            let mut text = random_prelude(&mut rng, case);
            let span_count = rng.below(5);
            for i in 0..span_count {
                let name = format!("s{case}_{i}");
                let body = random_body(&mut rng);
                text = codec.insert_span(&text, &name, &body).unwrap();
            }
            if rng.below(4) == 0 {
                text = text.replace('\n', "\r\n");
            }
            let variant = random_variant(&codec, &mut rng, &text);
            let expected = match codec.outside_span_bytes(&text) {
                Err(e) => Err(e),
                Ok(a_outside) => match codec.outside_span_bytes(&variant) {
                    Err(e) => Err(e),
                    Ok(b_outside) => Ok(a_outside == b_outside),
                },
            };
            let got = codec.outside_span_bytes_equal(&text, &variant);
            assert_eq!(
                got, expected,
                "case {case}: streaming gate diverged from the scalar oracle\ntext: {text:?}\nvariant: {variant:?}"
            );
        }
    }

    fn random_variant(codec: &SpanCodec, rng: &mut Rng, text: &str) -> String {
        let ranges = codec.validate(text).expect("fixture must validate");
        let pick = rng.below(4);
        if pick == 0 || ranges.is_empty() {
            let mut edit = text.to_owned();
            if rng.below(2) == 0 {
                edit.push_str("outside junk\n");
            } else {
                edit.insert_str(0, "junk outside\n");
            }
            return edit;
        }
        let name = ranges
            .get(rng.below(ranges.len()))
            .map(|r| r.name.as_str())
            .unwrap_or_default()
            .to_owned();
        match pick {
            1 => codec
                .replace_span(text, &name, &random_body(rng))
                .unwrap_or_else(|_| text.to_owned()),
            2 => {
                let removed = codec
                    .remove_span(text, &name)
                    .unwrap_or_else(|_| text.to_owned());
                codec
                    .insert_span(&removed, &name, &random_body(rng))
                    .unwrap_or(removed)
            }
            _ => {
                let mut smuggled = text.to_owned();
                smuggled.push_str("# superai:begin:");
                smuggled.push_str(&name);
                smuggled.push('\n');
                smuggled
            }
        }
    }

    fn random_prelude(rng: &mut Rng, salt: u32) -> String {
        let mut text = String::new();
        for line in 0..rng.below(4) {
            text.push_str("prelude ");
            text.push_str(&salt.to_string());
            text.push(' ');
            text.push_str(&(line * 7).to_string());
            text.push('\n');
        }
        text
    }

    fn random_body(rng: &mut Rng) -> String {
        let mut body = String::new();
        for _ in 0..rng.below(4) {
            for _ in 0..rng.below(12) {
                body.push(['a', 'b', 'c', ' ', '=', '9'][rng.below(6)]);
            }
            body.push('\n');
        }
        body
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % (n.max(1) as u64)).unwrap_or(0)
        }
    }

    #[test]
    fn crlf_fragment_span_body_pinned_shape() {
        let codec = SpanCodec::default();
        let lf = codec.insert_span("", "x", "body").unwrap();
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(crlf, "# superai:begin:x\r\nbody\r\n# superai:end:x\r\n");
        assert_eq!(codec.span_body(&crlf, "x").unwrap().unwrap(), "body");
        let range = codec.find_span(&crlf, "x").unwrap().unwrap();
        assert_eq!(range.body_start, "# superai:begin:x\r\n".len());
        assert_eq!(
            range.body_end,
            range.body_start + "body\r\n".len(),
            "body ends where the end-sentinel line begins"
        );
    }

    #[test]
    fn span_body_at_eof_without_trailing_newline() {
        let codec = SpanCodec::default();
        let ascii = "# superai:begin:x\nbodyXYZ\n# superai:end:x";
        assert_eq!(codec.span_body(ascii, "x").unwrap().unwrap(), "bodyXYZ");
        let utf8 = "# superai:begin:x\ncaf\u{e9}\n# superai:end:x";
        assert_eq!(codec.span_body(utf8, "x").unwrap().unwrap(), "caf\u{e9}");
        let crlf_eof = "# superai:begin:x\r\nbody\r\n# superai:end:x";
        assert_eq!(codec.span_body(crlf_eof, "x").unwrap().unwrap(), "body");
    }

    #[test]
    fn custom_comment_prefix_and_crlf_tolerant_names() {
        let codec = SpanCodec::new("//");
        let text = codec.insert_span("js\n", "cfg", "v=1").unwrap();
        assert!(text.contains("// superai:begin:cfg"));
        assert!(codec.find_span(&text, "cfg").unwrap().is_some());
        // CRLF file: sentinel lines end with \r\n, names still parse.
        let crlf = text.replace('\n', "\r\n");
        assert!(codec.find_span(&crlf, "cfg").unwrap().is_some());
    }

    #[test]
    fn invalid_span_names_rejected() {
        SpanCodec::default()
            .insert_span("", "has space", "b")
            .unwrap_err();
        SpanCodec::default().insert_span("", "", "b").unwrap_err();
        SpanCodec::default()
            .insert_span("", "a:b", "b")
            .unwrap_err();
    }

    #[test]
    fn ensure_valid_spans_maps_to_typed_config_error() {
        let err = ensure_valid_spans("# superai:begin:x\n", std::path::Path::new("/f/frag.txt"))
            .unwrap_err();
        match err {
            ConfigError::InvalidSpans { path, reason } => {
                assert_eq!(path, std::path::Path::new("/f/frag.txt"));
                assert!(reason.contains("unbalanced"), "{reason}");
            }
            other => panic!("wrong error: {other:?}"),
        }
    }
}
