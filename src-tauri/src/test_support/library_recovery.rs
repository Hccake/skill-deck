use super::*;
use crate::application::mutation::executor::MutationFuture;
use crate::application::skill_libraries::SkillLibraryRepository;
use crate::core::projects::{ProjectMigrationRegistry, ProjectMigrationState};
use crate::runtime::skill_libraries::RuntimeSkillLibraryRepository;

/// 模拟链接已经生效，但保存同步记录前应用文档的修订发生了变化。
struct InterruptCheckpoint {
    executor: RuntimePlanExecutor,
    document: PathBuf,
}

impl MutationPlanExecutor for InterruptCheckpoint {
    fn execute<'a>(
        &'a self,
        plan: MutationPlan,
        cancellation: CancellationSignal,
    ) -> MutationFuture<'a, Vec<MutationUnitResult>> {
        Box::pin(async move {
            let results = self.executor.execute(plan, cancellation).await;
            let mut bytes = fs::read(&self.document).unwrap();
            bytes.push(b'\n');
            fs::write(&self.document, bytes).unwrap();
            results
        })
    }
}

#[tokio::test]
async fn native_resume_after_checkpoint_conflict_keeps_published_link() -> Result<(), AppError> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let project_path = root.join("project");
    let home = root.join("home");
    let config_home = root.join("config");
    let projects_path = root.join("projects.json");
    fs::create_dir_all(project_path.join(".agents/skills"))?;
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&config_home)?;
    write_json(
        &projects_path,
        &json!({
            "schemaVersion": 1, "projects": [project("example", &project_path, "Example")]
        }),
    )?;
    let runtime = Arc::new(WslRuntime::default());
    let open = || {
        Arc::new(RuntimeSkillLibraryRepository::new(
            root.join("storage"),
            runtime.clone(),
            Arc::new(ProjectMigrationRegistry::new(
                ProjectMigrationState::NotNeeded,
            )),
        ))
    };
    let context = project_context("example");
    let repository = open();
    let id = LibraryId::parse("lib");
    let member = root.join("storage/libraries/lib/skills/demo");
    create_payload(&member, "original")?;
    repository
        .save(
            &EnvironmentRef::Native,
            &LibraryCatalog {
                schema_version: LIBRARY_SCHEMA_VERSION,
                libraries: vec![test_library_record(id.clone(), "Library", "original")],
                extra: Default::default(),
            },
        )
        .await?;
    let facts = RuntimePlanningFactSource::with_native_snapshot(
        Arc::new(StaticRegistry(Arc::new(test_registry()))),
        runtime.clone(),
        NativeRuntimeSnapshot {
            home,
            config_home,
            projects_path,
            global_lock_path: root.join("global-lock.json"),
            environment_variables: BTreeMap::new(),
        },
        repository.clone(),
    );
    let targets = RuntimeTargetFactResolver::new(runtime.clone());
    let execution = RuntimeExecutionDependencies::new(runtime.clone(), root.join("recovery"))?;
    let observed = repository.load_application(&context).await?;
    let module = LibraryApplicationModule::new(
        repository,
        facts.clone(),
        targets.clone(),
        InterruptCheckpoint {
            executor: executor(&execution, &runtime, &facts),
            document: PathBuf::from(observed.target.native_path),
        },
    );
    let draft = LibraryApplicationDraft {
        context: context.clone(),
        ordered_library_ids: vec![id],
        selected_agent_ids: vec![],
    };
    let preview = module.preview(draft.clone()).await?;
    let result = module
        .apply(
            ApplyLibraryApplicationRequest {
                draft,
                expected_token: preview.token,
            },
            CancellationSignal::default(),
        )
        .await;
    assert!(matches!(result, Err(AppError::StaleTarget)), "{result:?}");
    drop(module);
    let published = project_path.join(".agents/skills/demo");
    assert_resolves_to(&published, &member)?;
    let before = fs::symlink_metadata(&published)?;
    let repository = open();
    assert!(repository
        .load_application(&context)
        .await?
        .pending
        .is_some());
    let resumed = LibraryApplicationModule::new(
        repository.clone(),
        facts.clone(),
        targets,
        executor(&execution, &runtime, &facts),
    );
    resumed
        .retry_pending(context.clone(), CancellationSignal::default())
        .await?;
    let completed = open().load_application(&context).await?;
    assert!(completed.pending.is_none());
    assert_eq!(completed.checkpoint.members[0].member_name, "demo");
    assert_resolves_to(&published, &member)?;
    let after = fs::symlink_metadata(&published)?;
    assert_eq!(before.modified()?, after.modified()?);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(before.ino(), after.ino());
    }
    Ok(())
}
