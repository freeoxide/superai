use std::fmt::Write as _;
use std::path::Path;

use toml_edit::DocumentMut;

use crate::error::{ConfigError, Result};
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

fn parse_document(text: &str, path: &Path) -> Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .map_err(|source| ConfigError::Toml {
            path: path.to_path_buf(),
            source,
        })
}

pub(crate) fn load_with_snapshot(
    path: &Path,
) -> Result<(DocumentMut, String, crate::snapshot::Snapshot)> {
    let (text, snap) = read_fresh(path)?;
    let doc = parse_document(&text, path)?;
    Ok((doc, text, snap))
}

/// Read fresh; `toml_edit` keeps comments, order, whitespace, and layout,
/// so writes touch only what changed (DOC-04).
pub fn load(path: &Path) -> Result<DocumentMut> {
    Ok(load_with_snapshot(path)?.0)
}

fn store_text(
    path: &Path,
    text: &str,
    expected: Option<&crate::snapshot::Snapshot>,
) -> Result<crate::transaction::FileCommitReport> {
    crate::transaction::commit_file_expecting(
        "toml-store",
        path,
        text.as_bytes(),
        crate::document::DocumentKind::Toml,
        expected,
    )
}

/// Back up, then write through the mutation boundary, returning its
/// [`FileCommitReport`](crate::transaction::FileCommitReport) (backup, digest
/// and warnings); no typed struct is ever serialized over the source document (DOC-04).
pub fn store(path: &Path, doc: &DocumentMut) -> Result<crate::transaction::FileCommitReport> {
    store_expecting(path, doc, None)
}

/// [`store`] refusing a foreign edit made since the read.
pub(crate) fn store_expecting(
    path: &Path,
    doc: &DocumentMut,
    expected: Option<&crate::snapshot::Snapshot>,
) -> Result<crate::transaction::FileCommitReport> {
    store_text(path, &doc.to_string(), expected)
}

/// Read fresh, apply `edit`, write back only if changed; no-ops keep the
/// original bytes, changing writes normalize CRLF to LF.
pub fn edit<F>(path: &Path, edit: F) -> Result<Option<crate::transaction::FileCommitReport>>
where
    F: FnOnce(&mut DocumentMut),
{
    let (mut doc, _text, expected) = load_with_snapshot(path)?;
    let before = doc.to_string();
    edit(&mut doc);
    let after = doc.to_string();
    if before == after {
        return Ok(None);
    }
    store_expecting(path, &doc, Some(&expected)).map(Some)
}

/// DOC-10 disclosure: changing writes normalize CRLF to LF and may not
/// round-trip decor byte-identically; `None` when layout already matches.
pub fn formatting_change_warning(text: &str) -> Option<&'static str> {
    if text.trim().is_empty() {
        return None;
    }
    if text.contains("\r\n") {
        return Some(
            "toml codec normalizes CRLF to LF on changing writes; \
             surrounding formatting will change even where semantics do not",
        );
    }
    match text.parse::<DocumentMut>() {
        Ok(doc) => {
            let mut rendered = RenderedEq {
                expected: text,
                pos: 0,
            };
            let matches = write!(rendered, "{doc}").is_ok() && rendered.pos == text.len();
            if matches {
                None
            } else {
                Some(
                    "toml codec cannot round-trip this document's decor byte-identically; \
                     surrounding formatting will change even where semantics do not",
                )
            }
        }
        Err(_) => None,
    }
}

struct RenderedEq<'a> {
    expected: &'a str,
    pos: usize,
}

impl std::fmt::Write for RenderedEq<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.pos + s.len();
        if self.expected.get(self.pos..end) != Some(s) {
            return Err(std::fmt::Error);
        }
        self.pos = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (crate::test_util::TempDir, std::path::PathBuf) {
        let dir = crate::test_util::temp_dir_unique("config-toml");
        let path = dir.join(name);
        (dir, path)
    }

    #[test]
    fn formatting_change_warning_edges() {
        assert_eq!(formatting_change_warning(""), None);
        assert_eq!(formatting_change_warning("not toml at all"), None);
        assert_eq!(formatting_change_warning("# c\na = 1\n"), None);
        assert_eq!(formatting_change_warning("a  =  1\n"), None);
        assert_eq!(formatting_change_warning("a = 1\n\n\n"), None);
        assert_eq!(formatting_change_warning("\ta = 1\n"), None);
        assert_eq!(formatting_change_warning("a = 1 \n"), None);
        assert!(formatting_change_warning("a = 1\r\n").is_some());
        assert!(formatting_change_warning("a = 1\r\nb = 2\n").is_some());
    }

    #[test]
    fn edit_preserves_comments_and_untouched_keys() {
        let (_dir, path) = scratch("comment.toml");
        std::fs::write(
            &path,
            "# keep me\nmodel = \"opus\"\n\n[other]\nkeep = true\n",
        )
        .unwrap();

        edit(&path, |d| {
            d["model"] = toml_edit::value("sonnet");
        })
        .unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# keep me"));
        assert!(after.contains("sonnet"));
        assert!(after.contains("keep = true"));
    }

    #[test]
    fn preserves_arrays_of_tables() {
        let (_dir, path) = scratch("aot.toml");
        std::fs::write(
            &path,
            "[[servers]]\nname = \"a\"\n[[servers]]\nname = \"b\"\n",
        )
        .unwrap();
        edit(&path, |d| {
            d["model"] = toml_edit::value("sonnet");
        })
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("[[servers]]"));
        assert!(after.contains("name = \"a\""));
        assert!(after.contains("name = \"b\""));
        assert!(after.contains("sonnet"));
    }

    #[test]
    fn preserves_inline_tables() {
        let (_dir, path) = scratch("inline.toml");
        std::fs::write(&path, "point = { x = 1, y = 2 }\nmodel = \"opus\"\n").unwrap();
        edit(&path, |d| {
            d["model"] = toml_edit::value("sonnet");
        })
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("point = { x = 1, y = 2 }"));
        assert!(after.contains("sonnet"));
    }

    #[test]
    fn preserves_dotted_keys() {
        let (_dir, path) = scratch("dotted.toml");
        std::fs::write(&path, "a.b.c = 1\nmodel = \"opus\"\n").unwrap();
        edit(&path, |d| {
            d["model"] = toml_edit::value("sonnet");
        })
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("a.b.c = 1"));
    }

    #[test]
    fn preserves_quoted_keys() {
        let (_dir, path) = scratch("quoted.toml");
        std::fs::write(&path, "\"quoted key\" = 1\nmodel = \"opus\"\n").unwrap();
        edit(&path, |d| {
            d["model"] = toml_edit::value("sonnet");
        })
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("\"quoted key\" = 1"));
    }

    #[test]
    fn duplicate_key_is_error() {
        let (_dir, path) = scratch("dup.toml");
        std::fs::write(&path, "a = 1\na = 2\n").unwrap();
        let err = load(&path).unwrap_err();
        match err {
            ConfigError::Toml { source, .. } => {
                let msg = source.to_string();
                assert!(
                    msg.contains("duplicate") || msg.contains("redefine") || msg.contains("exists")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn invalid_toml_is_error() {
        let (_dir, path) = scratch("invalid.toml");
        std::fs::write(&path, "a = [\n").unwrap();
        load(&path).unwrap_err();
    }

    #[test]
    fn handles_crlf_input() {
        let (_dir, path) = scratch("crlf.toml");
        std::fs::write(&path, "model = \"opus\"\r\nother = 1\r\n").unwrap();
        let doc = load(&path).unwrap();
        assert_eq!(doc["model"].as_str(), Some("opus"));
        edit(&path, |d| {
            d["model"] = toml_edit::value("sonnet");
        })
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("sonnet"));
    }

    #[test]
    fn handles_missing_final_newline() {
        let (_dir, path) = scratch("no_nl.toml");
        std::fs::write(&path, "model = \"opus\"").unwrap();
        let doc = load(&path).unwrap();
        assert_eq!(doc["model"].as_str(), Some("opus"));
        edit(&path, |d| {
            d["model"] = toml_edit::value("sonnet");
        })
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("sonnet"));
    }

    #[test]
    fn no_op_preserves_byte_identity_for_toml() {
        let (_dir, path) = scratch("noop.toml");
        let original = "# keep me\nmodel = \"opus\"\n";
        std::fs::write(&path, original).unwrap();
        let before = std::fs::read(&path).unwrap();
        edit(&path, |_| {}).unwrap();
        let after = std::fs::read(&path).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn missing_file_loads_as_empty() {
        let (_dir, path) = scratch("absent.toml");
        drop(std::fs::remove_file(&path));
        let doc = load(&path).unwrap();
        assert!(doc.is_empty());
    }

    #[test]
    fn table_decor_preserved() {
        let (_dir, path) = scratch("decor.toml");
        std::fs::write(
            &path,
            "[table]\n# comment inside\nkey = 1\n\n[other]\nval = 2\n",
        )
        .unwrap();
        edit(&path, |d| {
            d["table"]["key"] = toml_edit::value(42);
        })
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# comment inside"));
        assert!(after.contains("key = 42"));
        assert!(after.contains("[other]"));
    }

    #[test]
    fn edit_refuses_when_the_file_changes_during_the_closure() {
        let (_dir, path) = scratch("conflict.toml");
        std::fs::write(&path, "a = 1\n").unwrap();
        let foreign = path.clone();
        let err = edit(&path, move |doc| {
            std::fs::write(&foreign, "a = 2\n").unwrap();
            doc["b"] = toml_edit::value(2);
        })
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::ConcurrentModification { .. }),
            "expected conflict, got {err:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a = 2\n");
        drop(std::fs::remove_file(&path));
    }

    /// `edit` and `store` each report a key written into a file others can
    /// read, stay silent on a private file and on a no-op edit.
    #[cfg(unix)]
    #[test]
    fn edit_and_store_surface_exposure_warning_on_readable_secret_toml() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, path) = scratch("exposed.toml");
        std::fs::write(&path, "model = \"opus\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let exposed = |warnings: &[String]| {
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("644"), "{warnings:?}");
            assert!(!warnings[0].contains("sk-toml-never-leak"), "{warnings:?}");
        };

        let edited = edit(&path, |d| {
            d["api_key"] = toml_edit::value("sk-toml-never-leak");
        })
        .unwrap()
        .expect("a changing edit reports its write");
        exposed(&edited.warnings);

        exposed(&store(&path, &load(&path).unwrap()).unwrap().warnings);

        assert!(
            edit(&path, |_| {}).unwrap().is_none(),
            "a no-op edit writes nothing"
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let private = edit(&path, |d| {
            d["model"] = toml_edit::value("sonnet");
        })
        .unwrap()
        .expect("a changing edit reports its write");
        assert!(private.warnings.is_empty(), "{:?}", private.warnings);
        let stored = store(&path, &load(&path).unwrap()).unwrap();
        assert!(stored.warnings.is_empty(), "{:?}", stored.warnings);
    }
}
