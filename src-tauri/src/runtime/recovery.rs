use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::application::recovery::RecoveryService;
use crate::environment::native::recovery::NativeRecoveryMarkerStore;
use crate::environment::native::tree::inspect_entry_no_follow;
use crate::environment::recovery::{
    RecoveryEntryPhase, RecoveryExpectedEntryState, RecoveryFuture, RecoveryMarker,
    RecoveryMarkerEntry, RecoveryMarkerKind, RecoveryMarkerStore,
};
use crate::environment::types::EnvironmentRef;
use crate::environment::wsl::operations::entry::{inspect_entries, PosixEntryKind};
use crate::environment::wsl::operations::recovery::WslRecoveryMarkerStore;
use crate::environment::wsl::{WslRuntime, WslWorkspace};
use crate::error::AppError;
use crate::storage::recovery_repository::{
    RecoveryConsistency, RecoveryConsistencyChecker, RecoveryRepository,
    RepositoryRecoveryMarkerStore,
};

#[derive(Clone)]
pub struct RuntimeRecoveryConsistencyChecker {
    environments: Arc<WslRuntime>,
}

impl RuntimeRecoveryConsistencyChecker {
    pub fn new(environments: Arc<WslRuntime>) -> Self {
        Self { environments }
    }

    async fn check_runtime(
        &self,
        marker: &RecoveryMarker,
    ) -> Result<RecoveryConsistency, AppError> {
        let mut require_original_directories = false;
        if let Some(conversion) = marker
            .lock_conversion
            .as_ref()
            .filter(|_| marker.kind != RecoveryMarkerKind::CleanupOnly)
        {
            let io: Box<dyn crate::storage::atomic_document::AtomicDocumentIo> =
                match &marker.environment {
                    EnvironmentRef::Native => {
                        Box::new(crate::environment::native::atomic_file::NativeAtomicDocumentIo)
                    }
                    EnvironmentRef::Wsl { distro_name } => Box::new(
                        crate::environment::wsl::operations::atomic_file::WslAtomicDocumentIo::new(
                            self.environments.workspace(distro_name)?,
                        ),
                    ),
                };
            let current = match crate::storage::lock_plan::load_lock_document(
                io.as_ref(),
                &conversion.target,
                conversion.legacy_target.as_ref(),
                crate::core::lossless_lock::LockSchema::Project,
            )
            .await
            {
                Ok(document) => document,
                Err(AppError::Json { .. } | AppError::ConfigurationCorrupted { .. }) => {
                    return Ok(RecoveryConsistency::Inconsistent);
                }
                Err(error) => return Err(error),
            };
            let value = current.into_value();
            require_original_directories = value == conversion.before;
            if !require_original_directories && value != conversion.after {
                return Ok(RecoveryConsistency::Inconsistent);
            }
        }
        match &marker.environment {
            EnvironmentRef::Native => {
                let marker = marker.clone();
                tokio::task::spawn_blocking(move || {
                    check_native_marker(&marker, require_original_directories)
                })
                .await
                .map_err(|error| AppError::ExecutionFailed {
                    message: format!("native recovery consistency task failed: {error}"),
                })?
            }
            EnvironmentRef::Wsl { distro_name } => {
                let marker = marker.clone();
                let workspace = self.environments.workspace(distro_name)?;
                check_wsl_marker(&workspace, &marker, require_original_directories).await
            }
        }
    }
}

impl RecoveryConsistencyChecker for RuntimeRecoveryConsistencyChecker {
    fn check<'a>(
        &'a self,
        marker: &'a RecoveryMarker,
    ) -> RecoveryFuture<'a, Result<RecoveryConsistency, AppError>> {
        Box::pin(async move {
            match self.check_runtime(marker).await {
                Err(error) if environment_unavailable(&error) => {
                    Ok(RecoveryConsistency::EnvironmentUnavailable)
                }
                result => result,
            }
        })
    }
}

fn check_native_marker(
    marker: &RecoveryMarker,
    require_original_directories: bool,
) -> Result<RecoveryConsistency, AppError> {
    for entry in &marker.entries {
        let destination = inspect_entry_no_follow(Path::new(&entry.destination.native_path))?;
        let backup_exists = entry
            .backup
            .as_ref()
            .map(|backup| {
                inspect_entry_no_follow(Path::new(&backup.native_path))
                    .map(|state| state.fingerprint.0 != "entry-v1-missing")
            })
            .transpose()?
            .unwrap_or(false);
        let consistent = if require_original_directories {
            destination.fingerprint.0 == entry.original_fingerprint && !backup_exists
        } else {
            entry_is_consistent(entry, &destination.fingerprint.0, backup_exists)
        };
        if !consistent {
            return Ok(RecoveryConsistency::Inconsistent);
        }
    }
    Ok(RecoveryConsistency::Consistent)
}

async fn check_wsl_marker(
    workspace: &WslWorkspace,
    marker: &RecoveryMarker,
    require_original_directories: bool,
) -> Result<RecoveryConsistency, AppError> {
    for entry in &marker.entries {
        let mut paths = vec![entry.destination.native_path.clone()];
        if let Some(backup) = &entry.backup {
            paths.push(backup.native_path.clone());
        }
        let states = inspect_entries(workspace, &paths, None).await?;
        let destination = &states[0].fingerprint.0;
        let backup_exists = states
            .get(1)
            .is_some_and(|state| state.kind != PosixEntryKind::Missing);
        let consistent = if require_original_directories {
            destination == &entry.original_fingerprint && !backup_exists
        } else {
            entry_is_consistent(entry, destination, backup_exists)
        };
        if !consistent {
            return Ok(RecoveryConsistency::Inconsistent);
        }
    }
    Ok(RecoveryConsistency::Consistent)
}

fn entry_is_consistent(
    entry: &RecoveryMarkerEntry,
    destination_fingerprint: &str,
    backup_exists: bool,
) -> bool {
    if entry.expected_state == RecoveryExpectedEntryState::Unknown
        || entry.original_fingerprint.is_empty()
    {
        return false;
    }
    let destination_missing = destination_fingerprint == "entry-v1-missing";
    let original_matches = destination_fingerprint == entry.original_fingerprint;
    match entry.phase {
        RecoveryEntryPhase::Staged | RecoveryEntryPhase::BackedUp => {
            original_matches && !backup_exists
        }
        RecoveryEntryPhase::Swapped
        | RecoveryEntryPhase::Verified
        | RecoveryEntryPhase::LockCommitted => match entry.expected_state {
            RecoveryExpectedEntryState::Present => !destination_missing,
            RecoveryExpectedEntryState::Missing => destination_missing,
            RecoveryExpectedEntryState::Unknown => false,
        },
        RecoveryEntryPhase::RestoreFailed => original_matches,
    }
}

fn environment_unavailable(error: &AppError) -> bool {
    matches!(
        error,
        AppError::EnvironmentUnavailable { .. }
            | AppError::EnvironmentDiscoveryFailed { .. }
            | AppError::WslCommandFailed { .. }
            | AppError::WslCommandTimedOut
    )
}

pub type RuntimeRecoveryRepository = RecoveryRepository<RuntimeRecoveryConsistencyChecker>;
pub type RuntimeRecoveryService = RecoveryService<RuntimeRecoveryConsistencyChecker>;

pub struct RuntimeRecoveryGraph {
    repository: Arc<RuntimeRecoveryRepository>,
    native_store: Arc<dyn RecoveryMarkerStore>,
}

impl RuntimeRecoveryGraph {
    pub fn new(
        environments: Arc<WslRuntime>,
        recovery_root: std::path::PathBuf,
    ) -> Result<Self, AppError> {
        let native_underlying = Arc::new(NativeRecoveryMarkerStore::new(recovery_root)?);
        let checker = Arc::new(RuntimeRecoveryConsistencyChecker::new(environments.clone()));
        let repository_store: Arc<dyn RecoveryMarkerStore> = native_underlying.clone();
        let repository = Arc::new(RecoveryRepository::new(vec![repository_store], checker));
        let native_store: Arc<dyn RecoveryMarkerStore> = Arc::new(
            RepositoryRecoveryMarkerStore::new(EnvironmentRef::Native, Arc::clone(&repository)),
        );
        Ok(Self {
            repository,
            native_store,
        })
    }

    pub fn native_store(&self) -> Arc<dyn RecoveryMarkerStore> {
        Arc::clone(&self.native_store)
    }

    pub fn wsl_store(
        &self,
        workspace: WslWorkspace,
    ) -> Result<Arc<dyn RecoveryMarkerStore>, AppError> {
        let environment = EnvironmentRef::Wsl {
            distro_name: workspace.distro_name().to_string(),
        };
        let underlying: Arc<dyn RecoveryMarkerStore> =
            Arc::new(WslRecoveryMarkerStore::new(workspace));
        self.repository.register_store(underlying)?;
        Ok(Arc::new(RepositoryRecoveryMarkerStore::new(
            environment,
            Arc::clone(&self.repository),
        )))
    }

    pub(crate) fn active_wsl_store(
        &self,
        workspace: WslWorkspace,
    ) -> Result<Arc<dyn RecoveryMarkerStore>, AppError> {
        let environment = EnvironmentRef::Wsl {
            distro_name: workspace.distro_name().to_string(),
        };
        let underlying: Arc<dyn RecoveryMarkerStore> =
            Arc::new(WslRecoveryMarkerStore::new(workspace));
        self.repository.register_store(underlying)?;
        Ok(Arc::new(RepositoryRecoveryMarkerStore::new(
            environment,
            Arc::clone(&self.repository),
        )))
    }

    pub async fn reindex_wsl(&self, workspace: WslWorkspace) -> Result<(), AppError> {
        let environment = EnvironmentRef::Wsl {
            distro_name: workspace.distro_name().to_string(),
        };
        let underlying: Arc<dyn RecoveryMarkerStore> =
            Arc::new(WslRecoveryMarkerStore::new(workspace));
        self.repository.register_store(underlying)?;
        self.repository
            .reindex_environment(&environment, &HashSet::new())
            .await
    }

    pub fn service(&self) -> RuntimeRecoveryService {
        RecoveryService::new(Arc::clone(&self.repository))
    }

    pub async fn reindex_native(&self) -> Result<(), AppError> {
        self.repository
            .reindex_environment(&EnvironmentRef::Native, &HashSet::new())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::recovery::RecoveryResourceState;
    use crate::environment::recovery::{
        RecoveryLockConversion, RecoveryMarkerKind, RecoverySubject, RECOVERY_MARKER_SCHEMA_VERSION,
    };
    use crate::environment::types::ResourceLocator;
    use crate::error::RecoveryResourceId;

    fn conversion_marker(root: &Path, name: &str) -> RecoveryMarker {
        let project = root.join(name);
        let destination = project.join(".agents").join("skills").join("demo");
        let backup = destination.with_file_name(".skill-deck-backup-demo");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(destination.join("SKILL.md"), b"current content").unwrap();
        std::fs::write(backup.join("SKILL.md"), b"previous content").unwrap();
        let locator = |path: &Path| ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string_lossy().into_owned(),
        };
        let before =
            serde_json::json!({"version":1,"skills":{"demo":{"computedHash":"a".repeat(64)}}});
        let after =
            serde_json::json!({"version":2,"skills":{"demo":{"computedHash":"b".repeat(64)}}});
        std::fs::write(
            project.join("skills-lock.json"),
            serde_json::to_vec(&after).unwrap(),
        )
        .unwrap();
        RecoveryMarker {
            lock_conversion: Some(Box::new(RecoveryLockConversion {
                target: locator(&project.join("skills-lock.json")),
                legacy_target: None,
                before,
                after,
            })),
            schema_version: RECOVERY_MARKER_SCHEMA_VERSION,
            resource_id: RecoveryResourceId::parse(format!("recovery-{name}")).unwrap(),
            kind: RecoveryMarkerKind::CleanupOnly,
            environment: EnvironmentRef::Native,
            operation_id: format!("operation-{name}"),
            unit_id: "update:demo".into(),
            subject: Some(RecoverySubject {
                operation_kind: crate::core::mutation::MutationKind::Update,
                skill_name: "demo".into(),
                context: crate::environment::types::SkillLocationRef {
                    environment: EnvironmentRef::Native,
                    scope: crate::environment::types::SkillLocation::Project {
                        project_id: name.into(),
                    },
                },
            }),
            created_at_epoch_ms: 1_000,
            entries: vec![RecoveryMarkerEntry {
                physical_target_digest: "target-demo".into(),
                destination: locator(&destination),
                backup: Some(locator(&backup)),
                expected_state: RecoveryExpectedEntryState::Present,
                original_fingerprint: inspect_entry_no_follow(&backup).unwrap().fingerprint.0,
                phase: RecoveryEntryPhase::LockCommitted,
            }],
        }
    }

    #[tokio::test]
    async fn conversion_cleanup_allows_later_project_writes() {
        use crate::application::mutation::coordinator::PreparedLockCommitter;
        use crate::core::lossless_lock::{LockSchema, LosslessLockDocument};
        use crate::storage::lock_plan::{
            LockEntryMutation, LockExpectedState, PreparedLockMutation,
        };
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let marker = conversion_marker(&root, "project");
        let conversion = marker.lock_conversion.as_ref().unwrap();
        let document =
            LosslessLockDocument::parse(&serde_json::to_vec(&conversion.after).unwrap()).unwrap();
        crate::runtime::plan_runner::RuntimeLockCommitter::new()
            .commit(&PreparedLockMutation {
                target: conversion.target.clone(),
                legacy_target: None,
                schema: LockSchema::Project,
                entry: LockEntryMutation::Replace {
                    key: "other".into(),
                    replacement: serde_json::json!({"computedHash":"c".repeat(64)}),
                },
                root_replacements: Default::default(),
                expected: LockExpectedState::capture(
                    &document,
                    ["other"],
                    std::iter::empty::<&str>(),
                ),
            })
            .await
            .unwrap();
        let current_lock = std::fs::read(&conversion.target.native_path).unwrap();
        let store = NativeRecoveryMarkerStore::new(root.join("recovery")).unwrap();
        store.create(&marker).await.unwrap();
        let graph =
            RuntimeRecoveryGraph::new(Arc::new(WslRuntime::default()), root.join("recovery"))
                .unwrap();
        graph.reindex_native().await.unwrap();
        let service = graph.service();
        let status = service.status(&marker.resource_id).await.unwrap();
        assert_eq!(status.state, RecoveryResourceState::ConsistentCanCleanup);

        let checker = RuntimeRecoveryConsistencyChecker::new(Arc::new(WslRuntime::default()));
        for kind in [
            RecoveryMarkerKind::InProgress,
            RecoveryMarkerKind::RecoveryRequired,
        ] {
            let mut unconfirmed = marker.clone();
            unconfirmed.kind = kind;
            assert_eq!(
                checker.check(&unconfirmed).await.unwrap(),
                RecoveryConsistency::Inconsistent
            );
        }
        let destination = Path::new(&marker.entries[0].destination.native_path);
        let moved = destination.with_file_name("temporarily-moved");
        std::fs::rename(destination, &moved).unwrap();
        assert_eq!(
            checker.check(&marker).await.unwrap(),
            RecoveryConsistency::Inconsistent
        );
        std::fs::rename(&moved, destination).unwrap();
        service
            .confirm_resolved(&marker.resource_id, &status.revision)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(&conversion.target.native_path).unwrap(),
            current_lock
        );
        assert_eq!(
            std::fs::read(Path::new(&marker.entries[0].destination.native_path).join("SKILL.md"))
                .unwrap(),
            b"current content"
        );
        assert!(!Path::new(&marker.entries[0].backup.as_ref().unwrap().native_path).exists());
        assert!(service.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn invalid_conversion_lock_does_not_hide_other_recoveries() {
        for kind in [
            RecoveryMarkerKind::InProgress,
            RecoveryMarkerKind::RecoveryRequired,
        ] {
            for bytes in [
                b"<<<<<<< unresolved merge".as_slice(),
                br#"{"version":2,"skills":[]}"#,
                br#"{"version":3,"skills":{}}"#,
            ] {
                let temp = tempfile::tempdir().unwrap();
                let root = std::fs::canonicalize(temp.path()).unwrap();
                let mut invalid = conversion_marker(&root, "invalid");
                invalid.kind = kind;
                let invalid_lock = &invalid.lock_conversion.as_ref().unwrap().target.native_path;
                std::fs::write(invalid_lock, bytes).unwrap();
                let healthy = conversion_marker(&root, "healthy");
                let store = NativeRecoveryMarkerStore::new(root.join("recovery")).unwrap();
                store.create(&invalid).await.unwrap();
                store.create(&healthy).await.unwrap();
                let graph = RuntimeRecoveryGraph::new(
                    Arc::new(WslRuntime::default()),
                    root.join("recovery"),
                )
                .unwrap();
                graph.reindex_native().await.unwrap();
                let service = graph.service();
                let statuses = service.list().await.unwrap();
                assert_eq!(statuses.len(), 2);
                let invalid_status = statuses
                    .iter()
                    .find(|status| status.resource_id == invalid.resource_id)
                    .unwrap();
                assert_eq!(invalid_status.state, RecoveryResourceState::NeedsAttention);
                assert!(matches!(
                    service
                        .confirm_resolved(&invalid.resource_id, &invalid_status.revision)
                        .await,
                    Err(AppError::StaleTarget)
                ));
                let healthy_status = statuses
                    .iter()
                    .find(|status| status.resource_id == healthy.resource_id)
                    .unwrap();
                assert_eq!(
                    healthy_status.state,
                    RecoveryResourceState::ConsistentCanCleanup
                );
                service
                    .confirm_resolved(&healthy.resource_id, &healthy_status.revision)
                    .await
                    .unwrap();
                assert_eq!(service.list().await.unwrap().len(), 1);
                assert_eq!(std::fs::read(invalid_lock).unwrap(), bytes);
                assert_eq!(
                    std::fs::read(
                        Path::new(&invalid.entries[0].backup.as_ref().unwrap().native_path)
                            .join("SKILL.md")
                    )
                    .unwrap(),
                    b"previous content"
                );
            }
        }
    }

    fn entry(
        phase: RecoveryEntryPhase,
        expected_state: RecoveryExpectedEntryState,
        original: &str,
    ) -> RecoveryMarkerEntry {
        RecoveryMarkerEntry {
            physical_target_digest: "target-1".to_string(),
            destination: ResourceLocator {
                environment: EnvironmentRef::Native,
                native_path: "/work/demo".to_string(),
            },
            backup: Some(ResourceLocator {
                environment: EnvironmentRef::Native,
                native_path: "/work/.skill-deck-backup-demo".to_string(),
            }),
            expected_state,
            original_fingerprint: original.to_string(),
            phase,
        }
    }

    #[test]
    fn checker_distinguishes_successful_remove_from_restore_failure() {
        let removed = entry(
            RecoveryEntryPhase::LockCommitted,
            RecoveryExpectedEntryState::Missing,
            "entry-v1-original",
        );
        assert!(entry_is_consistent(&removed, "entry-v1-missing", true));

        let restore_failed = entry(
            RecoveryEntryPhase::RestoreFailed,
            RecoveryExpectedEntryState::Present,
            "entry-v1-original",
        );
        assert!(!entry_is_consistent(
            &restore_failed,
            "entry-v1-different",
            true
        ));
    }

    #[test]
    fn legacy_unknown_marker_never_becomes_automatic_cleanup() {
        let legacy = entry(
            RecoveryEntryPhase::LockCommitted,
            RecoveryExpectedEntryState::Unknown,
            "",
        );
        assert!(!entry_is_consistent(&legacy, "entry-v1-present", false));
        assert!(RecoveryResourceId::parse("recovery-legacy").is_ok());
    }
}
