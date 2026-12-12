//! What a provider change replaced, selector by selector: the surface, the selector
//! and the backup holding the file as it was before. No harness config value is here.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use superai_config::backup::BackupEntry;
use superai_config::document::{
    DocumentKind, EditOperation, Operation as EngineOperation, Selector,
};
use superai_config::snapshot::{Snapshot, snapshot, snapshot_with_bytes};
use superai_config::transaction::commit_file_expecting;

use crate::error::{CoreError, Result};
use crate::ids::ProviderId;
use crate::instance::Instance;

/// The write record under an instance root, beside the alias provider reference.
pub(crate) const PROVIDER_WRITES_FILE: &str = ".superai/provider-writes.json";

const SCHEMA_VERSION: u32 = 1;

/// The record file's content: superai's own facts only, so `Debug` prints
/// nothing from a harness config.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WriteRecord {
    schema_version: u32,
    /// The instance whose files were written. A mirror copies the record
    /// with the root, and there it names nothing.
    instance: String,
    pub(crate) writes: Vec<ProviderWrite>,
}

/// One selector superai wrote: the provider, the surface, the selector and the
/// backup. It carries no value from the file, so its `Debug` is safe to print.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProviderWrite {
    /// The provider that wrote the selector last, so unwiring an earlier
    /// provider leaves a default another one now holds alone.
    pub(crate) provider: String,
    pub(crate) surface: String,
    pub(crate) selector: String,
    /// `None` when the write created the file. Else the first backup taken
    /// before that selector was written; later ones hold superai's own value.
    pub(crate) backup: Option<ProviderWriteBackup>,
    pub(crate) identity_key: Option<String>,
    pub(crate) identity_value: Option<String>,
    /// The keys the write put into the table at `selector`; empty for a leaf.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) keys: Vec<String>,
    /// A whole file written beside the surface, when the write made one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<WrittenFile>,
}

/// A whole file a write produced: its path under the instance root, the
/// digest of the bytes written, and the backup taken before it was overwritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WrittenFile {
    pub(crate) path: String,
    pub(crate) digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) backup: Option<ProviderWriteBackup>,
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

    fn half_named_file(&self) -> bool {
        self.file.as_ref().is_some_and(|file| {
            file.path.trim().is_empty() != file.digest.trim().is_empty()
                || file.path.trim().is_empty()
        })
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
    keys: Vec<String>,
}

impl Leaf {
    fn under(selector: &str) -> Self {
        Self {
            selector: selector.to_owned(),
            identity_key: None,
            identity_value: None,
            keys: Vec::new(),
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
            .flat_map(|leaves| leaves.iter())
            .map(|(name, written)| {
                let mut leaf = Leaf::under(&format!("{target}.{name}"));
                // A table goes in whole, so its keys are the leaves.
                leaf.keys = written
                    .as_object()
                    .map(|table| table.keys().cloned().collect())
                    .unwrap_or_default();
                leaf
            })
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
                keys: Vec::new(),
            }],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Where an instance keeps its write record.
pub(crate) fn record_path(instance: &Instance) -> PathBuf {
    instance.config_root.as_path().join(PROVIDER_WRITES_FILE)
}

fn empty(instance: &Instance) -> WriteRecord {
    WriteRecord {
        schema_version: SCHEMA_VERSION,
        instance: instance.id.as_str().to_owned(),
        writes: Vec::new(),
    }
}

/// The record read fresh, with the state its file was in. A missing file, or
/// one written for another instance, reads as empty; one superai cannot follow is refused.
pub(crate) fn load(instance: &Instance) -> Result<(WriteRecord, Snapshot)> {
    let path = record_path(instance);
    let (bytes, seen) = match std::fs::read(&path) {
        Ok(bytes) => {
            let seen = snapshot_with_bytes(&path, &bytes);
            (bytes, seen)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((empty(instance), snapshot(&path)));
        }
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
        return Ok((empty(instance), seen));
    }
    if let Some(write) = record.writes.iter().find(|write| write.half_named()) {
        return Err(CoreError::Validation {
            field: "provider_writes".to_owned(),
            reason: format!(
                "the entry for `{}` names an identity key or a value alone",
                write.selector
            ),
        });
    }
    if let Some(write) = record.writes.iter().find(|write| write.half_named_file()) {
        return Err(CoreError::Validation {
            field: "provider_writes".to_owned(),
            reason: format!(
                "the entry for `{}` names a written file path or digest alone",
                write.selector
            ),
        });
    }
    Ok((record, seen))
}

/// Write the record back over the state `load` saw, so a record another
/// writer changed in between is refused, not overwritten.
fn store(instance: &Instance, record: &WriteRecord, seen: &Snapshot) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(record).map_err(|e| CoreError::Validation {
        field: "provider_writes".to_owned(),
        reason: format!("cannot serialize the provider write record: {e}"),
    })?;
    commit_file_expecting(
        "provider-writes",
        &record_path(instance),
        &bytes,
        DocumentKind::StrictJson,
        Some(seen),
    )
    .map_err(CoreError::Config)?;
    Ok(())
}

/// Enter what `ops` wrote under `provider` and drop every entry `gone`
/// accepts, in one write; an unchanged record is not written.
pub(crate) fn record(
    instance: &Instance,
    provider: &ProviderId,
    surface: &str,
    backup: Option<&BackupEntry>,
    ops: &[EngineOperation],
    gone: impl Fn(&ProviderWrite) -> bool,
) -> Result<()> {
    record_inner(instance, provider, surface, backup, ops, gone, &[])
}

/// [`record`] plus the whole files the write made, each attached to the
/// entry at its selector; the first file backup taken stays.
#[expect(clippy::too_many_arguments, reason = "one record write")]
pub(crate) fn record_with_files(
    instance: &Instance,
    provider: &ProviderId,
    surface: &str,
    backup: Option<&BackupEntry>,
    ops: &[EngineOperation],
    gone: impl Fn(&ProviderWrite) -> bool,
    files: &[(String, WrittenFile)],
) -> Result<()> {
    record_inner(instance, provider, surface, backup, ops, gone, files)
}

#[expect(clippy::too_many_arguments, reason = "one record write")]
fn record_inner(
    instance: &Instance,
    provider: &ProviderId,
    surface: &str,
    backup: Option<&BackupEntry>,
    ops: &[EngineOperation],
    gone: impl Fn(&ProviderWrite) -> bool,
    files: &[(String, WrittenFile)],
) -> Result<()> {
    let (mut record, seen) = load(instance)?;
    let backup = backup.map(|entry| ProviderWriteBackup {
        id: entry.id.as_str().to_owned(),
        digest: entry.digest.clone(),
    });
    let mut changed = false;
    for leaf in ops.iter().flat_map(leaves) {
        let recorded = record
            .writes
            .iter_mut()
            .find(|write| write.names(surface, &leaf));
        let Some(write) = recorded else {
            record.writes.push(ProviderWrite {
                provider: provider.as_str().to_owned(),
                surface: surface.to_owned(),
                selector: leaf.selector,
                backup: backup.clone(),
                identity_key: leaf.identity_key,
                identity_value: leaf.identity_value,
                keys: leaf.keys,
                file: None,
            });
            changed = true;
            continue;
        };
        if write.provider != provider.as_str() {
            provider.as_str().clone_into(&mut write.provider);
            changed = true;
        }
        for key in &leaf.keys {
            if !write.keys.contains(key) {
                write.keys.push(key.clone());
                changed = true;
            }
        }
    }
    for (selector, fact) in files {
        let existing = record
            .writes
            .iter_mut()
            .find(|write| write.surface == surface && write.selector == *selector);
        if let Some(write) = existing {
            if write.provider != provider.as_str() {
                provider.as_str().clone_into(&mut write.provider);
                changed = true;
            }
            // The first backup belongs to the file it was taken from; a fact
            // naming a different file brings its own.
            let kept_backup = match &write.file {
                Some(old) if old.path == fact.path => old.backup.clone(),
                _ => fact.backup.clone(),
            };
            let updated = WrittenFile {
                path: fact.path.clone(),
                digest: fact.digest.clone(),
                backup: kept_backup,
            };
            if write.file.as_ref() != Some(&updated) {
                write.file = Some(updated);
                changed = true;
            }
        } else {
            record.writes.push(ProviderWrite {
                provider: provider.as_str().to_owned(),
                surface: surface.to_owned(),
                selector: selector.clone(),
                backup: backup.clone(),
                identity_key: None,
                identity_value: None,
                keys: Vec::new(),
                file: Some(fact.clone()),
            });
            changed = true;
        }
    }
    // The drop runs after the entries, so a default handed to the next
    // provider by `ops` is no longer the removed one's when it runs.
    let before = record.writes.len();
    record.writes.retain(|write| !gone(write));
    if record.writes.len() != before {
        changed = true;
    }
    if changed {
        store(instance, &record, &seen)?;
    }
    Ok(())
}

/// Drop every entry `gone` accepts and write the record back; an unchanged record is not written.
pub(crate) fn forget(instance: &Instance, gone: impl Fn(&ProviderWrite) -> bool) -> Result<()> {
    let (mut record, seen) = load(instance)?;
    let before = record.writes.len();
    record.writes.retain(|write| !gone(write));
    if record.writes.len() == before {
        return Ok(());
    }
    store(instance, &record, &seen)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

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

    fn merge_op(selector: &str, value: Value) -> EngineOperation {
        EngineOperation::new(EditOperation::Merge {
            selector: Selector::Key(selector.to_owned()),
            value,
        })
        .with_owned_keys(vec!["provider".to_owned()])
    }

    fn glm() -> ProviderId {
        ProviderId::new("glm").unwrap()
    }

    fn backup_of(file: &Path) -> BackupEntry {
        std::fs::write(file, "{}").unwrap();
        superai_config::backup::backup(file).unwrap().unwrap()
    }

    /// The record as `load` reads it for its own instance.
    fn loaded(instance: &Instance) -> WriteRecord {
        load(instance).unwrap().0
    }

    /// The record file parsed.
    fn read_record(instance: &Instance) -> serde_json::Map<String, Value> {
        serde_json::from_slice(&std::fs::read(record_path(instance)).unwrap()).unwrap()
    }

    /// Every backup of the record file beside it.
    fn record_backups(instance: &Instance) -> usize {
        std::fs::read_dir(record_path(instance).parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("provider-writes.json.bak.")
            })
            .count()
    }

    fn enter(instance: &Instance, ops: &[EngineOperation], backup: Option<&BackupEntry>) {
        record(instance, &glm(), "opencode.json", backup, ops, |_| false).unwrap();
    }

    /// The record names the version, the instance and the writes, each naming the
    /// provider, the surface, the selector and its backup; no value from the file is in it.
    #[test]
    fn the_record_names_selectors_and_backups_and_no_value() {
        let dir = temp_dir_unique("provider-writes-keys");
        let instance = instance_in(&dir, "keys");
        let file = instance.config_root.as_path().join("opencode.json");
        let sentinel = "sentinel-7f3a";
        std::fs::write(
            &file,
            r#"{"provider": {"glm": {"options": {"apiKey": "sentinel-7f3a"}}}}"#,
        )
        .unwrap();
        let backup = backup_of(&file);
        enter(
            &instance,
            &[
                set_op("model", Value::String("glm/glm-4.5".to_owned())),
                merge_op(
                    "provider.glm.options",
                    serde_json::json!({"apiKey": "{env:GLM_API_KEY}"}),
                ),
            ],
            Some(&backup),
        );

        let text = std::fs::read_to_string(record_path(&instance)).unwrap();
        assert!(!text.contains(sentinel), "record text: {text}");
        assert!(
            !text.contains("{env:") && !text.contains("glm-4.5"),
            "a value the change wrote is no fact of the record: {text}"
        );
        let keys: Vec<String> = read_record(&instance).keys().cloned().collect();
        assert_eq!(keys, ["schema_version", "instance", "writes"]);
        let record = loaded(&instance);
        assert_eq!(record.instance, instance.id.as_str());
        let selectors: Vec<&str> = record
            .writes
            .iter()
            .map(|write| write.selector.as_str())
            .collect();
        assert_eq!(selectors, ["model", "provider.glm.options.apiKey"]);
        for write in &record.writes {
            assert_eq!(write.provider, "glm");
            assert_eq!(write.surface, "opencode.json");
            assert_eq!(
                write.backup.as_ref().map(|b| b.id.as_str()),
                Some(backup.id.as_str())
            );
            assert_eq!(
                write.backup.as_ref().map(|b| b.digest.as_str()),
                Some(backup.digest.as_str())
            );
        }
        for write in read_record(&instance)["writes"].as_array().unwrap() {
            let mut keys: Vec<&str> = write
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "backup",
                    "identity_key",
                    "identity_value",
                    "provider",
                    "selector",
                    "surface"
                ],
                "a leaf carries no key list"
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A merge that writes a table records the table's keys: those keys are
    /// what it replaced, and a later merge adds the keys it wrote first.
    #[test]
    fn a_table_merge_records_its_keys_and_a_later_one_adds_its_new_keys() {
        let dir = temp_dir_unique("provider-writes-table");
        let instance = instance_in(&dir, "table");
        let file = instance.config_root.as_path().join("opencode.json");
        let models = |ids: &[&str]| {
            let table: serde_json::Map<String, Value> = ids
                .iter()
                .map(|id| ((*id).to_owned(), serde_json::json!({"name": id})))
                .collect();
            merge_op("provider.glm", serde_json::json!({"models": table}))
        };
        enter(&instance, &[models(&["glm-4.5", "glm-4"])], None);
        assert_eq!(loaded(&instance).writes[0].selector, "provider.glm.models");
        assert_eq!(loaded(&instance).writes[0].keys, ["glm-4.5", "glm-4"]);
        assert_eq!(
            read_record(&instance)["writes"][0]["keys"],
            serde_json::json!(["glm-4.5", "glm-4"])
        );

        {
            let later = backup_of(&file);
            enter(&instance, &[models(&["glm-4", "glm-4v"])], Some(&later));
        }
        let record = loaded(&instance);
        assert_eq!(record.writes.len(), 1, "{:?}", record.writes);
        assert_eq!(record.writes[0].keys, ["glm-4.5", "glm-4", "glm-4v"]);
        assert_eq!(record.writes[0].backup, None, "the first backup stays");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A selector written again keeps its first entry and backup, and names
    /// the provider that wrote it last.
    #[test]
    fn a_selector_written_twice_keeps_its_first_backup() {
        let dir = temp_dir_unique("provider-writes-twice");
        let instance = instance_in(&dir, "twice");
        let file = instance.config_root.as_path().join("opencode.json");
        let op = set_op("model", Value::String("glm/glm-4.5".to_owned()));
        let first = backup_of(&file);
        enter(&instance, std::slice::from_ref(&op), Some(&first));
        {
            let later = backup_of(&file);
            enter(&instance, std::slice::from_ref(&op), Some(&later));
        }

        let first_entry = loaded(&instance);
        assert_eq!(first_entry.writes.len(), 1, "{:?}", first_entry.writes);
        assert_eq!(first_entry.writes[0].provider, "glm");
        assert_eq!(
            first_entry.writes[0]
                .backup
                .as_ref()
                .map(|backup| backup.id.as_str()),
            Some(first.id.as_str())
        );

        let later = backup_of(&file);
        record(
            &instance,
            &ProviderId::new("other").unwrap(),
            "opencode.json",
            Some(&later),
            std::slice::from_ref(&op),
            |_| false,
        )
        .unwrap();
        let handed = loaded(&instance);
        assert_eq!(handed.writes.len(), 1, "{:?}", handed.writes);
        assert_eq!(handed.writes[0].provider, "other");
        assert_eq!(
            handed.writes[0]
                .backup
                .as_ref()
                .map(|backup| backup.id.as_str()),
            Some(first.id.as_str())
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// Writing the same selector under the same provider again changes
    /// nothing, so the record is not written: same bytes, no new backup.
    #[test]
    fn the_same_write_again_leaves_the_record_alone() {
        let dir = temp_dir_unique("provider-writes-again");
        let instance = instance_in(&dir, "again");
        let file = instance.config_root.as_path().join("opencode.json");
        let op = set_op("model", Value::String("glm/glm-4.5".to_owned()));
        enter(&instance, std::slice::from_ref(&op), None);
        let before = std::fs::read(record_path(&instance)).unwrap();
        assert_eq!(record_backups(&instance), 0);

        {
            let later = backup_of(&file);
            enter(&instance, std::slice::from_ref(&op), Some(&later));
        }
        assert_eq!(std::fs::read(record_path(&instance)).unwrap(), before);
        assert_eq!(record_backups(&instance), 0, "the record was written again");
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A write that created the file took no backup; the entry says so.
    #[test]
    fn a_write_that_created_the_file_records_no_backup() {
        let dir = temp_dir_unique("provider-writes-created");
        let instance = instance_in(&dir, "created");
        enter(
            &instance,
            &[set_op("model", Value::String("glm/glm-4.5".to_owned()))],
            None,
        );
        let record = loaded(&instance);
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
        enter(
            &source,
            &[set_op("model", Value::String("glm/glm-4.5".to_owned()))],
            None,
        );
        let mirror = instance_in(&dir, "mirror");
        std::fs::create_dir_all(record_path(&mirror).parent().unwrap()).unwrap();
        std::fs::copy(record_path(&source), record_path(&mirror)).unwrap();

        assert!(loaded(&mirror).writes.is_empty());
        assert_eq!(loaded(&source).writes.len(), 1);
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A record of another schema version, one that is not a record, or one with an
    /// entry that addresses nothing is a typed error; nothing is written over it.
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

    /// A removal hands the default on and drops the rest of the provider's
    /// entries in one write, so the record never half-follows the file.
    #[test]
    fn a_removal_hands_the_default_on_and_drops_the_rest_in_one_write() {
        let dir = temp_dir_unique("provider-writes-removal");
        let instance = instance_in(&dir, "removal");
        let pin = ProviderId::new("pin-prov").unwrap();
        let next = ProviderId::new("next-prov").unwrap();
        let model = set_op("model", Value::String("pin-prov/model-a".to_owned()));
        let entry = set_op(
            "provider.pin-prov.npm",
            Value::String("@ai-sdk/openai".to_owned()),
        );
        record(
            &instance,
            &pin,
            "opencode.json",
            None,
            std::slice::from_ref(&model),
            |_| false,
        )
        .unwrap();
        record(
            &instance,
            &pin,
            "opencode.json",
            None,
            std::slice::from_ref(&entry),
            |_| false,
        )
        .unwrap();
        assert_eq!(record_backups(&instance), 1);

        let reassigned = set_op("model", Value::String("next-prov/model-a".to_owned()));
        record(
            &instance,
            &next,
            "opencode.json",
            None,
            std::slice::from_ref(&reassigned),
            |write| write.provider == "pin-prov",
        )
        .unwrap();
        let record = loaded(&instance);
        assert_eq!(record.writes.len(), 1, "{:?}", record.writes);
        assert_eq!(record.writes[0].selector, "model");
        assert_eq!(record.writes[0].provider, "next-prov");
        assert_eq!(
            record_backups(&instance),
            2,
            "the relabel and the drop were one write"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A record another writer changed between the read and the write is
    /// refused, not written over: a dropped entry could never be put back.
    #[test]
    fn a_record_changed_since_it_was_read_is_not_written_over() {
        let dir = temp_dir_unique("provider-writes-conflict");
        let instance = instance_in(&dir, "conflict");
        enter(
            &instance,
            &[set_op("model", Value::String("glm/glm-4.5".to_owned()))],
            None,
        );
        let (record, seen) = load(&instance).unwrap();

        let theirs = r#"{"schema_version": 1, "instance": "id-conflict", "writes": [
            {"provider": "other", "surface": "opencode.json", "selector": "theme",
             "backup": null, "identity_key": null, "identity_value": null}
        ]}"#;
        std::fs::write(record_path(&instance), theirs).unwrap();
        let error = store(&instance, &record, &seen).unwrap_err();
        assert!(
            matches!(
                error,
                CoreError::Config(superai_config::ConfigError::ConcurrentModification { .. })
            ),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(record_path(&instance)).unwrap(),
            theirs
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    /// `forget` drops what it is asked to and writes; with nothing to drop it
    /// leaves the record alone, bytes and backups both.
    #[test]
    fn forget_drops_the_entries_it_accepts_or_writes_nothing() {
        let dir = temp_dir_unique("provider-writes-forget");
        let instance = instance_in(&dir, "forget");
        enter(
            &instance,
            &[
                set_op("model", Value::String("glm/glm-4.5".to_owned())),
                set_op("small_model", Value::String("glm/glm-4-air".to_owned())),
            ],
            None,
        );
        let before = std::fs::read(record_path(&instance)).unwrap();
        forget(&instance, |write| write.provider == "other").unwrap();
        assert_eq!(std::fs::read(record_path(&instance)).unwrap(), before);
        assert_eq!(record_backups(&instance), 0, "the record was written again");

        forget(&instance, |write| write.selector == "small_model").unwrap();
        let record = loaded(&instance);
        assert_eq!(
            record
                .writes
                .iter()
                .map(|write| write.selector.as_str())
                .collect::<Vec<_>>(),
            ["model"]
        );
        assert_eq!(record_backups(&instance), 1, "the drop was written once");
        drop(std::fs::remove_dir_all(&dir));
    }
    /// A written-file fact round-trips on its selector's entry, and a
    /// later write updates the digest while keeping the first backup.
    #[test]
    fn a_written_file_fact_round_trips_and_keeps_its_first_backup() {
        let dir = temp_dir_unique("provider-writes-file-fact");
        let instance = instance_in(&dir, "file-fact");
        let pointer = set_op(
            "model_catalog_json",
            Value::String("superai-models.json".to_owned()),
        );
        let first_backup = ProviderWriteBackup {
            id: "0-first".to_owned(),
            digest: "digest-first".to_owned(),
        };
        record_with_files(
            &instance,
            &glm(),
            "config.toml",
            None,
            std::slice::from_ref(&pointer),
            |_| false,
            &[(
                "model_catalog_json".to_owned(),
                WrittenFile {
                    path: "superai-models.json".to_owned(),
                    digest: "digest-one".to_owned(),
                    backup: Some(first_backup.clone()),
                },
            )],
        )
        .unwrap();
        let record = loaded(&instance);
        assert_eq!(record.writes.len(), 1, "{:?}", record.writes);
        assert_eq!(
            record.writes[0].file,
            Some(WrittenFile {
                path: "superai-models.json".to_owned(),
                digest: "digest-one".to_owned(),
                backup: Some(first_backup.clone()),
            })
        );
        assert_eq!(
            read_record(&instance)["writes"][0]["file"]["path"],
            "superai-models.json"
        );

        record_with_files(
            &instance,
            &glm(),
            "config.toml",
            None,
            std::slice::from_ref(&pointer),
            |_| false,
            &[(
                "model_catalog_json".to_owned(),
                WrittenFile {
                    path: "superai-models.json".to_owned(),
                    digest: "digest-two".to_owned(),
                    backup: Some(ProviderWriteBackup {
                        id: "0-second".to_owned(),
                        digest: "digest-second".to_owned(),
                    }),
                },
            )],
        )
        .unwrap();
        let record = loaded(&instance);
        let file = record.writes[0].file.as_ref().expect("the fact stays");
        assert_eq!(file.digest, "digest-two");
        assert_eq!(file.backup, Some(first_backup));
        drop(std::fs::remove_dir_all(&dir));
    }

    /// A fact naming a different file does not inherit the old file's backup.
    #[test]
    fn a_written_file_fact_for_a_new_path_keeps_its_own_backup() {
        let dir = temp_dir_unique("provider-writes-file-path");
        let instance = instance_in(&dir, "file-path");
        let pointer = set_op(
            "model_catalog_json",
            Value::String("superai-models.json".to_owned()),
        );
        let first_backup = ProviderWriteBackup {
            id: "0-first".to_owned(),
            digest: "digest-first".to_owned(),
        };
        let second_backup = ProviderWriteBackup {
            id: "0-second".to_owned(),
            digest: "digest-second".to_owned(),
        };
        let record_fact =
            |instance: &Instance, path: &str, digest: &str, backup: ProviderWriteBackup| {
                record_with_files(
                    instance,
                    &glm(),
                    "config.toml",
                    None,
                    std::slice::from_ref(&pointer),
                    |_| false,
                    &[(
                        "model_catalog_json".to_owned(),
                        WrittenFile {
                            path: path.to_owned(),
                            digest: digest.to_owned(),
                            backup: Some(backup),
                        },
                    )],
                )
                .unwrap();
            };
        record_fact(&instance, "superai-models.json", "digest-one", first_backup);
        record_fact(
            &instance,
            "other-models.json",
            "digest-two",
            second_backup.clone(),
        );
        let record = loaded(&instance);
        let file = record.writes[0].file.as_ref().expect("the fact stays");
        assert_eq!(file.path, "other-models.json");
        assert_eq!(file.digest, "digest-two");
        assert_eq!(
            file.backup,
            Some(second_backup),
            "the new path must not pair with the old path's backup"
        );
        drop(std::fs::remove_dir_all(&dir));
    }
    /// An old record with no file field loads with `file: None`, and an
    /// entry naming one half of a written file is refused cleanly.
    #[test]
    fn a_record_without_a_file_field_loads_and_a_half_named_one_is_refused() {
        let dir = temp_dir_unique("provider-writes-file-malformed");
        let instance = instance_in(&dir, "file-malformed");
        enter(
            &instance,
            &[set_op("model", Value::String("glm/glm-4.5".to_owned()))],
            None,
        );
        let record = loaded(&instance);
        assert_eq!(record.writes.len(), 1);
        assert_eq!(record.writes[0].file, None);
        assert!(
            !read_record(&instance)["writes"][0]
                .as_object()
                .unwrap()
                .contains_key("file"),
            "an absent fact writes no key"
        );

        let path = record_path(&instance);
        for file in [
            r#"{"path": "superai-models.json", "digest": ""}"#,
            r#"{"path": "", "digest": "abc123"}"#,
        ] {
            let text = format!(
                r#"{{"schema_version": 1, "instance": "id-file-malformed", "writes": [
                    {{"provider": "glm", "surface": "config.toml", "selector": "model_catalog_json",
                     "backup": null, "identity_key": null, "identity_value": null,
                     "file": {file}}}
                ]}}"#
            );
            std::fs::write(&path, &text).unwrap();
            match load(&instance) {
                Err(CoreError::Validation { field, reason }) => {
                    assert_eq!(field, "provider_writes");
                    assert!(
                        reason.contains(
                            "the entry for `model_catalog_json` names a written file path or digest alone"
                        ),
                        "{reason}"
                    );
                }
                other => panic!("expected the typed refusal, got {other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }

        let missing = r#"{"schema_version": 1, "instance": "id-file-malformed", "writes": [
            {"provider": "glm", "surface": "config.toml", "selector": "model_catalog_json",
             "backup": null, "identity_key": null, "identity_value": null,
             "file": {"path": "superai-models.json"}}
        ]}"#;
        std::fs::write(&path, missing).unwrap();
        assert!(
            matches!(load(&instance), Err(CoreError::SchemaValidation { .. })),
            "a file fact with no digest field is a schema error"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), missing);
        drop(std::fs::remove_dir_all(&dir));
    }
}
