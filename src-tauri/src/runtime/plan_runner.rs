use std::sync::{Arc, Mutex};

use crate::application::mutation::coordinator::{
    BoxFuture, MutationCoordinator, MutationUnitObserver, PreparedLockCommitter,
    RuntimeRevisionSnapshot, RuntimeRevisionSource,
};
use crate::application::mutation::executor::{MutationFuture, MutationPlanExecutor};
use crate::application::mutation::plan::{MutationPlan, RuntimeRevisions};
use crate::application::mutation::result::{ErrorReport, MutationUnitResult, MutationUnitStatus};
use crate::core::mutation::CancellationSignal;
use crate::environment::lock_io::NativeLockDocumentIo;
use crate::environment::native::materialize::{
    NativePreparedEntryExecutor, NativePreparedUnitExecutor,
};
use crate::environment::recovery::RecoveryMarkerStore;
use crate::environment::runtime::ExecutionBackend;
use crate::environment::types::{
    normalized_wsl_distro_name, same_environment_identity, EnvironmentKey, EnvironmentRef,
    SkillLocationRef,
};
use crate::environment::wsl::operations::materialize::WslPreparedUnitExecutor;
use crate::environment::wsl::WslRuntime;
use crate::error::AppError;
use crate::runtime::recovery::{RuntimeRecoveryGraph, RuntimeRecoveryService};
#[cfg(test)]
use crate::storage::atomic_document::AtomicDocumentIo;
use crate::storage::atomic_document::DocumentWriteFailure;
use crate::storage::lock_plan::{LockCommitReceipt, LockPlanCommitter, PreparedLockMutation};

#[derive(Default)]
pub struct RuntimeLockCommitter;

impl RuntimeLockCommitter {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(test)]
impl<I: AtomicDocumentIo> PreparedLockCommitter for LockPlanCommitter<I> {
    fn commit_verified<'a>(
        &'a self,
        mutation: &'a PreparedLockMutation,
        verify: BoxFuture<'a, Result<(), AppError>>,
    ) -> BoxFuture<'a, Result<LockCommitReceipt, DocumentWriteFailure>> {
        Box::pin(async move {
            verify.await.map_err(DocumentWriteFailure::not_published)?;
            self.commit(mutation.clone()).await
        })
    }
}

impl PreparedLockCommitter for RuntimeLockCommitter {
    fn commit_verified<'a>(
        &'a self,
        mutation: &'a PreparedLockMutation,
        verify: BoxFuture<'a, Result<(), AppError>>,
    ) -> BoxFuture<'a, Result<LockCommitReceipt, DocumentWriteFailure>> {
        Box::pin(async move {
            if mutation.target.environment != EnvironmentRef::Native {
                return Err(DocumentWriteFailure::not_published(
                    AppError::StaleEnvironment,
                ));
            }
            let io = NativeLockDocumentIo::acquire(&mutation.target).await?;
            verify.await.map_err(DocumentWriteFailure::not_published)?;
            LockPlanCommitter::new(Arc::new(io))
                .commit(mutation.clone())
                .await
        })
    }
}

pub struct RuntimePlanExecutor {
    environments: Arc<WslRuntime>,
    native_recovery: Arc<dyn RecoveryMarkerStore>,
    locks: Arc<dyn PreparedLockCommitter>,
    revisions: Arc<dyn RuntimeRevisionSource>,
    recovery_graph: Option<Arc<RuntimeRecoveryGraph>>,
}

#[derive(Clone)]
pub struct RuntimeExecutionDependencies {
    recovery: Arc<RuntimeRecoveryGraph>,
    locks: Arc<dyn PreparedLockCommitter>,
}

impl RuntimeExecutionDependencies {
    pub fn new(
        environments: Arc<WslRuntime>,
        recovery_root: std::path::PathBuf,
    ) -> Result<Self, AppError> {
        Ok(Self {
            recovery: Arc::new(RuntimeRecoveryGraph::new(
                environments.clone(),
                recovery_root,
            )?),
            locks: Arc::new(RuntimeLockCommitter::new()),
        })
    }

    pub fn executor(
        &self,
        environments: Arc<WslRuntime>,
        revisions: Arc<dyn RuntimeRevisionSource>,
    ) -> RuntimePlanExecutor {
        RuntimePlanExecutor::with_recovery_graph(
            environments,
            Arc::clone(&self.recovery),
            Arc::clone(&self.locks),
            revisions,
        )
    }

    pub fn recovery_service(&self) -> RuntimeRecoveryService {
        self.recovery.service()
    }

    pub fn recovery_graph(&self) -> Arc<RuntimeRecoveryGraph> {
        Arc::clone(&self.recovery)
    }
}

impl RuntimePlanExecutor {
    #[cfg(test)]
    pub fn new(
        environments: Arc<WslRuntime>,
        native_recovery: Arc<dyn RecoveryMarkerStore>,
        locks: Arc<dyn PreparedLockCommitter>,
        revisions: Arc<dyn RuntimeRevisionSource>,
    ) -> Self {
        Self {
            environments,
            native_recovery,
            locks,
            revisions,
            recovery_graph: None,
        }
    }

    pub fn with_recovery_graph(
        environments: Arc<WslRuntime>,
        recovery_graph: Arc<RuntimeRecoveryGraph>,
        locks: Arc<dyn PreparedLockCommitter>,
        revisions: Arc<dyn RuntimeRevisionSource>,
    ) -> Self {
        Self {
            environments,
            native_recovery: recovery_graph.native_store(),
            locks,
            revisions,
            recovery_graph: Some(recovery_graph),
        }
    }

    async fn run(
        &self,
        plan: MutationPlan,
        cancellation: CancellationSignal,
        observer: MutationUnitObserver<'_>,
    ) -> Vec<MutationUnitResult> {
        let environment = match single_plan_environment(&plan) {
            Ok(environment) => environment,
            Err(error) => return failed_plan(&plan, error),
        };
        match environment {
            EnvironmentRef::Native => {
                let backend = native_backend();
                if let Err(error) = validate_entry_backends(&plan, &backend) {
                    return failed_plan(&plan, error);
                }
                let entries = NativePreparedEntryExecutor::for_operation(
                    backend,
                    plan.operation_id.clone(),
                    plan.kind,
                    Arc::clone(&self.native_recovery),
                );
                MutationCoordinator::new(
                    NativePreparedUnitExecutor::new(entries, SharedLocks(Arc::clone(&self.locks))),
                    SharedRevisions(Arc::clone(&self.revisions)),
                )
                .execute_with_observer(plan, cancellation, observer)
                .await
            }
            EnvironmentRef::Wsl { distro_name } => {
                let workspace = match self.environments.workspace(&distro_name) {
                    Ok(workspace) => workspace,
                    Err(error) => return failed_plan(&plan, error),
                };
                let backend = ExecutionBackend::WslPosix {
                    distro_name: normalized_wsl_distro_name(&distro_name),
                };
                if let Err(error) = validate_entry_backends(&plan, &backend) {
                    return failed_plan(&plan, error);
                }
                let failure_units = failure_units(&plan);
                let plan = Arc::new(Mutex::new(Some(plan)));
                let revisions = Arc::clone(&self.revisions);
                let recovery_graph = self.recovery_graph.clone();
                let cancellation_for_run = cancellation.clone();
                let observer_for_run = Arc::clone(&observer);
                match self
                    .environments
                    .with_session(&distro_name, move |session| {
                        let workspace = workspace.clone();
                        let plan = plan.lock().expect("WSL plan handoff lock poisoned").take();
                        let revisions = Arc::clone(&revisions);
                        let recovery_graph = recovery_graph.clone();
                        let cancellation = cancellation_for_run.clone();
                        let observer = Arc::clone(&observer_for_run);
                        async move {
                            let plan = plan.ok_or_else(|| AppError::ExecutionFailed {
                                message: "WSL mutation plan was consumed more than once"
                                    .to_string(),
                            })?;
                            if let Some(graph) = &recovery_graph {
                                let _ = graph.active_wsl_store(workspace.clone())?;
                            }
                            let units = WslPreparedUnitExecutor::for_operation(
                                session,
                                workspace.clone(),
                                plan.operation_id.clone(),
                                plan.kind,
                            );
                            let results =
                                MutationCoordinator::new(units, SharedRevisions(revisions))
                                    .execute_with_observer(plan, cancellation, observer)
                                    .await;
                            if let Some(graph) = recovery_graph {
                                graph.wsl_store(workspace)?;
                            }
                            Ok(results)
                        }
                    })
                    .await
                {
                    Ok(results) => results,
                    Err(error) => failed_units(&failure_units, error),
                }
            }
        }
    }
}

impl MutationPlanExecutor for RuntimePlanExecutor {
    fn execute<'a>(
        &'a self,
        plan: MutationPlan,
        cancellation: CancellationSignal,
    ) -> MutationFuture<'a, Vec<MutationUnitResult>> {
        Box::pin(async move { self.run(plan, cancellation, Arc::new(|_| {})).await })
    }

    fn execute_with_observer<'a>(
        &'a self,
        plan: MutationPlan,
        cancellation: CancellationSignal,
        observer: MutationUnitObserver<'a>,
    ) -> MutationFuture<'a, Vec<MutationUnitResult>> {
        Box::pin(async move { self.run(plan, cancellation, observer).await })
    }
}

struct SharedLocks(Arc<dyn PreparedLockCommitter>);

impl PreparedLockCommitter for SharedLocks {
    fn commit_verified<'a>(
        &'a self,
        mutation: &'a PreparedLockMutation,
        verify: BoxFuture<'a, Result<(), AppError>>,
    ) -> BoxFuture<'a, Result<LockCommitReceipt, DocumentWriteFailure>> {
        self.0.commit_verified(mutation, verify)
    }
}

struct SharedRevisions(Arc<dyn RuntimeRevisionSource>);

impl RuntimeRevisionSource for SharedRevisions {
    fn current<'a>(
        &'a self,
        context: &'a SkillLocationRef,
    ) -> BoxFuture<'a, Result<RuntimeRevisions, AppError>> {
        self.0.current(context)
    }

    fn snapshot<'a>(
        &'a self,
        context: &'a SkillLocationRef,
    ) -> BoxFuture<'a, Result<RuntimeRevisionSnapshot, AppError>> {
        self.0.snapshot(context)
    }
}

fn single_plan_environment(plan: &MutationPlan) -> Result<EnvironmentRef, AppError> {
    let Some(first) = plan.units.first() else {
        return Err(AppError::Validation {
            field: Some("units".to_string()),
            message: "mutation plan has no units".to_string(),
        });
    };
    if plan
        .units
        .iter()
        .any(|unit| !same_environment_identity(&first.target.environment, &unit.target.environment))
    {
        return Err(AppError::StaleEnvironment);
    }
    Ok(first.target.environment.clone())
}

fn validate_entry_backends(
    plan: &MutationPlan,
    expected: &ExecutionBackend,
) -> Result<(), AppError> {
    if plan.units.iter().any(|unit| {
        unit.primary_entry
            .iter()
            .chain(&unit.additional_entries)
            .any(|entry| !same_backend(&entry.key.backend, expected))
    }) {
        return Err(AppError::StaleEnvironment);
    }
    Ok(())
}

fn same_backend(left: &ExecutionBackend, right: &ExecutionBackend) -> bool {
    match (left, right) {
        (ExecutionBackend::NativeWindows, ExecutionBackend::NativeWindows)
        | (ExecutionBackend::NativeUnix, ExecutionBackend::NativeUnix) => true,
        (
            ExecutionBackend::WslPosix { distro_name: left },
            ExecutionBackend::WslPosix { distro_name: right },
        ) => EnvironmentKey::wsl(left) == EnvironmentKey::wsl(right),
        _ => false,
    }
}

fn native_backend() -> ExecutionBackend {
    if cfg!(windows) {
        ExecutionBackend::NativeWindows
    } else {
        ExecutionBackend::NativeUnix
    }
}

#[derive(Clone)]
struct FailureUnit {
    id: String,
    skill_name: String,
    source: Option<SkillLocationRef>,
    target: SkillLocationRef,
}

fn failure_units(plan: &MutationPlan) -> Vec<FailureUnit> {
    plan.units
        .iter()
        .map(|unit| FailureUnit {
            id: unit.id.clone(),
            skill_name: unit.skill_name.clone(),
            source: unit.source.clone(),
            target: unit.target.clone(),
        })
        .collect()
}

fn failed_plan(plan: &MutationPlan, error: AppError) -> Vec<MutationUnitResult> {
    failed_units(&failure_units(plan), error)
}

fn failed_units(units: &[FailureUnit], error: AppError) -> Vec<MutationUnitResult> {
    units
        .iter()
        .map(|unit| {
            let report = ErrorReport::from_app_error(error.clone(), Some(unit.target.clone()));
            MutationUnitResult {
                unit_id: unit.id.clone(),
                skill_name: unit.skill_name.clone(),
                source: unit.source.clone(),
                target: unit.target.clone(),
                status: MutationUnitStatus::Failed,
                retryable: report.retryable,
                lock_committed: false,
                actual_mode: None,
                fallback_reason: None,
                agent_targets: Vec::new(),
                warnings: Vec::new(),
                error: Some(report),
                recovery: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::*;
    use crate::application::mutation::coordinator::{
        BoxFuture, MutationUnitProgress, PreparedLockCommitter, RuntimeRevisionSource,
    };
    use crate::application::mutation::executor::MutationPlanExecutor;
    use crate::application::mutation::plan::{
        ExecutionUnit, ExpectedTargetEntry, MutationPlan, PreparedEntryAction,
        PreparedEntryMutation, RuntimeRevisions,
    };
    use crate::application::payload_session::{PayloadSessionLimits, PayloadSessionManager};
    use crate::core::lossless_lock::{LockSchema, LosslessLockDocument};
    use crate::core::mutation::CancellationSignal;
    use crate::core::skill_payload::build_skill_payload;
    use crate::environment::native::recovery::NativeRecoveryMarkerStore;
    use crate::environment::native::tree::project_target;
    use crate::environment::runtime::{ContextSnapshotRevision, ExecutionBackend};
    use crate::environment::types::{
        EnvironmentRef, ResourceLocator, SkillLocation, SkillLocationRef,
    };
    use crate::environment::wsl::WslRuntime;
    use crate::error::AppError;
    use crate::models::InstallMode;
    use crate::storage::lock_plan::{LockCommitReceipt, LockExpectedState, PreparedLockMutation};

    struct NoLocks;

    impl PreparedLockCommitter for NoLocks {
        fn commit_verified<'a>(
            &'a self,
            _mutation: &'a PreparedLockMutation,
            _verify: BoxFuture<'a, Result<(), AppError>>,
        ) -> BoxFuture<'a, Result<LockCommitReceipt, DocumentWriteFailure>> {
            Box::pin(async { panic!("test plan has no lock mutation") })
        }
    }

    struct Revisions(RuntimeRevisions);

    impl RuntimeRevisionSource for Revisions {
        fn current<'a>(
            &'a self,
            _context: &'a SkillLocationRef,
        ) -> BoxFuture<'a, Result<RuntimeRevisions, AppError>> {
            Box::pin(async move { Ok(self.0.clone()) })
        }
    }

    #[tokio::test]
    async fn native_runner_executes_a_generic_plan_through_the_real_coordinator() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("SKILL.md"), b"new").unwrap();
        let payload = build_skill_payload(&source).unwrap();
        let payload_id = payload.payload_id.clone();
        let manager = PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000_000,
            },
            || 1_000,
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source")
            .await
            .unwrap();
        let handle = manager
            .acquire_payload(&discovery, "demo", payload)
            .await
            .unwrap();
        let lease = manager.pin_verified(&handle).await.unwrap();
        let destination = temp.path().join("target/demo");
        let backend = if cfg!(windows) {
            ExecutionBackend::NativeWindows
        } else {
            ExecutionBackend::NativeUnix
        };
        let projected = project_target(&destination, backend).unwrap();
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Global,
        };
        let revisions = RuntimeRevisions {
            registry: "registry-1".to_string(),
            environment: "environment-1".to_string(),
            context: ContextSnapshotRevision::parse("context-v1-runner").unwrap(),
        };
        let entry = PreparedEntryMutation {
            key: projected.key.clone(),
            destination: ResourceLocator {
                environment: EnvironmentRef::Native,
                native_path: projected
                    .physical_destination
                    .to_string_lossy()
                    .into_owned(),
            },
            action: PreparedEntryAction::Replace {
                payload_id: payload_id.clone(),
                requested_mode: InstallMode::Copy,
            },
            reader_agent_ids: Vec::new(),
        };
        let plan = MutationPlan {
            kind: crate::core::mutation::MutationKind::Install,
            operation_id: "operation-native-runner".to_string(),
            payloads: BTreeMap::from([(payload_id, lease)]),
            units: vec![ExecutionUnit {
                id: "install:demo".to_string(),
                skill_name: "demo".to_string(),
                source: None,
                target: context,
                expected_revisions: revisions.clone(),
                primary_entry: Some(entry),
                additional_entries: Vec::new(),
                lock_mutation: None,
                expected_targets: vec![ExpectedTargetEntry {
                    key: projected.key,
                    fingerprint: projected.fingerprint,
                    expected_content_manifest_hash: None,
                }],
            }],
        };
        let recovery =
            Arc::new(NativeRecoveryMarkerStore::new(temp.path().join("recovery")).unwrap());
        let runner = RuntimePlanExecutor::new(
            Arc::new(WslRuntime::default()),
            recovery,
            Arc::new(NoLocks),
            Arc::new(Revisions(revisions)),
        );

        let progress = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&progress);
        let results = runner
            .execute_with_observer(
                plan,
                CancellationSignal::default(),
                Arc::new(move |item| observed.lock().unwrap().push(item)),
            )
            .await;

        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].status,
            crate::application::mutation::result::MutationUnitStatus::Succeeded
        );
        assert_eq!(
            *progress.lock().unwrap(),
            vec![MutationUnitProgress {
                skill_name: "demo".to_string(),
                current: 1,
                total: 1,
            }]
        );
        assert_eq!(fs::read(destination.join("SKILL.md")).unwrap(), b"new");
    }

    #[tokio::test]
    async fn read_only_legacy_lock_can_migrate_to_a_new_project_lock() {
        migrate_read_only_legacy_lock(false).await;
    }

    #[tokio::test]
    #[cfg_attr(windows, ignore = "requires Windows file-symlink privilege")]
    async fn linked_legacy_lock_can_migrate_without_replacing_the_source_link() {
        migrate_read_only_legacy_lock(true).await;
    }

    async fn migrate_read_only_legacy_lock(linked: bool) {
        let temp = tempdir().unwrap();
        let target_path = temp.path().join("skills-lock.json");
        let legacy_path = temp.path().join(".agents/.skill-lock.json");
        fs::create_dir(legacy_path.parent().unwrap()).unwrap();
        let backing = if linked {
            temp.path().join("external-lock.json")
        } else {
            legacy_path.clone()
        };
        let original = br#"{"version":3,"futureRoot":true,"skills":{"demo":{"source":"owner/repo","sourceType":"github","skillFolderHash":"tree","future":7}}}"#;
        fs::write(&backing, original).unwrap();
        if linked {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&backing, &legacy_path).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::symlink_file(&backing, &legacy_path).unwrap();
        }
        let writable = fs::metadata(&backing).unwrap().permissions();
        let mut readonly = writable.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&backing, readonly).unwrap();
        let locator = |path: &std::path::Path| ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string_lossy().into_owned(),
        };
        let target = locator(&target_path);
        let legacy = locator(&legacy_path);
        let mut document = crate::storage::lock_plan::load_lock_document(
            &crate::environment::native::atomic_file::NativeAtomicDocumentIo,
            &target,
            Some(&legacy),
            LockSchema::Project,
        )
        .await
        .unwrap();
        document
            .convert_project_hashes(BTreeMap::from([("demo".into(), String::new())]))
            .unwrap();
        let mutation = PreparedLockMutation {
            target,
            legacy_target: Some(legacy),
            schema: LockSchema::Project,
            entry: crate::storage::lock_plan::LockEntryMutation::Replace {
                key: "new".into(),
                replacement: serde_json::json!({"source":"other/repo","computedHash":""}),
            },
            root_replacements: BTreeMap::new(),
            expected: LockExpectedState::capture(&document, ["new"], std::iter::empty::<&str>()),
        };
        let result = RuntimeLockCommitter::new().commit(&mutation).await;
        let still_readonly = fs::metadata(&backing).unwrap().permissions().readonly();
        fs::set_permissions(&backing, writable).unwrap();
        result.unwrap();
        assert!(still_readonly);
        assert_eq!(fs::read(&backing).unwrap(), original);
        if linked {
            assert_eq!(fs::read_link(legacy_path).unwrap(), backing);
        }
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(target_path).unwrap()).unwrap();
        assert_eq!(saved["version"], 2);
        assert_eq!(saved["futureRoot"], true);
        assert_eq!(saved["skills"]["demo"]["future"], 7);
        assert_eq!(saved["skills"]["demo"]["source"], "owner/repo");
        assert_eq!(saved["skills"]["new"]["source"], "other/repo");
    }

    #[tokio::test]
    #[cfg_attr(windows, ignore = "requires Windows file-symlink privilege")]
    async fn external_lock_links_are_preserved_at_commit() {
        for (schema, version) in [
            (LockSchema::Global, 3),
            (LockSchema::Project, 1),
            (LockSchema::Project, 2),
        ] {
            let temp = tempdir().unwrap();
            let target = temp.path().join("skills-lock.json");
            let external = temp.path().join("store.json");
            let bytes =
                serde_json::to_vec(&serde_json::json!({"version": version, "skills": {}})).unwrap();
            fs::write(&external, &bytes).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&external, &target).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::symlink_file(&external, &target).unwrap();
            let mutation = PreparedLockMutation {
                target: ResourceLocator {
                    environment: EnvironmentRef::Native,
                    native_path: target.to_string_lossy().into_owned(),
                },
                legacy_target: None,
                schema,
                entry: crate::storage::lock_plan::LockEntryMutation::Replace {
                    key: "demo".into(),
                    replacement: serde_json::json!({"computedHash":"new"}),
                },
                root_replacements: BTreeMap::new(),
                expected: LockExpectedState::capture(
                    &LosslessLockDocument::parse(&bytes).unwrap(),
                    ["demo"],
                    std::iter::empty::<&str>(),
                ),
            };
            assert!(RuntimeLockCommitter::new().commit(&mutation).await.is_err());
            assert_eq!(fs::read_link(target).unwrap(), external);
            assert_eq!(fs::read(external).unwrap(), bytes);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lock_replaced_by_a_link_after_read_is_preserved() {
        use crate::storage::atomic_document::{DocumentSnapshot, IoFuture};
        struct LinkAfterRead<I> {
            inner: Arc<I>,
            external: std::path::PathBuf,
        }
        impl<I: AtomicDocumentIo> AtomicDocumentIo for LinkAfterRead<I> {
            fn observe<'a>(
                &'a self,
                target: &'a ResourceLocator,
                max_bytes: u64,
            ) -> IoFuture<'a, Result<DocumentSnapshot, AppError>> {
                Box::pin(async move {
                    let snapshot = self.inner.observe(target, max_bytes).await?;
                    fs::rename(&target.native_path, &self.external)?;
                    std::os::unix::fs::symlink(&self.external, &target.native_path)?;
                    Ok(snapshot)
                })
            }
            fn replace<'a>(
                &'a self,
                target: &'a ResourceLocator,
                expected: DocumentSnapshot,
                bytes: Vec<u8>,
            ) -> IoFuture<'a, Result<DocumentSnapshot, DocumentWriteFailure>> {
                self.inner.replace(target, expected, bytes)
            }
            fn remove<'a>(
                &'a self,
                target: &'a ResourceLocator,
                expected: DocumentSnapshot,
            ) -> IoFuture<'a, Result<(), DocumentWriteFailure>> {
                self.inner.remove(target, expected)
            }
        }
        let temp = tempdir().unwrap();
        let path = temp.path().join("lock.json");
        let external = temp.path().join("external.json");
        let bytes = br#"{"version":3,"skills":{}}"#;
        fs::write(&path, bytes).unwrap();
        let mutation = PreparedLockMutation {
            target: ResourceLocator {
                environment: EnvironmentRef::Native,
                native_path: path.to_string_lossy().into_owned(),
            },
            legacy_target: None,
            schema: LockSchema::Global,
            entry: crate::storage::lock_plan::LockEntryMutation::Replace {
                key: "demo".into(),
                replacement: serde_json::json!({"source":"new"}),
            },
            root_replacements: BTreeMap::new(),
            expected: LockExpectedState::capture(
                &LosslessLockDocument::parse(bytes).unwrap(),
                ["demo"],
                std::iter::empty::<&str>(),
            ),
        };
        let io = LinkAfterRead {
            inner: Arc::new(
                NativeLockDocumentIo::acquire(&mutation.target)
                    .await
                    .unwrap(),
            ),
            external: external.clone(),
        };
        assert!(LockPlanCommitter::new(Arc::new(io))
            .commit(mutation)
            .await
            .is_err());
        assert_eq!(fs::read_link(path).unwrap(), external);
        assert_eq!(fs::read(external).unwrap(), bytes);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn lock_junctions_are_preserved_at_commit() {
        for schema in [LockSchema::Global, LockSchema::Project] {
            let temp = tempdir().unwrap();
            let external = temp.path().join("external");
            fs::create_dir(&external).unwrap();
            fs::write(external.join("keep"), b"untouched").unwrap();
            let target = temp.path().join("skills-lock.json");
            junction::create(&external, &target).unwrap();
            let mutation = PreparedLockMutation {
                target: ResourceLocator {
                    environment: EnvironmentRef::Native,
                    native_path: target.to_string_lossy().into_owned(),
                },
                legacy_target: None,
                schema,
                entry: crate::storage::lock_plan::LockEntryMutation::Remove { key: "demo".into() },
                root_replacements: BTreeMap::new(),
                expected: LockExpectedState::capture(
                    &LosslessLockDocument::empty(schema),
                    ["demo"],
                    std::iter::empty::<&str>(),
                ),
            };
            let failure = RuntimeLockCommitter::new()
                .commit(&mutation)
                .await
                .unwrap_err();
            assert!(
                matches!(failure.error, AppError::CapabilityUnavailable { capability, .. } if capability == "documentNotRegular")
            );
            assert!(junction::exists(&target).unwrap());
            assert_eq!(fs::read(external.join("keep")).unwrap(), b"untouched");
        }
    }

    #[tokio::test]
    async fn runtime_lock_committer_merges_cli_writes_after_waiting_for_the_writer() {
        let temp = tempdir().unwrap();
        let target = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: temp
                .path()
                .join("skills-lock.json")
                .to_string_lossy()
                .into_owned(),
        };
        let document = LosslessLockDocument::empty(LockSchema::Project);
        let mutation = PreparedLockMutation {
            target: target.clone(),
            legacy_target: None,
            schema: LockSchema::Project,
            entry: crate::storage::lock_plan::LockEntryMutation::Replace {
                key: "demo".to_string(),
                replacement: serde_json::json!({
                    "source": "owner/repo",
                    "computedHash": "computed"
                }),
            },
            root_replacements: BTreeMap::new(),
            expected: LockExpectedState::capture(&document, ["demo"], std::iter::empty::<&str>()),
        };
        let committer = RuntimeLockCommitter::new();

        let mutex = temp.path().join("skills-lock.json.lock");
        fs::write(&mutex, b"cli:writing").unwrap();
        let mut pending = committer.commit(&mutation);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(75), &mut pending)
                .await
                .is_err()
        );
        assert!(!std::path::Path::new(&target.native_path).exists());
        fs::write(
            &target.native_path,
            br#"{"version":2,"skills":{"other":{"source":"cli"}}}"#,
        )
        .unwrap();
        fs::remove_file(&mutex).unwrap();
        pending.await.unwrap();
        assert!(!mutex.exists());

        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(target.native_path).unwrap()).unwrap();
        assert_eq!(written["skills"]["demo"]["computedHash"], "computed");
        assert_eq!(written["skills"]["other"]["source"], "cli");
    }
}
