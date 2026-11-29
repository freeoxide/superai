//! What a provider change replaced on an instance, selector by selector:
//! the surface, the selector and the backup holding the file as it was
//! before. No value read from a harness config is ever written here.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use superai_config::backup::BackupEntry;
use superai_config::document::{
    DocumentKind, EditOperation, Operation as EngineOperation, Selector,
};
use superai_config::transaction::commit_file;

use crate::error::{CoreError, Result};
use crate::ids::ProviderId;
use crate::instance::Instance;

/// The write record under an instance root, beside the alias provider reference.
pub(crate) const PROVIDER_WRITES_FILE: &str = ".superai/provider-writes.json";

const SCHEMA_VERSION: u32 = 1;

/// The record file's content: the version, the instance and its writes,
/// all superai's own facts, so `Debug` prints nothing from a harness config.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WriteRecord {
    schema_version: u32,
    /// The instance whose files were written. A mirror copies the record
    /// with the root, and there it names nothing.
    instance: String,
    pub(crate) writes: Vec<ProviderWrite>,
}

/// One selector superai wrote. It names the provider, the surface, the
/// selector and the backup; a value from the file is never among them, so
/// its `Debug` is safe to print.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProviderWrite {
    pub(crate) provider: String,
    pub(crate) surface: String,
    pub(crate) selector: String,
    /// `None` when the write created the file, so no backup holds what was there.
    pub(crate) backup: Option<ProviderWriteBackup>,
    pub(crate) identity_key: Option<String>,
    pub(crate) identity_value: Option<String>,
}

impl ProviderWrite {
    /// Whether the entry is the one for `leaf` on `surface`.
    fn names(&self, surface: &str, leaf: &Leaf) -> bool {
        self.surface == surface
            && self.selector == leaf.selector
            && self.identity_key == leaf.identity_key
            && self.identity_value == leaf.identity_value
    }

    /// The item of the array at `selector` the entry names, for an entry
    /// that names one; [`load`] refuses a record that says only half of it.
    pub(crate) fn identity(&self) -> Option<(&str, &str)> {
        match (&self.identity_key, &self.identity_value) {
            (Some(key), Some(value)) => Some((key.as_str(), value.as_str())),
            _ => None,
        }
    }

    fn half_named(&self) -> bool {
        self.identity_key.is_some() != self.identity_value.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct ProviderWriteBackup {
    pub(crate) id: String,
    /// Digest of the backup's bytes as taken. The catalog rehashes whatever
    /// is on disk, so this is the only record of what the backup held.
    pub(crate) digest: String,
}

struct Leaf {
    selector: String,
    identity_key: Option<String>,
    identity_value: Option<String>,
}

impl Leaf {
    fn under(selector: &str) -> Self {
        Self {
            selector: selector.to_owned(),
            identity_key: None,
            identity_value: None,
        }
    }
}

fn key_of(selector: &Selector) -> Option<&str> {
    match selector {
        Selector::Key(key) => Some(key.as_str()),
        _ => None,
    }
}

/// The selectors an operation writes: a `Set` target, each key of a merge,
/// or the array an identity item went into. A `Remove` replaces nothing.
fn leaves(op: &EngineOperation) -> Vec<Leaf> {
    let Some(target) = key_of(op.selector()) else {
        return Vec::new();
    };
    match &op.kind {
        EditOperation::Set { .. } => vec![Leaf::under(target)],
        EditOperation::Merge { value, .. } => value
            .as_object()
            .into_iter()
            .flat_map(|leaves| leaves.keys())
            .map(|name| Leaf::under(&format!("{target}.{name}")))
            .collect(),
        EditOperation::AppendIdentityItem {
            value,
            identity_key,
            ..
        } => match value.get(identity_key) {
            Some(Value::String(identity)) => vec![Leaf {
                selector: target.to_owned(),
                identity_key: Some(identity_key.clone()),
                identity_value: Some(identity.clone()),
            }],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn record_path(instance: &Instance) -> PathBuf {
    instance.config_root.as_path().join(PROVIDER_WRITES_FILE)
}

fn empty(instance: &Instance) -> WriteRecord {
    WriteRecord {
        schema_version: SCHEMA_VERSION,
        instance: instance.id.as_str().to_owned(),
        writes: Vec::new(),
    }
}

/// The record read fresh. A missing file, or one written for another
/// instance, reads as empty. A record superai cannot follow is a typed error,
/// never written over.
pub(crate) fn load(instance: &Instance) -> Result<WriteRecord> {
    let path = record_path(instance);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty(instance)),
        Err(source) => {
            return Err(CoreError::Config(superai_config::ConfigError::Io {
                path,
                source,
            }));
        }
    };
    let record: WriteRecord =
        serde_json::from_slice(&bytes).map_err(|e| CoreError::SchemaValidation {
            path: path.clone(),
            details: format!("malformed provider write record: {e}"),
        })?;
    if record.schema_version != SCHEMA_VERSION {
        return Err(CoreError::SchemaValidation {
            path,
            details: format!(
                "unsupported provider write record schema_version {}: expected {SCHEMA_VERSION}",
                record.schema_version
            ),
        });
    }
    if record.instance != instance.id.as_str() {
        return Ok(empty(instance));
    }
    match record.writes.iter().find(|write| write.half_named()) {
        Some(write) => Err(CoreError::Validation {
            field: "provider_writes".to_owned(),
            reason: format!(
                "the entry for `{}` names an identity key or a value alone",
                write.selector
            ),
        }),
        None => Ok(record),
    }
}

fn store(instance: &Instance, record: &WriteRecord) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(record).map_err(|e| CoreError::Validation {
        field: "provider_writes".to_owned(),
        reason: format!("cannot serialize the provider write record: {e}"),
    })?;
    commit_file(
        "provider-writes",
        &record_path(instance),
        &bytes,
        DocumentKind::StrictJson,
    )
    .map_err(CoreError::Config)?;
    Ok(())
}

/// Enter what `ops` wrote to `file` under `provider`. A selector already
/// recorded keeps its entry and its first backup: that backup holds the
/// file before superai first touched the selector, a later one holds
/// superai's own value. The entry names the provider that wrote it last, so
/// unwiring an earlier provider leaves a default another one now holds alone.
pub(crate) fn record(
    instance: &Instance,
    provider: &ProviderId,
    surface: &str,
    file: &Path,
    ops: &[EngineOperation],
    backups: &[BackupEntry],
) -> Result<()> {
    let mut record = load(instance)?;
    let backup = backups
        .iter()
        .find(|entry| entry.original_path == file)
        .map(|entry| ProviderWriteBackup {
            id: entry.id.as_str().to_owned(),
            digest: entry.digest.clone(),
        });
    let mut changed = false;
    for leaf in ops.iter().flat_map(leaves) {
        let recorded = record
            .writes
            .iter_mut()
            .find(|write| write.names(surface, &leaf));
        match recorded {
            Some(write) if write.provider != provider.as_str() => {
                provider.as_str().clone_into(&mut write.provider);
                changed = true;
            }
            Some(_) => {}
            None => {
                record.writes.push(ProviderWrite {
                    provider: provider.as_str().to_owned(),
                    surface: surface.to_owned(),
                    selector: leaf.selector,
                    backup: backup.clone(),
                    identity_key: leaf.identity_key,
                    identity_value: leaf.identity_value,
                });
                changed = true;
            }
        }
    }
    if changed {
        store(instance, &record)?;
    }
    Ok(())
}

/// Drop every entry `gone` accepts and write the record back; an unchanged record is not written.
pub(crate) fn forget(instance: &Instance, gone: impl Fn(&ProviderWrite) -> bool) -> Result<()> {
    let mut record = load(instance)?;
    let before = record.writes.len();
    record.writes.retain(|write| !gone(write));
    if record.writes.len() == before {
        return Ok(());
    }
    store(instance, &record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{HarnessId, InstanceId, InstanceName};
    use crate::paths::AbsolutePath;
    use crate::state::{InstanceOrigin, Isolation, Ownership};
    use crate::test_util::temp_dir_unique;

    fn instance_in(dir: &Path, name: &str) -> Instance {
        let config_root = dir.join(name);
        std::fs::create_dir_all(&config_root).unwrap();
        Instance {
            id: InstanceId::new(&format!("id-{name}")).unwrap(),
            name: InstanceName::new(name).unwrap(),
            harness: HarnessId::new("opencode").unwrap(),
            config_root: AbsolutePath::from_path(&config_root).unwrap(),
            binary: None,
            wrapper: None,
            isolation: Isolation::RelocatedRoot,
            origin: InstanceOrigin::Created,
            ownership: Ownership::SuperaiCreated,
            template: None,
            created_at: "2026-08-26T12:00:00Z".to_owned(),
            adapter_revision: "0.1.0".to_owned(),
        }
    }

    fn set_op(selector: &str, value: Value) -> EngineOperation {
        EngineOperation::new(EditOperation::Set {
            selector: Selector::Key(selector.to_owned()),
            value,
        })
        .with_owned_keys(vec!["provider".to_owned(), "model".to_owned()])
    }

    fn backup_of(file: &Path) -> BackupEntry {
        std::fs::write(file, "{}").unwrap();
        superai_config::backup::backup(file).unwrap().unwrap()
    }

    /// The record file parsed, or `None` without one.
    fn read_record(instance: &Instance) -> Option<serde_json::Map<String, Value>> {
        std::fs::read(record_path(instance))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    }

    /// The record carries its own facts and nothing of the file: the top
    /// level holds the version, the instance and the writes, a write names
    /// the provider, the surface, the selector and its backup, and the
    /// value the file held before is nowhere in the text.
    #[test]
    fn the_record_names_selectors_and_backups_and_no_value() {
        let dir = temp_dir_unique("provider-writes-keys");
        let instance = instance_in(&dir, "keys");
        let file = instance.config_root.as_path().join("opencode.json");
        std::fs::write(
            &file,
            r#"{"provider": {"glm": {"options": {"apiKey": "sentinel-7f3a"}}}}"#,
        )
        .unwrap();
        let sentinel = "sentinel-7f3a";
        let backup = backup_of(&file);
        let provider = ProviderId::new("glm").unwrap();
        record(
            &instance,
            &provider,
            "opencode.json",
            &file,
            &[
                set_op("model", Value::String("glm/glm-4.5".to_owned())),
                EngineOperation::new(EditOperation::Merge {
                    selector: Selector::Key("provider.glm.options".to_owned()),
                    value: serde_json::json!({"apiKey": "{env:GLM_API_KEY}"}),
                })
                .with_owned_keys(vec!["provider".to_owned()]),
            ],
            std::slice::from_ref(&backup),
        )
        .unwrap();

        let text = std::fs::read_to_string(record_path(&instance)).unwrap();
        assert!(!text.contains(sentinel), "record text: {text}");
        assert!(
            !text.contains("{env:"),
            "the written value is no fact of the record: {text}"
        );
        let keys: Vec<String> = read_record(&instance).unwrap().keys().cloned().collect();
        assert_eq!(keys, ["schema_version", "instance", "writes"]);
        let record = load(&instance).unwrap();
        assert_eq!(record.instance, instance.id.as_str());
        let write = &record.writes[0];
        assert_eq!(write.selector, "model");
        assert_eq!(write.provider, "glm");
        assert_eq!(write.surface, "opencode.json");
        assert_eq!(
            write.backup.as_ref().map(|backup| backup.id.as_str()),
            Some(backup.id.as_str())
        );
        let serialized = serde_json::to_value(&record.writes[1]).unwrap();
        let mut write_keys: Vec<&str> = serialized
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        write_keys.sort_unstable();
        assert_eq!(
            write_keys,
            [
                "backup",
                "identity_key",
                "identity_value",
                "provider",
                "selector",
                "surface"
            ]
        );
        assert_eq!(
            serialized["backup"]["digest"], backup.digest,
            "the digest pins the backup's bytes as taken"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A selector written again keeps its first entry: the first backup
    /// holds what superai replaced, a later one superai's own value.
    #[test]
    fn a_selector_written_twice_keeps_its_first_backup() {
        let dir = temp_dir_unique("provider-writes-twice");
        let instance = instance_in(&dir, "twice");
        let file = instance.config_root.as_path().join("opencode.json");
        let provider = ProviderId::new("glm").unwrap();
        let op = set_op("model", Value::String("glm/glm-4.5".to_owned()));
        let first = backup_of(&file);
        record(
            &instance,
            &provider,
            "opencode.json",
            &file,
            std::slice::from_ref(&op),
            std::slice::from_ref(&first),
        )
        .unwrap();
        let second = backup_of(&file);
        record(
            &instance,
            &provider,
            "opencode.json",
            &file,
            std::slice::from_ref(&op),
            std::slice::from_ref(&second),
        )
        .unwrap();

        let loaded = load(&instance).unwrap();
        assert_eq!(loaded.writes.len(), 1, "{:?}", loaded.writes);
        assert_eq!(
            loaded.writes[0]
                .backup
                .as_ref()
                .map(|backup| backup.id.as_str()),
            Some(first.id.as_str())
        );
        assert_eq!(loaded.writes[0].provider, "glm");

        // The provider that wrote it last owns the entry; the first backup stays.
        record(
            &instance,
            &ProviderId::new("other").unwrap(),
            "opencode.json",
            &file,
            std::slice::from_ref(&op),
            &[backup_of(&file)],
        )
        .unwrap();
        let loaded = load(&instance).unwrap();
        assert_eq!(loaded.writes.len(), 1, "{:?}", loaded.writes);
        assert_eq!(loaded.writes[0].provider, "other");
        assert_eq!(
            loaded.writes[0]
                .backup
                .as_ref()
                .map(|backup| backup.id.as_str()),
            Some(first.id.as_str())
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Writing the same selector under the same provider again changes
    /// nothing in the record, so the record is not written.
    #[test]
    fn the_same_write_again_leaves_the_record_alone() {
        let dir = temp_dir_unique("provider-writes-again");
        let instance = instance_in(&dir, "again");
        let file = instance.config_root.as_path().join("opencode.json");
        let provider = ProviderId::new("glm").unwrap();
        let op = set_op("model", Value::String("glm/glm-4.5".to_owned()));
        record(
            &instance,
            &provider,
            "opencode.json",
            &file,
            std::slice::from_ref(&op),
            &[],
        )
        .unwrap();
        let before = std::fs::read(record_path(&instance)).unwrap();
        record(
            &instance,
            &provider,
            "opencode.json",
            &file,
            std::slice::from_ref(&op),
            &[backup_of(&file)],
        )
        .unwrap();
        assert_eq!(std::fs::read(record_path(&instance)).unwrap(), before);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A write that created the file took no backup; the entry says so.
    #[test]
    fn a_write_that_created_the_file_records_no_backup() {
        let dir = temp_dir_unique("provider-writes-created");
        let instance = instance_in(&dir, "created");
        let file = instance.config_root.as_path().join("opencode.json");
        record(
            &instance,
            &ProviderId::new("glm").unwrap(),
            "opencode.json",
            &file,
            &[set_op("model", Value::String("glm/glm-4.5".to_owned()))],
            &[],
        )
        .unwrap();
        let record = load(&instance).unwrap();
        assert_eq!(record.writes.len(), 1);
        assert_eq!(record.writes[0].backup, None);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// The record belongs to one instance: copied into a mirror's root with
    /// it, it reads as empty there and stays whole at the source.
    #[test]
    fn a_record_under_another_instance_reads_as_empty() {
        let dir = temp_dir_unique("provider-writes-mirror");
        let source = instance_in(&dir, "source");
        let file = source.config_root.as_path().join("opencode.json");
        record(
            &source,
            &ProviderId::new("glm").unwrap(),
            "opencode.json",
            &file,
            &[set_op("model", Value::String("glm/glm-4.5".to_owned()))],
            &[],
        )
        .unwrap();
        let mirror = instance_in(&dir, "mirror");
        std::fs::create_dir_all(mirror.config_root.as_path().join(".superai")).unwrap();
        std::fs::copy(record_path(&source), record_path(&mirror)).unwrap();

        assert!(load(&mirror).unwrap().writes.is_empty());
        assert_eq!(load(&source).unwrap().writes.len(), 1);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A record of another schema version, one that is not a record, or one
    /// with an entry that addresses nothing, is a typed error: nothing is
    /// guessed past it to write over it.
    #[test]
    fn a_record_that_is_not_one_is_refused() {
        let dir = temp_dir_unique("provider-writes-malformed");
        let instance = instance_in(&dir, "malformed");
        let path = record_path(&instance);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in [
            r#"{"schema_version": 2, "instance": "id-malformed", "writes": []}"#,
            r#"{"schema_version": 1}"#,
            "not json",
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(
                matches!(load(&instance), Err(CoreError::SchemaValidation { .. })),
                "{text}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }

        let half = r#"{"schema_version": 1, "instance": "id-malformed", "writes": [
            {"provider": "glm", "surface": "opencode.json", "selector": "provider.glm.models",
             "backup": null, "identity_key": "name", "identity_value": null}
        ]}"#;
        std::fs::write(&path, half).unwrap();
        match load(&instance) {
            Err(CoreError::Validation { field, reason }) => {
                assert_eq!(field, "provider_writes");
                assert!(
                    reason.contains(
                        "the entry for `provider.glm.models` names an identity key or a value alone"
                    ),
                    "{reason}"
                );
            }
            other => panic!("expected the typed refusal, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), half);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `forget` drops what it is asked to and writes; with nothing to drop
    /// it leaves the file's bytes alone.
    #[test]
    fn forget_drops_the_entries_it_accepts_or_writes_nothing() {
        let dir = temp_dir_unique("provider-writes-forget");
        let instance = instance_in(&dir, "forget");
        let file = instance.config_root.as_path().join("opencode.json");
        record(
            &instance,
            &ProviderId::new("glm").unwrap(),
            "opencode.json",
            &file,
            &[
                set_op("model", Value::String("glm/glm-4.5".to_owned())),
                set_op("small_model", Value::String("glm/glm-4-air".to_owned())),
            ],
            &[],
        )
        .unwrap();
        let before = std::fs::read(record_path(&instance)).unwrap();
        forget(&instance, |write| write.provider == "other").unwrap();
        assert_eq!(std::fs::read(record_path(&instance)).unwrap(), before);

        forget(&instance, |write| write.selector == "small_model").unwrap();
        let record = load(&instance).unwrap();
        assert_eq!(
            record
                .writes
                .iter()
                .map(|write| write.selector.as_str())
                .collect::<Vec<_>>(),
            ["model"]
        );
        drop(std::fs::remove_dir_all(&dir));
    }
}
