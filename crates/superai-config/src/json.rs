use std::path::Path;

use serde::de::{self, Deserialize, MapAccess, SeqAccess, Visitor};
use serde_json::map::Entry;
use serde_json::{Map, Number, Value};

use crate::error::{ConfigError, Result};

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            fn visit_bool<E>(self, v: bool) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StrictValue(Value::Bool(v)))
            }

            fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StrictValue(Value::Number(Number::from(v))))
            }

            fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StrictValue(Value::Number(Number::from(v))))
            }

            fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Number::from_f64(v).map_or_else(
                    || Err(de::Error::custom("invalid f64")),
                    |n| Ok(StrictValue(Value::Number(n))),
                )
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StrictValue(Value::String(v.to_owned())))
            }

            fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StrictValue(Value::String(v)))
            }

            fn visit_borrowed_str<E>(self, v: &'de str) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StrictValue(Value::String(v.to_owned())))
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StrictValue(Value::Null))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StrictValue(Value::Null))
            }

            #[expect(clippy::excessive_nesting, reason = "visitor boilerplate")]
            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut vec = Vec::new();
                while let Some(elem) = seq.next_element::<StrictValue>()? {
                    vec.push(elem.0);
                }
                Ok(StrictValue(Value::Array(vec)))
            }

            #[expect(clippy::excessive_nesting, reason = "visitor boilerplate")]
            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut m = Map::new();
                while let Some((key, value)) = map.next_entry::<String, StrictValue>()? {
                    match m.entry(key) {
                        Entry::Occupied(existing) => {
                            return Err(de::Error::custom(format!(
                                "duplicate key `{}`",
                                existing.key()
                            )));
                        }
                        Entry::Vacant(slot) => {
                            slot.insert(value.0);
                        }
                    }
                }
                Ok(StrictValue(Value::Object(m)))
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

pub(crate) fn parse_strict_raw(text: &str) -> std::result::Result<Value, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(text);
    let v = StrictValue::deserialize(&mut de)?;
    de.end()?;
    Ok(v.0)
}

pub(crate) fn parse_strict(text: &str, path: &Path) -> Result<Value> {
    parse_strict_raw(text).map_err(|source| ConfigError::Json {
        path: path.to_path_buf(),
        source,
    })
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

fn value_from_text(text: &str, path: &Path) -> Result<Value> {
    if text.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    parse_strict(text, path)
}

fn load_value_with_snapshot(path: &Path) -> Result<(Value, crate::snapshot::Snapshot)> {
    let (text, snap) = read_fresh(path)?;
    Ok((value_from_text(&text, path)?, snap))
}

/// Read fresh; a missing or whitespace-only file reads as an empty object.
/// The root must be an object; use [`load_value`] for arbitrary roots.
pub fn load(path: &Path) -> Result<Map<String, Value>> {
    match load_value_with_snapshot(path)?.0 {
        Value::Object(map) => Ok(map),
        _ => Err(ConfigError::NotAnObject {
            path: path.to_path_buf(),
        }),
    }
}

/// Read fresh preserving any root type, strict as [`load`]; missing reads
/// as an empty object, so distinguish missing via `path.exists()`.
pub fn load_value(path: &Path) -> Result<Value> {
    Ok(load_value_with_snapshot(path)?.0)
}

fn serialize_value(path: &Path, value: &impl serde::Serialize) -> Result<String> {
    let mut text = serde_json::to_string_pretty(value).map_err(|source| ConfigError::Json {
        path: path.to_path_buf(),
        source,
    })?;
    text.push('\n');
    Ok(text)
}

fn store_text(
    path: &Path,
    text: &str,
    expected: Option<&crate::snapshot::Snapshot>,
) -> Result<crate::transaction::FileCommitReport> {
    crate::transaction::commit_file_expecting(
        "json-store",
        path,
        text.as_bytes(),
        crate::document::DocumentKind::StrictJson,
        expected,
    )
}

/// Back up, then write pretty-printed JSON with a trailing newline; key
/// order and unknown values survive. No-op edits: use [`edit`].
pub fn store(
    path: &Path,
    config: &Map<String, Value>,
) -> Result<crate::transaction::FileCommitReport> {
    let text = serialize_value(path, config)?;
    store_text(path, &text, None)
}

/// Back up, then write any root through the mutation boundary, returning its
/// [`FileCommitReport`](crate::transaction::FileCommitReport) (backup, digest
/// and warnings); unlike [`store`] a non-object root survives for raw-editor use.
pub fn store_value(path: &Path, value: &Value) -> Result<crate::transaction::FileCommitReport> {
    store_value_expecting(path, value, None)
}

/// [`store_value`] refusing a foreign edit made since the read.
pub(crate) fn store_value_expecting(
    path: &Path,
    value: &Value,
    expected: Option<&crate::snapshot::Snapshot>,
) -> Result<crate::transaction::FileCommitReport> {
    let text = serialize_value(path, value)?;
    store_text(path, &text, expected)
}

/// Read fresh, apply `edit`, write back only if the value changed: no-op
/// edits perform no write and no backup.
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
    store_value_expecting(path, &Value::Object(config), Some(&expected)).map(Some)
}

/// [`edit`] over [`Value`], preserving any root; no-ops stay byte-identical.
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

/// DOC-10 disclosure when a changing write must reformat surrounding
/// layout; `None` when the text already matches the codec's output.
pub fn formatting_change_warning(text: &str) -> Option<&'static str> {
    if text.trim().is_empty() {
        return None;
    }
    let value = serde_json::from_str::<Value>(text).ok()?;
    let bytes = text.as_bytes();
    let mut canonical = CanonicalPretty {
        expected: bytes,
        pos: 0,
    };
    let matches = serde_json::to_writer_pretty(&mut canonical, &value).is_ok()
        && canonical.pos + 1 == bytes.len()
        && bytes.last() == Some(&b'\n');
    if matches {
        None
    } else {
        Some(
            "strict json codec normalizes whitespace and indentation on changing writes; \
             surrounding formatting will change even where semantics do not",
        )
    }
}

struct CanonicalPretty<'a> {
    expected: &'a [u8],
    pos: usize,
}

impl std::io::Write for CanonicalPretty<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let end = self.pos + buf.len();
        if self.expected.get(self.pos..end) != Some(buf) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not canonical pretty json",
            ));
        }
        self.pos = end;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (crate::test_util::TempDir, std::path::PathBuf) {
        let dir = crate::test_util::temp_dir_unique("config-json");
        let path = dir.join(name);
        (dir, path)
    }

    #[test]
    fn missing_file_loads_as_empty() {
        let (_dir, path) = scratch("absent.json");
        drop(std::fs::remove_file(&path));
        assert!(load(&path).unwrap().is_empty());
    }

    #[test]
    fn load_value_missing_is_empty_object() {
        let (_dir, path) = scratch("absent_value.json");
        drop(std::fs::remove_file(&path));
        assert_eq!(load_value(&path).unwrap(), Value::Object(Map::new()));
    }

    #[test]
    fn edit_preserves_unmodelled_keys_and_their_order() {
        let (_dir, path) = scratch("roundtrip.json");
        std::fs::write(&path, r#"{"zzz":1,"model":"opus","aaa":{"nested":true}}"#).unwrap();

        edit(&path, |c| {
            c.insert("model".into(), Value::String("sonnet".into()));
        })
        .unwrap();

        let after = load(&path).unwrap();
        let keys: Vec<&str> = after.keys().map(String::as_str).collect();
        assert_eq!(keys, ["zzz", "model", "aaa"]);
        assert_eq!(after["model"], Value::String("sonnet".into()));
        assert_eq!(after["aaa"]["nested"], Value::Bool(true));
    }

    #[test]
    fn writing_leaves_a_backup_of_the_previous_contents() {
        let (_dir, path) = scratch("backed-up.json");
        std::fs::write(&path, r#"{"model":"opus"}"#).unwrap();

        edit(&path, |c| {
            c.insert("model".into(), Value::String("sonnet".into()));
        })
        .unwrap();

        let backups: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("backed-up.json.bak.")
            })
            .collect();
        assert!(!backups.is_empty(), "no backup written");

        let restored = std::fs::read_to_string(backups[0].path()).unwrap();
        assert!(restored.contains("opus"));
        for b in backups {
            drop(std::fs::remove_file(b.path()));
        }
    }

    #[test]
    fn strict_rejects_duplicate_keys_top_level() {
        let err = parse_strict_raw(r#"{"a":1,"a":2}"#).unwrap_err();
        assert!(err.to_string().contains("duplicate key"), "{err}");
    }

    #[test]
    fn strict_rejects_duplicate_keys_nested() {
        let err = parse_strict_raw(r#"{"outer":{"x":1,"x":2}}"#).unwrap_err();
        assert!(err.to_string().contains("duplicate key"), "{err}");
    }

    #[test]
    fn strict_rejects_duplicate_keys_in_array_objects() {
        let err = parse_strict_raw(r#"[{"a":1,"a":2}]"#).unwrap_err();
        assert!(err.to_string().contains("duplicate key"), "{err}");
    }

    #[test]
    fn duplicate_keys_with_unicode_escape_are_detected() {
        // \u0061 decodes to 'a', so {"\u0061":1,"a":2} is a duplicate.
        let err = parse_strict_raw("{\"\\u0061\":1,\"a\":2}").unwrap_err();
        assert!(err.to_string().contains("duplicate key"), "{err}");
    }

    #[test]
    fn load_rejects_duplicate_keys_on_disk() {
        let (_dir, path) = scratch("dup.json");
        std::fs::write(&path, r#"{"a":1,"a":2}"#).unwrap();
        let err = load(&path).unwrap_err();
        match err {
            ConfigError::Json { source, .. } => {
                assert!(source.to_string().contains("duplicate key"));
            }
            other => panic!("wrong error: {other:?}"),
        }
    }

    #[test]
    fn strict_allows_valid_json() {
        let v = parse_strict_raw(r#"{"a":1,"b":[1,2,3]}"#).unwrap();
        assert_eq!(v["a"], Value::Number(Number::from(1)));
    }

    #[test]
    fn float_and_int_are_distinct() {
        let int_val = parse_strict_raw(r#"{"n":1}"#).unwrap();
        let float_val = parse_strict_raw(r#"{"n":1.0}"#).unwrap();
        let int_n = int_val["n"].as_number().unwrap();
        let float_n = float_val["n"].as_number().unwrap();
        assert!(int_n.is_i64());
        assert!(float_n.is_f64());
        assert_ne!(int_n, float_n);
        let int_str = serde_json::to_string(int_val.get("n").unwrap()).unwrap();
        let float_str = serde_json::to_string(float_val.get("n").unwrap()).unwrap();
        assert_eq!(int_str, "1");
        assert_eq!(float_str, "1.0");
    }

    #[test]
    fn deterministic_insertion_appends() {
        let (_dir, path) = scratch("insertion.json");
        std::fs::write(&path, r#"{"a":1,"b":2}"#).unwrap();
        edit(&path, |c| {
            c.insert("c".into(), Value::Number(Number::from(3)));
            c.insert("d".into(), Value::Number(Number::from(4)));
        })
        .unwrap();
        let after = load(&path).unwrap();
        let keys: Vec<&str> = after.keys().map(String::as_str).collect();
        assert_eq!(keys, ["a", "b", "c", "d"]);
    }

    #[test]
    fn load_value_preserves_arbitrary_root_types() {
        let (_dir, path) = scratch("root_array.json");
        std::fs::write(&path, "[1,2,3]").unwrap();
        let v = load_value(&path).unwrap();
        assert_eq!(
            v,
            Value::Array(vec![
                Value::Number(1.into()),
                Value::Number(2.into()),
                Value::Number(3.into())
            ])
        );

        let (_dir, path2) = scratch("root_string.json");
        std::fs::write(&path2, r#""hello""#).unwrap();
        assert_eq!(load_value(&path2).unwrap(), Value::String("hello".into()));

        let (_dir, path3) = scratch("root_number.json");
        std::fs::write(&path3, "42").unwrap();
        assert_eq!(load_value(&path3).unwrap(), Value::Number(Number::from(42)));

        let (_dir, path4) = scratch("root_bool.json");
        std::fs::write(&path4, "true").unwrap();
        assert_eq!(load_value(&path4).unwrap(), Value::Bool(true));
    }

    #[test]
    fn load_rejects_non_object_root() {
        let (_dir, path) = scratch("non_object.json");
        std::fs::write(&path, "[1,2,3]").unwrap();
        let err = load(&path).unwrap_err();
        match err {
            ConfigError::NotAnObject { .. } => {}
            other => panic!("expected NotAnObject, got {other:?}"),
        }
    }

    #[test]
    fn no_op_preserves_byte_identity() {
        let (_dir, path) = scratch("noop.json");
        let original = "{\n  \"a\": 1,\n  \"b\": 2\n}\n";
        std::fs::write(&path, original).unwrap();
        let before = std::fs::read(&path).unwrap();

        edit(&path, |_| {}).unwrap();

        let after = std::fs::read(&path).unwrap();
        assert_eq!(before, after, "no-op must be byte identical");

        let backups: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("noop.json.bak.")
            })
            .collect();
        assert!(backups.is_empty(), "no-op should not create backup");
        for b in backups {
            drop(std::fs::remove_file(b.path()));
        }
    }

    #[test]
    fn no_op_with_minified_input_is_preserved() {
        let (_dir, path) = scratch("noop_min.json");
        let original = r#"{"zz":1,"aa":2}"#;
        std::fs::write(&path, original).unwrap();
        let before = std::fs::read(&path).unwrap();
        edit(&path, |_| {}).unwrap();
        let after = std::fs::read(&path).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn comments_are_rejected_in_strict_json() {
        let err = parse_strict_raw(
            r#"{"a":1 // comment
}"#,
        )
        .unwrap_err();
        assert!(!err.to_string().contains("duplicate"));
    }

    #[test]
    fn trailing_commas_are_rejected_in_strict_json() {
        let err = parse_strict_raw(r#"{"a":1,}"#).unwrap_err();
        assert!(err.to_string().contains("trailing comma") || err.to_string().contains("expected"));
    }

    #[test]
    fn store_value_preserves_root_type() {
        let (_dir, path) = scratch("store_raw.json");
        drop(std::fs::remove_file(&path));
        let val = Value::Array(vec![Value::Number(1.into()), Value::Number(2.into())]);
        store_value(&path, &val).unwrap();
        let loaded = load_value(&path).unwrap();
        assert_eq!(loaded, val);
    }

    #[test]
    fn bom_is_not_stripped_in_strict_json() {
        let (_dir, path) = scratch("bom.json");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"{\"a\":1}");
        std::fs::write(&path, bytes).unwrap();
        match load(&path) {
            Err(ConfigError::Json { .. }) => {}
            other => panic!("expected Json error for BOM-prefixed json, got {other:?}"),
        }
    }

    #[test]
    fn staging_gate_refuses_bom_strict_json_bytes() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"{\"a\":1}");
        let verdict = crate::document::validate_bytes_for_kind(
            &bytes,
            crate::document::DocumentKind::StrictJson,
            Path::new("bom.json"),
        );
        assert!(
            verdict.is_err(),
            "staging gate must refuse BOM'd strict json"
        );
    }

    #[test]
    fn staging_gate_is_lenient_where_strict_parse_rejects() {
        let dup = "{\"a\":1,\"a\":2}";
        let lenient = crate::document::validate_bytes_for_kind(
            dup.as_bytes(),
            crate::document::DocumentKind::StrictJson,
            Path::new("dup.json"),
        );
        assert!(
            lenient.is_ok(),
            "staging gate is deliberately last-wins on duplicate keys"
        );
        assert!(
            parse_strict_raw(dup).is_err(),
            "strict read-side parse must reject duplicate keys"
        );
    }

    #[test]
    fn formatting_change_warning_edges() {
        assert_eq!(formatting_change_warning(""), None);
        assert_eq!(formatting_change_warning("   \n"), None);
        assert_eq!(formatting_change_warning("not json"), None);
        assert_eq!(formatting_change_warning("{\n  \"a\": 1\n}\n"), None);
        assert_eq!(formatting_change_warning("42\n"), None);
        assert!(formatting_change_warning("{\"a\":1}").is_some());
        assert!(formatting_change_warning("{\n  \"a\": 1\n}").is_some());
        assert!(formatting_change_warning("{\n    \"a\": 1\n}\n").is_some());
    }

    #[test]
    fn edit_refuses_when_the_file_changes_during_the_closure() {
        let (_dir, path) = scratch("conflict.json");
        std::fs::write(&path, "{\"a\":1}\n").unwrap();
        let foreign = path.clone();
        let err = edit(&path, move |config| {
            std::fs::write(&foreign, "{\"a\":2}\n").unwrap();
            config.insert("b".into(), Value::Number(2.into()));
        })
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::ConcurrentModification { .. }),
            "expected conflict, got {err:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":2}\n");
        drop(std::fs::remove_file(&path));
    }

    /// Each of `store`, `edit` and `edit_value` reports a key written into a
    /// file others can read, stays silent on a private file and on a no-op.
    #[cfg(unix)]
    #[test]
    fn store_and_edits_surface_exposure_warning_on_readable_secret_json() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, path) = scratch("exposed.json");
        std::fs::write(&path, r#"{"model":"opus"}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let exposed = |warnings: &[String]| {
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("644"), "{warnings:?}");
            assert!(!warnings[0].contains("sk-json-never-leak"), "{warnings:?}");
        };

        let mut map = load(&path).unwrap();
        map.insert("api_key".into(), Value::String("sk-json-never-leak".into()));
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
