use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use crate::core::lossless_lock::{
    convert_legacy_project_document, LockEntrySnapshot, LockRootSnapshot, LockSchema,
    LosslessLockDocument,
};
use crate::environment::types::ResourceLocator;
use crate::error::AppError;
use crate::storage::atomic_document::{AtomicDocumentIo, DocumentWriteFailure};

#[derive(Debug, Clone)]
pub struct LockCommitReceipt {
    pub entry_snapshots: BTreeMap<String, LockEntrySnapshot>,
    pub root_snapshots: BTreeMap<String, LockRootSnapshot>,
}

#[derive(Debug, Clone)]
pub struct LockExpectedState {
    pub project_conversion: Option<environment_engine::lock::ProjectLockConversion>,
    pub entry_snapshots: BTreeMap<String, LockEntrySnapshot>,
    pub root_snapshots: BTreeMap<String, LockRootSnapshot>,
}

impl LockExpectedState {
    pub fn capture<E, R, ES, RS>(
        document: &LosslessLockDocument,
        entries: E,
        root_fields: R,
    ) -> Self
    where
        E: IntoIterator<Item = ES>,
        R: IntoIterator<Item = RS>,
        ES: AsRef<str>,
        RS: AsRef<str>,
    {
        Self {
            project_conversion: document.project_conversion().cloned(),
            entry_snapshots: entries
                .into_iter()
                .map(|entry| {
                    let name = entry.as_ref();
                    (name.to_owned(), document.entry_snapshot(name))
                })
                .collect(),
            root_snapshots: root_fields
                .into_iter()
                .map(|field| {
                    let field = field.as_ref().to_string();
                    let snapshot = document.root_snapshot(&field);
                    (field, snapshot)
                })
                .chain(std::iter::once((
                    "version".into(),
                    document.root_snapshot("version"),
                )))
                .collect(),
        }
    }

    pub fn advance(&mut self, receipt: &LockCommitReceipt) {
        if receipt
            .root_snapshots
            .get("version")
            .and_then(|value| value.value())
            .and_then(Value::as_u64)
            == Some(2)
        {
            self.project_conversion = None;
        }
        self.entry_snapshots.extend(receipt.entry_snapshots.clone());
        self.root_snapshots.extend(receipt.root_snapshots.clone());
    }
}

pub use environment_engine::lock::EntryMutation as LockEntryMutation;

#[derive(Debug, Clone)]
pub struct PreparedLockMutation {
    pub target: ResourceLocator,
    pub legacy_target: Option<ResourceLocator>,
    pub schema: LockSchema,
    pub entry: LockEntryMutation,
    pub root_replacements: BTreeMap<String, Value>,
    pub expected: LockExpectedState,
}

impl PreparedLockMutation {
    pub fn recovery_conversion(
        &self,
    ) -> Result<Option<Box<crate::environment::recovery::RecoveryLockConversion>>, AppError> {
        let Some(conversion) = &self.expected.project_conversion else {
            return Ok(None);
        };
        let bytes = serde_json::to_vec(&conversion.original)?;
        let after = environment_engine::lock::apply(Some(&bytes), None, &engine_mutation(self))
            .map_err(map_engine_error)?;
        Ok(Some(Box::new(
            crate::environment::recovery::RecoveryLockConversion {
                target: self.target.clone(),
                legacy_target: self.legacy_target.clone(),
                before: conversion.original.clone(),
                after: serde_json::from_slice(&after.bytes)?,
            },
        )))
    }

    pub(crate) fn check_directory_owners(
        &self,
        document: &LosslessLockDocument,
    ) -> Result<(), AppError> {
        let directories = environment_engine::lock::guarded_directories(
            &self.entry,
            self.expected
                .entry_snapshots
                .iter()
                .filter_map(|(key, value)| value.value().is_none().then_some(key.as_str())),
        );
        // 当前目录索引不含已被外部删除的键，因此还要核对预览实际使用的原键。
        let original_key = match &self.entry {
            LockEntryMutation::Replace { key, .. } | LockEntryMutation::Remove { key } => key,
            LockEntryMutation::MoveAndReplace { from, .. } => from,
        };
        let current = directories
            .iter()
            .flat_map(|directory| document.keys_for_directory(directory));
        for key in std::iter::once(original_key).chain(current.filter(|key| *key != original_key)) {
            let expected = match &self.expected.project_conversion {
                Some(conversion) => conversion.original["skills"].get(key),
                None => self
                    .expected
                    .entry_snapshots
                    .get(key)
                    .and_then(LockEntrySnapshot::value),
            };
            if expected != document.original_value()["skills"].get(key) {
                return Err(AppError::LockConflict {
                    target: crate::error::LockConflictTarget::Skill {
                        skill_name: key.clone(),
                    },
                });
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn skill_name(&self) -> &str {
        match &self.entry {
            LockEntryMutation::Replace { key, .. } | LockEntryMutation::Remove { key } => key,
            LockEntryMutation::MoveAndReplace { to, .. } => to,
        }
    }

    pub(crate) fn replacement(&self) -> Option<&Value> {
        match &self.entry {
            LockEntryMutation::Replace { replacement, .. }
            | LockEntryMutation::MoveAndReplace { replacement, .. } => Some(replacement),
            LockEntryMutation::Remove { .. } => None,
        }
    }
}

pub struct LockPlanCommitter<I> {
    io: Arc<I>,
}

impl<I> LockPlanCommitter<I>
where
    I: AtomicDocumentIo,
{
    pub fn new(io: Arc<I>) -> Self {
        Self { io }
    }

    pub async fn commit(
        &self,
        prepared: PreparedLockMutation,
    ) -> Result<LockCommitReceipt, DocumentWriteFailure> {
        let current = self
            .io
            .observe(
                &prepared.target,
                u64::from(environment_protocol::MAX_DOCUMENT_BYTES),
            )
            .await
            .map_err(DocumentWriteFailure::not_published)?;
        let legacy = match (&current.bytes, &prepared.legacy_target) {
            (None, Some(target)) => {
                self.io
                    .observe(target, u64::from(environment_protocol::MAX_DOCUMENT_BYTES))
                    .await
                    .map_err(DocumentWriteFailure::not_published)?
                    .bytes
            }
            _ => None,
        };
        let applied = environment_engine::lock::apply(
            current.bytes.as_deref(),
            legacy.as_deref(),
            &engine_mutation(&prepared),
        )
        .map_err(map_engine_error)
        .map_err(DocumentWriteFailure::not_published)?;
        self.io
            .replace(&prepared.target, current, applied.bytes)
            .await?;
        Ok(LockCommitReceipt {
            entry_snapshots: applied
                .receipt
                .entries
                .into_iter()
                .map(|(key, value)| (key, LockEntrySnapshot::from_value(value)))
                .collect(),
            root_snapshots: applied
                .receipt
                .roots
                .into_iter()
                .map(|(field, value)| (field, LockRootSnapshot::from_value(value)))
                .collect(),
        })
    }
}

fn engine_mutation(prepared: &PreparedLockMutation) -> environment_engine::lock::LockMutation {
    use environment_engine::lock::LockMutation;

    LockMutation {
        project_conversion: prepared.expected.project_conversion.clone(),
        schema: prepared.schema,
        entry: prepared.entry.clone(),
        root_replacements: prepared.root_replacements.clone(),
        expected_entries: prepared
            .expected
            .entry_snapshots
            .iter()
            .map(|(key, snapshot)| (key.clone(), snapshot.value().cloned()))
            .collect(),
        expected_roots: prepared
            .expected
            .root_snapshots
            .iter()
            .map(|(field, snapshot)| (field.clone(), snapshot.value().cloned()))
            .collect(),
    }
}

fn map_engine_error(error: environment_engine::lock::LockError) -> AppError {
    match error {
        environment_engine::lock::LockError::EntryConflict { key } => AppError::LockConflict {
            target: crate::error::LockConflictTarget::Skill { skill_name: key },
        },
        environment_engine::lock::LockError::RootConflict { field } => AppError::LockConflict {
            target: crate::error::LockConflictTarget::RootField { field },
        },
        environment_engine::lock::LockError::MissingExpectedEntry { key } => {
            AppError::InvalidSource {
                value: format!("lock plan did not capture Skill '{key}'"),
            }
        }
        environment_engine::lock::LockError::MissingExpectedRoot { field } => {
            AppError::InvalidSource {
                value: format!("lock plan did not capture root field '{field}'"),
            }
        }
        environment_engine::lock::LockError::UnsupportedSchema { version, supported } => {
            AppError::ConfigurationCorrupted {
                message: format!("lock schema version {version} is newer than {supported}"),
            }
        }
        environment_engine::lock::LockError::InvalidDocument { message } => {
            AppError::Json { message }
        }
    }
}

pub async fn load_lock_document<I>(
    io: &I,
    target: &ResourceLocator,
    legacy_target: Option<&ResourceLocator>,
    schema: LockSchema,
) -> Result<LosslessLockDocument, AppError>
where
    I: AtomicDocumentIo + ?Sized,
{
    if let Some(bytes) = io
        .observe(target, u64::from(environment_protocol::MAX_DOCUMENT_BYTES))
        .await?
        .bytes
    {
        return LosslessLockDocument::parse_scoped(&bytes, schema);
    }
    let Some(legacy) = legacy_target else {
        return Ok(LosslessLockDocument::empty(schema));
    };
    let Some(bytes) = io
        .observe(legacy, u64::from(environment_protocol::MAX_DOCUMENT_BYTES))
        .await?
        .bytes
    else {
        return Ok(LosslessLockDocument::empty(schema));
    };
    match schema {
        LockSchema::Global => LosslessLockDocument::parse_scoped(&bytes, schema),
        LockSchema::Project => {
            convert_legacy_project_document(LosslessLockDocument::parse(&bytes)?)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};

    use super::*;
    use crate::environment::types::EnvironmentRef;
    use crate::storage::atomic_document::{
        AtomicDocumentIo, DocumentCommitReceipt, DocumentSnapshot, DocumentWriteFailure, IoFuture,
    };

    #[tokio::test]
    async fn legacy_global_planning_and_commit_share_current_records() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".skill-lock.json");
        let original = br#"{"version":2,"skills":{"demo":{"source":"owner/repo","contentHash":"old"},"other":{"source":"kept","installMode":"copy"}}}"#;
        std::fs::write(&path, original).unwrap();
        let target = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string_lossy().into_owned(),
        };
        let io = Arc::new(crate::environment::native::atomic_file::NativeAtomicDocumentIo);
        let document = load_lock_document(io.as_ref(), &target, None, LockSchema::Global)
            .await
            .unwrap();
        assert_eq!(document.version().unwrap(), 3);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let mut expected =
            LockExpectedState::capture(&document, ["demo", "other"], std::iter::empty::<&str>());
        let committer = LockPlanCommitter::new(io);
        let receipt = committer
            .commit(PreparedLockMutation {
                target: target.clone(),
                legacy_target: None,
                schema: LockSchema::Global,
                entry: LockEntryMutation::Remove { key: "demo".into() },
                root_replacements: BTreeMap::new(),
                expected: expected.clone(),
            })
            .await
            .unwrap();
        expected.advance(&receipt);
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 3);
        assert_eq!(
            saved["skills"]["other"],
            json!({"source":"kept","installMode":"copy","skillFolderHash":""})
        );
        committer
            .commit(PreparedLockMutation {
                target,
                legacy_target: None,
                schema: LockSchema::Global,
                entry: LockEntryMutation::Remove {
                    key: "other".into(),
                },
                root_replacements: BTreeMap::new(),
                expected,
            })
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap()["skills"],
            json!({})
        );
    }

    #[derive(Default)]
    struct FakeIo {
        files: Mutex<HashMap<String, Vec<u8>>>,
    }

    impl AtomicDocumentIo for FakeIo {
        fn observe<'a>(
            &'a self,
            target: &'a ResourceLocator,
            _max_bytes: u64,
        ) -> IoFuture<'a, Result<DocumentSnapshot, AppError>> {
            Box::pin(async move {
                Ok(DocumentSnapshot {
                    bytes: self.files.lock().unwrap().get(&target.native_path).cloned(),
                    generation: None,
                })
            })
        }

        fn replace<'a>(
            &'a self,
            target: &'a ResourceLocator,
            expected: DocumentSnapshot,
            bytes: Vec<u8>,
        ) -> IoFuture<'a, Result<DocumentCommitReceipt, DocumentWriteFailure>> {
            Box::pin(async move {
                let mut files = self.files.lock().unwrap();
                if files.get(&target.native_path) != expected.bytes.as_ref() {
                    return Err(DocumentWriteFailure::not_published(AppError::StaleTarget));
                }
                files.insert(target.native_path.clone(), bytes.clone());
                Ok(DocumentSnapshot {
                    bytes: Some(bytes),
                    generation: None,
                })
            })
        }

        fn remove<'a>(
            &'a self,
            target: &'a ResourceLocator,
            expected: DocumentSnapshot,
        ) -> IoFuture<'a, Result<(), DocumentWriteFailure>> {
            Box::pin(async move {
                let mut files = self.files.lock().unwrap();
                if files.get(&target.native_path) != expected.bytes.as_ref() {
                    return Err(DocumentWriteFailure::not_published(AppError::StaleTarget));
                }
                files.remove(&target.native_path);
                Ok(())
            })
        }
    }

    fn locator() -> ResourceLocator {
        ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: "/project/skills-lock.json".to_string(),
        }
    }

    fn initial() -> Value {
        json!({
            "version": 1,
            "skills": {
                "demo": { "source": "old", "computedHash": "old", "futureEntry": 7 },
                "other": { "source": "keep", "computedHash": "keep" }
            },
            "defaultTargetAgents": { "global": ["old"], "project": [] },
            "lastSelectedAgents": ["old"],
            "futureRoot": { "keep": true }
        })
    }

    fn setup() -> (Arc<FakeIo>, LockPlanCommitter<FakeIo>, LosslessLockDocument) {
        let io = Arc::new(FakeIo::default());
        io.files.lock().unwrap().insert(
            locator().native_path,
            serde_json::to_vec_pretty(&initial()).unwrap(),
        );
        let document =
            LosslessLockDocument::parse(&serde_json::to_vec(&initial()).unwrap()).unwrap();
        (io.clone(), LockPlanCommitter::new(io), document)
    }

    fn mutation(expected: LockExpectedState) -> PreparedLockMutation {
        PreparedLockMutation {
            target: locator(),
            legacy_target: None,
            schema: LockSchema::Project,
            entry: LockEntryMutation::Replace {
                key: "demo".to_string(),
                replacement: json!({
                "source": "new",
                "sourceType": "local",
                "computedHash": "new",
                "remoteHash": "remote"
                }),
            },
            root_replacements: Default::default(),
            expected,
        }
    }

    #[test]
    fn confirmation_compares_the_original_record_even_after_in_memory_conversion() {
        let raw = LosslessLockDocument::parse(
            br#"{"version":1,"skills":{"demo":{"computedHash":"old"}}}"#,
        )
        .unwrap();
        let mut converted = raw.clone();
        converted
            .convert_project_hashes(BTreeMap::from([("demo".to_owned(), "a".repeat(64))]))
            .unwrap();
        let plan = mutation(LockExpectedState::capture(
            &converted,
            ["demo"],
            std::iter::empty::<&str>(),
        ));
        plan.check_directory_owners(&raw).unwrap();
        plan.check_directory_owners(&converted).unwrap();
        let conflicting = LosslessLockDocument::parse(
            br#"{"version":1,"skills":{"demo":{"computedHash":"old"},"Demo":{}}}"#,
        )
        .unwrap();
        assert!(plan.check_directory_owners(&conflicting).is_err());
    }

    #[test]
    fn confirmation_rejects_a_new_exact_key_alongside_the_legacy_key() {
        let (_, _, document) = setup();
        let mut plan = mutation(LockExpectedState::capture(
            &document,
            ["demo", "Demo"],
            std::iter::empty::<&str>(),
        ));
        plan.entry = LockEntryMutation::MoveAndReplace {
            from: "demo".into(),
            to: "Demo".into(),
            replacement: json!({}),
        };
        plan.check_directory_owners(&document).unwrap();
        let mut external = initial();
        external["skills"]["Demo"] = external["skills"]["other"].clone();
        let changed = LosslessLockDocument::parse(&serde_json::to_vec(&external).unwrap()).unwrap();
        assert!(plan.check_directory_owners(&changed).is_err());
    }

    #[tokio::test]
    async fn preexisting_directory_claim_cannot_authorize_a_second_owner() {
        let (io, committer, _) = setup();
        let mut lock = initial();
        lock["skills"]["DEMO"] = lock["skills"]["other"].clone();
        let bytes = serde_json::to_vec(&lock).unwrap();
        let document = LosslessLockDocument::parse(&bytes).unwrap();
        io.files
            .lock()
            .unwrap()
            .insert(locator().native_path, bytes.clone());
        let expected = LockExpectedState::capture(&document, ["demo"], std::iter::empty::<&str>());
        assert!(matches!(
            committer.commit(mutation(expected)).await,
            Err(DocumentWriteFailure {
                error: AppError::LockConflict { .. },
                ..
            })
        ));
        assert_eq!(io.files.lock().unwrap()[&locator().native_path], bytes);
    }

    #[tokio::test]
    async fn new_directory_claim_invalidates_an_otherwise_unchanged_entry() {
        let (io, committer, document) = setup();
        let expected = LockExpectedState::capture(&document, ["demo"], std::iter::empty::<&str>());
        let mut external = initial();
        external["skills"]["DEMO"] = external["skills"]["other"].clone();
        let bytes = serde_json::to_vec(&external).unwrap();
        io.files
            .lock()
            .unwrap()
            .insert(locator().native_path, bytes.clone());
        assert!(matches!(
            committer.commit(mutation(expected)).await,
            Err(DocumentWriteFailure {
                error: AppError::LockConflict { .. },
                publication: crate::storage::atomic_document::PublicationState::NotPublished,
                ..
            })
        ));
        assert_eq!(io.files.lock().unwrap()[&locator().native_path], bytes);
    }

    #[tokio::test]
    async fn target_entry_change_conflicts_but_unrelated_changes_merge() {
        let (io, committer, document) = setup();
        let expected = LockExpectedState::capture(&document, ["demo"], std::iter::empty::<&str>());
        let mut external = initial();
        external["skills"]["other"]["computedHash"] = json!("external");
        external["futureRoot"]["revision"] = json!(2);
        io.files.lock().unwrap().insert(
            locator().native_path,
            serde_json::to_vec(&external).unwrap(),
        );

        committer
            .commit(mutation(expected.clone()))
            .await
            .expect("merge");
        let merged: Value =
            serde_json::from_slice(&io.files.lock().unwrap()[&locator().native_path]).unwrap();
        assert_eq!(merged["skills"]["demo"]["computedHash"], "new");
        assert_eq!(merged["skills"]["demo"]["futureEntry"], 7);
        assert_eq!(merged["skills"]["other"]["computedHash"], "external");
        assert_eq!(merged["futureRoot"]["revision"], 2);

        let mut changed_target = merged;
        changed_target["skills"]["demo"]["computedHash"] = json!("another-writer");
        io.files.lock().unwrap().insert(
            locator().native_path,
            serde_json::to_vec(&changed_target).unwrap(),
        );
        assert!(matches!(
            committer.commit(mutation(expected)).await,
            Err(DocumentWriteFailure {
                error: AppError::LockConflict { .. },
                publication: crate::storage::atomic_document::PublicationState::NotPublished,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn owned_root_change_conflicts() {
        let (io, committer, document) = setup();
        let expected = LockExpectedState::capture(
            &document,
            ["demo"],
            ["defaultTargetAgents", "lastSelectedAgents"],
        );
        let mut external = initial();
        external["defaultTargetAgents"]["global"] = json!(["external"]);
        io.files.lock().unwrap().insert(
            locator().native_path,
            serde_json::to_vec(&external).unwrap(),
        );
        let mut prepared = mutation(expected);
        prepared.root_replacements.insert(
            "defaultTargetAgents".to_string(),
            json!({ "global": ["new"], "project": [] }),
        );
        prepared
            .root_replacements
            .insert("lastSelectedAgents".to_string(), json!(["new"]));

        assert!(matches!(
            committer.commit(prepared).await,
            Err(DocumentWriteFailure {
                error: AppError::LockConflict { .. },
                publication: crate::storage::atomic_document::PublicationState::NotPublished,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn receipt_advances_only_owned_expected_state_for_the_next_unit() {
        let (_io, committer, document) = setup();
        let mut expected = LockExpectedState::capture(
            &document,
            ["demo"],
            ["defaultTargetAgents", "lastSelectedAgents"],
        );
        let mut first = mutation(expected.clone());
        first.root_replacements.insert(
            "defaultTargetAgents".to_string(),
            json!({ "global": ["new"], "project": [] }),
        );
        first
            .root_replacements
            .insert("lastSelectedAgents".to_string(), json!(["new"]));
        let receipt = committer.commit(first).await.expect("first commit");
        expected.advance(&receipt);

        let mut second = mutation(expected);
        second.entry = LockEntryMutation::Replace {
            key: "demo".to_string(),
            replacement: json!({
                "source": "second",
                "sourceType": "local",
                "computedHash": "second"
            }),
        };
        committer.commit(second).await.expect("second commit");
    }

    #[tokio::test]
    async fn move_and_replace_validates_both_keys_and_preserves_old_unknown_fields() {
        let (io, committer, document) = setup();
        let expected = LockExpectedState::capture(
            &document,
            ["demo", "ce:review"],
            std::iter::empty::<&str>(),
        );
        let prepared = PreparedLockMutation {
            target: locator(),
            legacy_target: None,
            schema: LockSchema::Project,
            entry: LockEntryMutation::MoveAndReplace {
                from: "demo".to_string(),
                to: "ce:review".to_string(),
                replacement: json!({
                    "source": "new",
                    "sourceType": "well-known",
                    "computedHash": "new"
                }),
            },
            root_replacements: Default::default(),
            expected,
        };

        committer.commit(prepared).await.expect("move entry");
        let moved: Value =
            serde_json::from_slice(&io.files.lock().unwrap()[&locator().native_path]).unwrap();
        assert!(moved["skills"].get("demo").is_none());
        assert_eq!(moved["skills"]["ce:review"]["source"], "new");
        assert_eq!(moved["skills"]["ce:review"]["futureEntry"], 7);
    }

    #[tokio::test]
    async fn move_and_replace_rejects_a_change_to_either_key_without_writing() {
        for changed_key in ["demo", "ce:review"] {
            let (io, committer, document) = setup();
            let expected = LockExpectedState::capture(
                &document,
                ["demo", "ce:review"],
                std::iter::empty::<&str>(),
            );
            let mut external = initial();
            external["skills"][changed_key] = json!({ "source": "external" });
            let external_bytes = serde_json::to_vec(&external).unwrap();
            io.files
                .lock()
                .unwrap()
                .insert(locator().native_path, external_bytes.clone());

            let result = committer
                .commit(PreparedLockMutation {
                    target: locator(),
                    legacy_target: None,
                    schema: LockSchema::Project,
                    entry: LockEntryMutation::MoveAndReplace {
                        from: "demo".to_string(),
                        to: "ce:review".to_string(),
                        replacement: json!({ "source": "new" }),
                    },
                    root_replacements: Default::default(),
                    expected,
                })
                .await;

            assert!(matches!(
                result,
                Err(DocumentWriteFailure {
                    error: AppError::LockConflict { .. },
                    publication: crate::storage::atomic_document::PublicationState::NotPublished,
                    ..
                })
            ));
            assert_eq!(
                io.files.lock().unwrap()[&locator().native_path],
                external_bytes
            );
        }
    }
}
