use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::application::agent_registry_source::AgentRegistrySnapshotSource;
use crate::application::mutation::coordinator::{
    BoxFuture, RuntimeAuthorityRevisions, RuntimeRevisionSnapshot, RuntimeRevisionSource,
};
use crate::application::mutation::plan::{stable_digest, RuntimeRevisions};
use crate::application::planning_facts::{
    ScopePlanningFuture, ScopePlanningSnapshot, ScopePlanningSnapshotSource,
};
use crate::core::agent_registry::AgentRegistrySnapshot;
use crate::core::projects::{ProjectPathSemantics, ProjectsFile};
use crate::core::skill_lock;
use crate::core::{get_config_path, paths::PATHS};
use crate::environment::agent_environment::inspect_eve_project;
use crate::environment::agent_environment::{AgentEnvironmentResolver, EnvironmentContext};
use crate::environment::context_resolver::ContextResolver;
use crate::environment::context_resolver::ResolvedContext;
use crate::environment::native::atomic_file::NativeAtomicDocumentIo;
use crate::environment::planning::{resolve_native_targets, resolve_wsl_targets};
use crate::environment::runtime::{
    context_snapshot_revision, ContextOwnedRootFields, ContextRevisionInput,
    PhysicalProjectIdentity,
};
use crate::environment::types::{
    EnvironmentRef, EnvironmentStatus, ResourceLocator, SkillLocation, SkillLocationRef,
};
use crate::environment::wsl::operations::atomic_file::WslAtomicDocumentIo;
use crate::environment::wsl::{WslRuntime, WslSession};
use crate::error::AppError;
use crate::models::InstallTargetInfo;
use crate::storage::atomic_document::AtomicDocumentIo;
use crate::storage::lock_plan::load_lock_document;
use crate::{core::lossless_lock::LockSchema, core::lossless_lock::LosslessLockDocument};

#[derive(Debug, Clone)]
pub struct NativeRuntimeSnapshot {
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub projects_path: PathBuf,
    pub global_lock_path: PathBuf,
    pub environment_variables: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct RuntimePlanningFactSource {
    registry: Arc<dyn AgentRegistrySnapshotSource>,
    environments: Arc<WslRuntime>,
    native: Arc<dyn NativeRuntimeSource>,
    libraries: Arc<dyn crate::application::skill_libraries::SkillLibraryRepository>,
}

impl RuntimePlanningFactSource {
    pub fn for_current_user(
        registry: Arc<dyn AgentRegistrySnapshotSource>,
        environments: Arc<WslRuntime>,
        libraries: Arc<dyn crate::application::skill_libraries::SkillLibraryRepository>,
    ) -> Self {
        Self {
            registry,
            environments,
            native: Arc::new(SystemNativeRuntimeSource),
            libraries,
        }
    }

    #[cfg(test)]
    pub fn with_native_snapshot(
        registry: Arc<dyn AgentRegistrySnapshotSource>,
        environments: Arc<WslRuntime>,
        native: NativeRuntimeSnapshot,
        libraries: Arc<dyn crate::application::skill_libraries::SkillLibraryRepository>,
    ) -> Self {
        Self {
            registry,
            environments,
            native: Arc::new(StaticNativeRuntimeSource(native)),
            libraries,
        }
    }

    async fn capture_install(
        &self,
        selection: Option<&std::collections::BTreeSet<String>>,
        context: &SkillLocationRef,
    ) -> Result<ScopePlanningSnapshot, AppError> {
        install_facts_from_base(
            self.capture_context_base(context).await?,
            selection,
            self.libraries.as_ref(),
            &self.environments,
        )
        .await
    }

    async fn capture_context_base(
        &self,
        context: &SkillLocationRef,
    ) -> Result<CapturedBase, AppError> {
        let registry = self.registry.snapshot();
        match &context.environment {
            EnvironmentRef::Native => self.capture_native_base(context, registry).await,
            EnvironmentRef::Wsl { distro_name } => {
                let context = context.clone();
                let registry = Arc::clone(&registry);
                let workspace = self.environments.workspace(distro_name)?;
                self.environments
                    .with_session_read_retry(distro_name, move |session| {
                        let context = context.clone();
                        let registry = Arc::clone(&registry);
                        let workspace = workspace.clone();
                        async move {
                            capture_wsl_base(&context, registry, session, workspace).await
                        }
                    })
                    .await
            }
        }
    }

    async fn capture_revisions(
        &self,
        context: &SkillLocationRef,
    ) -> Result<RuntimeRevisions, AppError> {
        Ok(self.capture_context_base(context).await?.revisions)
    }

    async fn capture_native_base(
        &self,
        context: &SkillLocationRef,
        registry: Arc<AgentRegistrySnapshot>,
    ) -> Result<CapturedBase, AppError> {
        let native = self.native.snapshot()?;
        let io = NativeAtomicDocumentIo;
        let projects = load_projects(
            &io,
            &ResourceLocator {
                environment: EnvironmentRef::Native,
                native_path: native.projects_path.to_string_lossy().into_owned(),
            },
            ProjectPathSemantics::native(),
        )
        .await?;
        let resolved = ContextResolver::resolve_native_from(
            context.clone(),
            native.home.clone(),
            native.global_lock_path.clone(),
            projects.projects.clone(),
        )?;
        let environment = native_environment_context(&resolved, &native);
        let targets =
            resolve_native_targets(&[resolved.skill_root.clone(), resolved.lock.clone()])?;
        let eve_targets = resolved
            .project
            .as_ref()
            .map(|project| crate::core::eve::eve_install_targets_for_project(&project.native_path))
            .unwrap_or_default();
        build_base(
            resolved,
            environment,
            registry,
            projects.schema_version,
            targets,
            eve_targets,
        )
    }
}

impl ScopePlanningSnapshotSource for RuntimePlanningFactSource {
    fn snapshot<'a>(
        &'a self,
        context: &'a SkillLocationRef,
    ) -> ScopePlanningFuture<'a, Result<ScopePlanningSnapshot, AppError>> {
        Box::pin(async move { self.capture_install(None, context).await })
    }

    fn current_lock<'a>(
        &'a self,
        context: &'a SkillLocationRef,
    ) -> ScopePlanningFuture<'a, Result<LosslessLockDocument, AppError>> {
        Box::pin(async move {
            let base = self.capture_context_base(context).await?;
            load_current_lock(&base).await
        })
    }

    fn snapshot_for_check<'a>(
        &'a self,
        context: &'a SkillLocationRef,
        names: &'a std::collections::BTreeSet<String>,
    ) -> ScopePlanningFuture<'a, Result<ScopePlanningSnapshot, AppError>> {
        Box::pin(async move { self.capture_install(Some(names), context).await })
    }
}

impl RuntimeRevisionSource for RuntimePlanningFactSource {
    fn current<'a>(
        &'a self,
        context: &'a SkillLocationRef,
    ) -> BoxFuture<'a, Result<RuntimeRevisions, AppError>> {
        Box::pin(async move { self.capture_revisions(context).await })
    }

    fn snapshot<'a>(
        &'a self,
        context: &'a SkillLocationRef,
    ) -> BoxFuture<'a, Result<RuntimeRevisionSnapshot, AppError>> {
        Box::pin(async move {
            let base = self.capture_context_base(context).await?;
            Ok(RuntimeRevisionSnapshot {
                revisions: base.revisions,
                authority: base.authority_revisions,
            })
        })
    }
}

trait NativeRuntimeSource: Send + Sync {
    fn snapshot(&self) -> Result<NativeRuntimeSnapshot, AppError>;
}

struct SystemNativeRuntimeSource;

impl NativeRuntimeSource for SystemNativeRuntimeSource {
    fn snapshot(&self) -> Result<NativeRuntimeSnapshot, AppError> {
        let home = crate::core::paths::home_dir().ok_or_else(|| AppError::Path {
            message: "cannot resolve home directory".to_string(),
        })?;
        Ok(NativeRuntimeSnapshot {
            home,
            config_home: PATHS.config_home.clone(),
            projects_path: get_config_path()?.with_file_name("projects.json"),
            global_lock_path: skill_lock::get_skill_lock_path(),
            environment_variables: std::env::vars().collect(),
        })
    }
}

#[cfg(test)]
struct StaticNativeRuntimeSource(NativeRuntimeSnapshot);

#[cfg(test)]
impl NativeRuntimeSource for StaticNativeRuntimeSource {
    fn snapshot(&self) -> Result<NativeRuntimeSnapshot, AppError> {
        Ok(self.0.clone())
    }
}

struct CapturedBase {
    resolved_context: ResolvedContext,
    environment_context: EnvironmentContext,
    registry: Arc<AgentRegistrySnapshot>,
    revisions: RuntimeRevisions,
    authority_revisions: RuntimeAuthorityRevisions,
    lock_schema: LockSchema,
    eve_targets: Vec<InstallTargetInfo>,
}

async fn capture_wsl_base(
    context: &SkillLocationRef,
    registry: Arc<AgentRegistrySnapshot>,
    session: WslSession,
    workspace: crate::environment::wsl::WslWorkspace,
) -> Result<CapturedBase, AppError> {
    let io = WslAtomicDocumentIo::from_active_session(session.clone(), workspace.clone());
    let (resolved, project_schema_version) =
        resolve_wsl_context_from_io(&io, context, &session).await?;
    let environment = wsl_environment_context(&resolved, session.clone(), workspace.clone());
    let targets = resolve_wsl_targets(
        &session,
        &workspace,
        &[
            resolved.skill_root.native_path.clone(),
            resolved.lock.native_path.clone(),
        ],
        None,
    )
    .await?;
    let eve_targets = match resolved.project.as_ref() {
        Some(project) => {
            let snapshot = inspect_eve_project(&workspace, &project.native_path).await?;
            snapshot.install_targets(&project.native_path)
        }
        None => Vec::new(),
    };
    build_base(
        resolved,
        environment,
        registry,
        project_schema_version,
        targets,
        eve_targets,
    )
}

async fn resolve_wsl_context_from_io<I>(
    io: &I,
    context: &SkillLocationRef,
    session: &WslSession,
) -> Result<(ResolvedContext, u32), AppError>
where
    I: AtomicDocumentIo + ?Sized,
{
    let projects = load_projects(
        io,
        &ResourceLocator {
            environment: context.environment.clone(),
            native_path: format!(
                "{}/.skill-deck/projects.json",
                session.home.trim_end_matches('/')
            ),
        },
        ProjectPathSemantics::Posix,
    )
    .await?;
    let resolved = ContextResolver::resolve_wsl_from_projects(
        context.clone(),
        session,
        projects.projects.clone(),
    )?;
    Ok((resolved, projects.schema_version))
}

fn build_base(
    resolved_context: ResolvedContext,
    environment_context: EnvironmentContext,
    registry: Arc<AgentRegistrySnapshot>,
    project_schema_version: u32,
    target_facts: Vec<crate::environment::planning::ResolvedTargetFact>,
    eve_targets: Vec<InstallTargetInfo>,
) -> Result<CapturedBase, AppError> {
    if target_facts.len() != 2 {
        return Err(AppError::StaleContext);
    }
    let storage_mapping_identity = stable_digest(&(&target_facts[0].key, &target_facts[1].key))?;
    let resolved_project_identity = match resolved_context.project.as_ref() {
        Some(project) => Some(PhysicalProjectIdentity {
            owner: resolved_context.context.environment.clone(),
            stable_id: stable_digest(&(&project.id, &target_facts[0].key))?,
        }),
        None => None,
    };
    let context_revision = context_snapshot_revision(&ContextRevisionInput {
        context: resolved_context.context.clone(),
        selected_project: resolved_context.project.clone(),
        owned_root_fields: ContextOwnedRootFields {
            schema_version: project_schema_version,
            storage_mapping_fields: BTreeMap::from([(
                "pathSemantics".to_string(),
                path_semantics(&resolved_context.context.environment).to_string(),
            )]),
        },
        resolved_project_identity: resolved_project_identity.clone(),
        canonical_root_identity: target_facts[0].key.physical_parent.clone(),
        lock_parent_identity: target_facts[1].key.physical_parent.clone(),
        storage_mapping_identity,
    })?;
    let revisions = RuntimeRevisions {
        registry: registry.revision.clone(),
        environment: environment_context.revision.clone(),
        context: context_revision,
    };
    let authority_revisions = RuntimeAuthorityRevisions {
        registry: registry.revision.clone(),
        environment: environment_context.revision.clone(),
        context: context_authority_revision(&resolved_context, project_schema_version)?,
    };
    let lock_schema = match resolved_context.context.scope {
        SkillLocation::Global => LockSchema::Global,
        SkillLocation::Project { .. } => LockSchema::Project,
    };
    Ok(CapturedBase {
        resolved_context,
        environment_context,
        registry,
        revisions,
        authority_revisions,
        lock_schema,
        eve_targets,
    })
}

fn context_authority_revision(
    resolved: &ResolvedContext,
    project_schema_version: u32,
) -> Result<String, AppError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct SelectedProject<'a> {
        id: &'a str,
        native_path: &'a str,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct AuthorityProjection<'a> {
        format_version: u32,
        context: &'a SkillLocationRef,
        selected_project: Option<SelectedProject<'a>>,
        project_schema_version: u32,
        path_semantics: &'static str,
        home: &'a str,
        canonical_root: &'a str,
        lock: &'a str,
    }

    let projection = AuthorityProjection {
        format_version: 1,
        context: &resolved.context,
        selected_project: resolved.project.as_ref().map(|project| SelectedProject {
            id: &project.id,
            native_path: &project.native_path,
        }),
        project_schema_version,
        path_semantics: path_semantics(&resolved.context.environment),
        home: &resolved.home.native_path,
        canonical_root: &resolved.skill_root.native_path,
        lock: &resolved.lock.native_path,
    };
    stable_digest(&projection)
}

async fn install_facts_from_base(
    base: CapturedBase,
    selection: Option<&std::collections::BTreeSet<String>>,
    libraries: &dyn crate::application::skill_libraries::SkillLibraryRepository,
    environments: &Arc<WslRuntime>,
) -> Result<ScopePlanningSnapshot, AppError> {
    let project_path = base
        .resolved_context
        .project
        .as_ref()
        .map(|project| project.native_path.as_str());
    let agent_runtime =
        AgentEnvironmentResolver::from_environment(base.environment_context.clone())
            .resolve_registry(&base.registry, project_path)
            .await?;
    let mut lock_document = load_current_lock(&base).await?;
    if let (LockSchema::Project, Some(names)) = (base.lock_schema, selection) {
        crate::application::project_lock_conversion::select_legacy_records(
            &mut lock_document,
            names,
        )?;
    }
    crate::application::project_lock_conversion::convert_project_lock(
        &mut lock_document,
        &base.resolved_context,
        &agent_runtime,
        &base.eve_targets,
        &crate::environment::planning::RuntimeTargetFactResolver::new(environments.clone()),
        libraries,
        environments,
    )
    .await?;
    Ok(ScopePlanningSnapshot {
        resolved_context: base.resolved_context,
        agent_runtime,
        revisions: base.revisions,
        lock_schema: base.lock_schema,
        lock_document,
        eve_targets: base.eve_targets,
    })
}

async fn load_current_lock(base: &CapturedBase) -> Result<LosslessLockDocument, AppError> {
    match &base.resolved_context.context.environment {
        EnvironmentRef::Native => {
            load_lock_document(
                &NativeAtomicDocumentIo,
                &base.resolved_context.lock,
                base.resolved_context.legacy_project_lock().as_ref(),
                base.lock_schema,
            )
            .await
        }
        EnvironmentRef::Wsl { .. } => {
            let workspace = base
                .environment_context
                .wsl_workspace
                .clone()
                .ok_or(AppError::StaleEnvironment)?;
            load_lock_document(
                &WslAtomicDocumentIo::new(workspace),
                &base.resolved_context.lock,
                base.resolved_context.legacy_project_lock().as_ref(),
                base.lock_schema,
            )
            .await
        }
    }
}

async fn load_projects<I>(
    io: &I,
    target: &ResourceLocator,
    semantics: ProjectPathSemantics,
) -> Result<ProjectsFile, AppError>
where
    I: AtomicDocumentIo + ?Sized,
{
    let current = ProjectsFile::new(Vec::new(), semantics);
    let Some(bytes) = io
        .observe(target, u64::from(environment_protocol::MAX_DOCUMENT_BYTES))
        .await?
        .bytes
    else {
        return Ok(current);
    };
    let parsed: ProjectsFile = serde_json::from_slice(&bytes)?;
    if parsed.schema_version > current.schema_version {
        return Err(AppError::ConfigurationCorrupted {
            message: format!(
                "projects schema version {} is newer than {}",
                parsed.schema_version, current.schema_version
            ),
        });
    }
    Ok(parsed)
}

fn native_environment_context(
    resolved: &ResolvedContext,
    native: &NativeRuntimeSnapshot,
) -> EnvironmentContext {
    let revision = environment_revision(
        "native",
        &(
            &resolved.home.native_path,
            native.config_home.to_string_lossy(),
            &native.environment_variables,
        ),
    );
    EnvironmentContext {
        environment: EnvironmentRef::Native,
        home: resolved.home.native_path.clone(),
        config_home: native.config_home.to_string_lossy().into_owned(),
        environment_variables: native.environment_variables.clone(),
        availability: EnvironmentStatus::Available,
        revision,
        wsl_workspace: None,
    }
}

fn wsl_environment_context(
    resolved: &ResolvedContext,
    session: WslSession,
    workspace: crate::environment::wsl::WslWorkspace,
) -> EnvironmentContext {
    let revision = environment_revision("wsl", &(session.runtime_generation, &session));
    EnvironmentContext {
        environment: resolved.context.environment.clone(),
        home: session.home.clone(),
        config_home: session.config_home.clone(),
        environment_variables: session.environment.clone(),
        availability: EnvironmentStatus::Available,
        revision,
        wsl_workspace: Some(workspace),
    }
}

fn environment_revision(value_kind: &str, value: &impl Serialize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value_kind.as_bytes());
    hasher.update(
        serde_json::to_vec(value)
            .expect("environment revision inputs must serialize deterministically"),
    );
    format!("{:x}", hasher.finalize())
}

fn path_semantics(environment: &EnvironmentRef) -> &'static str {
    match environment {
        EnvironmentRef::Native if cfg!(windows) => "native-windows-v1",
        EnvironmentRef::Native => "native-unix-v1",
        EnvironmentRef::Wsl { .. } => "wsl-posix-v1",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::{Arc, Mutex};

    use tempfile::tempdir;

    use super::*;
    use crate::application::mutation::coordinator::RuntimeRevisionSource;
    use crate::application::planning_facts::ScopePlanningSnapshotSource;
    use crate::core::agent_definition::{
        AgentAdapter, AgentDefinition, AgentId, AgentSource, DetectionSpec, PathSpec,
        ScopeDefinition,
    };
    use crate::core::agent_registry::AgentRegistrySnapshot;
    use crate::environment::types::{EnvironmentRef, SkillLocation, SkillLocationRef};
    use crate::environment::wsl::{WslRuntime, WslSession};
    use crate::storage::atomic_document::{
        AtomicDocumentIo, DocumentCommitReceipt, DocumentSnapshot, DocumentWriteFailure, IoFuture,
    };

    struct StaticRegistry(Arc<AgentRegistrySnapshot>);

    impl AgentRegistrySnapshotSource for StaticRegistry {
        fn snapshot(&self) -> Arc<AgentRegistrySnapshot> {
            Arc::clone(&self.0)
        }
    }

    struct RecordingDocumentIo {
        bytes: Vec<u8>,
        reads: Mutex<Vec<String>>,
    }

    impl AtomicDocumentIo for RecordingDocumentIo {
        fn observe<'a>(
            &'a self,
            target: &'a crate::environment::types::ResourceLocator,
            _max_bytes: u64,
        ) -> IoFuture<'a, Result<DocumentSnapshot, AppError>> {
            Box::pin(async move {
                self.reads.lock().unwrap().push(target.native_path.clone());
                Ok(DocumentSnapshot {
                    bytes: Some(self.bytes.clone()),
                    generation: None,
                })
            })
        }

        fn replace<'a>(
            &'a self,
            _target: &'a crate::environment::types::ResourceLocator,
            _expected: DocumentSnapshot,
            _bytes: Vec<u8>,
        ) -> IoFuture<'a, Result<DocumentCommitReceipt, DocumentWriteFailure>> {
            Box::pin(async { panic!("context capture is read-only") })
        }

        fn remove<'a>(
            &'a self,
            _target: &'a crate::environment::types::ResourceLocator,
            _expected: DocumentSnapshot,
        ) -> IoFuture<'a, Result<(), DocumentWriteFailure>> {
            Box::pin(async { panic!("context capture is read-only") })
        }
    }

    fn registry_snapshot() -> AgentRegistrySnapshot {
        let id = AgentId::parse("demo-agent").unwrap();
        AgentRegistrySnapshot {
            revision: "registry-1".to_string(),
            active_definitions: BTreeMap::from([(
                id.clone(),
                AgentDefinition {
                    id,
                    display_name: "Demo Agent".to_string(),
                    source: AgentSource::Builtin,
                    aliases: Vec::new(),
                    global: ScopeDefinition {
                        enabled: true,
                        reads_standard: true,
                        private_path: None,
                    },
                    project: ScopeDefinition {
                        enabled: true,
                        reads_standard: true,
                        private_path: None,
                    },
                    detection: DetectionSpec::AnyPathExists {
                        paths: vec![PathSpec::home(".demo-agent")],
                    },
                    legacy_paths: Vec::new(),
                    adapter: AgentAdapter::Standard,
                },
            )]),
        }
    }

    fn projects_json(selected_path: &str, unrelated_path: &str) -> String {
        serde_json::json!({
            "schemaVersion": 1,
            "projects": [
                {
                    "id": "selected",
                    "nativePath": selected_path,
                    "displayName": "Selected",
                    "order": 0,
                    "suppressCrossStorageWarning": false
                },
                {
                    "id": "unrelated",
                    "nativePath": unrelated_path,
                    "displayName": "Unrelated",
                    "order": 1,
                    "suppressCrossStorageWarning": false
                }
            ]
        })
        .to_string()
    }

    #[tokio::test]
    async fn native_planning_and_execute_revisions_share_one_scoped_fact_model() {
        let temp = tempdir().unwrap();
        let home = temp.path().join("home");
        let selected = temp.path().join("selected");
        let changed = temp.path().join("changed");
        let unrelated = temp.path().join("unrelated");
        let projects_path = temp.path().join("state/projects.json");
        let global_lock_path = temp.path().join("state/global-lock.json");
        for path in [&home, &selected, &changed, &unrelated] {
            fs::create_dir_all(path).unwrap();
        }
        fs::create_dir_all(projects_path.parent().unwrap()).unwrap();
        fs::write(
            &projects_path,
            projects_json(&selected.to_string_lossy(), &unrelated.to_string_lossy()),
        )
        .unwrap();
        // 独立 CLI 固定向量，验证转换结果而非重复实现哈希算法。
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../crates/environment-engine/tests/fixtures/cli-content-hashes.json"
        ))
        .unwrap();
        let vector = &fixture["vectors"][0];
        let installed = selected.join(".agents/skills/demo");
        fs::create_dir_all(&installed).unwrap();
        for (path, contents) in vector["files"].as_object().unwrap() {
            fs::write(installed.join(path), contents.as_str().unwrap()).unwrap();
        }
        let original = serde_json::to_vec(&serde_json::json!({"version":1,"skills":{
            "demo":{"source":"owner/repo","sourceType":"git","computedHash":vector["expected"],"unknown":"kept"},
            "missing":{"source":"owner/other","sourceType":"git","computedHash":vector["expected"]}
        }})).unwrap();
        fs::write(selected.join("skills-lock.json"), &original).unwrap();

        let registry = Arc::new(StaticRegistry(Arc::new(registry_snapshot())));
        let source = RuntimePlanningFactSource::with_native_snapshot(
            registry,
            Arc::new(WslRuntime::default()),
            NativeRuntimeSnapshot {
                home: home.clone(),
                config_home: temp.path().join("config"),
                projects_path: projects_path.clone(),
                global_lock_path,
                environment_variables: BTreeMap::new(),
            },
            crate::native_workflow_integration_support::update_library_repository(temp.path()),
        );
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Project {
                project_id: "selected".to_string(),
            },
        };

        let facts = ScopePlanningSnapshotSource::snapshot(&source, &context)
            .await
            .unwrap();
        let execute_revisions = RuntimeRevisionSource::current(&source, &context)
            .await
            .unwrap();

        assert_eq!(facts.revisions, execute_revisions);
        assert_eq!(facts.lock_document.version().unwrap(), 2);
        assert_eq!(
            facts.lock_document.entry_snapshot("demo").value().unwrap()["computedHash"],
            vector["expectedPortable"]
        );
        assert_eq!(
            facts
                .lock_document
                .entry_snapshot("missing")
                .value()
                .unwrap()["computedHash"],
            ""
        );
        assert_eq!(
            fs::read(selected.join("skills-lock.json")).unwrap(),
            original
        );
        // 转换完成后编辑其他未操作目录，不影响已验证的安装记录。
        fs::write(installed.join("SKILL.md"), b"local edit after conversion").unwrap();
        let mut expected = crate::storage::lock_plan::LockExpectedState::capture(
            &facts.lock_document,
            ["missing", "demo"],
            std::iter::empty::<&str>(),
        );
        let mutation = |name: &str, expected| crate::storage::lock_plan::PreparedLockMutation {
            target: facts.resolved_context.lock.clone(),
            legacy_target: None,
            schema: LockSchema::Project,
            entry: crate::storage::lock_plan::LockEntryMutation::Remove { key: name.into() },
            root_replacements: Default::default(),
            expected,
        };
        let committer = crate::runtime::plan_runner::RuntimeLockCommitter::new();
        use crate::application::mutation::coordinator::PreparedLockCommitter;
        let receipt = committer
            .commit(&mutation("missing", expected.clone()))
            .await
            .unwrap();
        expected.advance(&receipt);
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(selected.join("skills-lock.json")).unwrap()).unwrap();
        assert_eq!(saved["version"], 2);
        assert_eq!(
            saved["skills"]["demo"]["computedHash"],
            vector["expectedPortable"]
        );
        assert_eq!(saved["skills"]["demo"]["unknown"], "kept");
        assert!(saved["skills"].get("missing").is_none());
        committer.commit(&mutation("demo", expected)).await.unwrap();
        assert_eq!(facts.agent_runtime.registry_revision, "registry-1");
        assert_eq!(
            facts.resolved_context.skill_root.native_path,
            selected.join(".agents").join("skills").to_string_lossy()
        );
        assert_eq!(
            facts
                .lock_document
                .entry_snapshot("demo")
                .value()
                .and_then(|entry| entry.get("unknown"))
                .and_then(serde_json::Value::as_str),
            Some("kept")
        );

        fs::write(
            &projects_path,
            projects_json(
                &selected.to_string_lossy(),
                &temp.path().join("unrelated-renamed").to_string_lossy(),
            ),
        )
        .unwrap();
        let after_unrelated_change = RuntimeRevisionSource::current(&source, &context)
            .await
            .unwrap();
        assert_eq!(execute_revisions, after_unrelated_change);

        fs::write(
            &projects_path,
            projects_json(&changed.to_string_lossy(), &unrelated.to_string_lossy()),
        )
        .unwrap();
        let after_selected_change = RuntimeRevisionSource::current(&source, &context)
            .await
            .unwrap();
        assert_ne!(execute_revisions.context, after_selected_change.context);
    }

    #[tokio::test]
    async fn copy_source_reports_corrupted_and_future_project_locks() {
        let temp = tempdir().unwrap();
        let home = temp.path().join("home");
        let selected = temp.path().join("selected");
        let unrelated = temp.path().join("unrelated");
        let projects_path = temp.path().join("state/projects.json");
        let global_lock_path = temp.path().join("state/global-lock.json");
        for path in [&home, &selected, &unrelated] {
            fs::create_dir_all(path).unwrap();
        }
        fs::create_dir_all(projects_path.parent().unwrap()).unwrap();
        fs::write(
            &projects_path,
            projects_json(&selected.to_string_lossy(), &unrelated.to_string_lossy()),
        )
        .unwrap();
        fs::write(selected.join("skills-lock.json"), b"{not-json").unwrap();

        let source = RuntimePlanningFactSource::with_native_snapshot(
            Arc::new(StaticRegistry(Arc::new(registry_snapshot()))),
            Arc::new(WslRuntime::default()),
            NativeRuntimeSnapshot {
                home,
                config_home: temp.path().join("config"),
                projects_path,
                global_lock_path,
                environment_variables: BTreeMap::new(),
            },
            crate::native_workflow_integration_support::update_library_repository(temp.path()),
        );
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Project {
                project_id: "selected".to_string(),
            },
        };

        assert!(matches!(
            ScopePlanningSnapshotSource::snapshot(&source, &context).await,
            Err(AppError::Json { .. })
        ));

        assert!(matches!(
            source.copy_source_snapshot(&context).await,
            Err(AppError::Json { .. })
        ));
        fs::write(
            selected.join("skills-lock.json"),
            br#"{"version":3,"skills":{}}"#,
        )
        .unwrap();
        assert!(matches!(
            source.copy_source_snapshot(&context).await,
            Err(AppError::ConfigurationCorrupted { .. })
        ));
        fs::remove_file(selected.join("skills-lock.json")).unwrap();
        fs::create_dir_all(selected.join(".agents")).unwrap();
        fs::write(
            selected.join(".agents/.skill-lock.json"),
            br#"{"version":4,"skills":{}}"#,
        )
        .unwrap();
        assert!(matches!(
            source.copy_source_snapshot(&context).await,
            Err(AppError::ConfigurationCorrupted { .. })
        ));
        assert!(matches!(
            ScopePlanningSnapshotSource::snapshot(&source, &context).await,
            Err(AppError::ConfigurationCorrupted { .. })
        ));
        assert!(!selected.join("skills-lock.json").exists());
    }

    #[tokio::test]
    async fn wsl_context_reads_projects_through_typed_document_io() {
        let io = RecordingDocumentIo {
            bytes: projects_json("/work/app", "/work/other").into_bytes(),
            reads: Mutex::new(Vec::new()),
        };
        let context = SkillLocationRef {
            environment: EnvironmentRef::Wsl {
                distro_name: "Ubuntu".to_string(),
            },
            scope: SkillLocation::Project {
                project_id: "selected".to_string(),
            },
        };
        let session = WslSession {
            distro_name: "Ubuntu".to_string(),
            user: "alice".to_string(),
            uid: 1000,
            home: "/home/alice".to_string(),
            xdg_state_home: None,
            config_home: "/home/alice/.config".to_string(),
            environment: BTreeMap::new(),
            runtime_generation: 0,
        };

        let (resolved, schema_version) = resolve_wsl_context_from_io(&io, &context, &session)
            .await
            .unwrap();

        assert_eq!(schema_version, 1);
        assert_eq!(resolved.skill_root.native_path, "/work/app/.agents/skills");
        assert_eq!(
            *io.reads.lock().unwrap(),
            vec!["/home/alice/.skill-deck/projects.json"]
        );
        let runtime = WslRuntime::default();
        let workspace = runtime.workspace(&session.distro_name).unwrap();

        let first = wsl_environment_context(
            &resolved,
            WslSession {
                runtime_generation: 1,
                ..session.clone()
            },
            workspace.clone(),
        );
        let second = wsl_environment_context(
            &resolved,
            WslSession {
                runtime_generation: 2,
                ..session
            },
            workspace,
        );
        assert_ne!(first.revision, second.revision);
    }
}
