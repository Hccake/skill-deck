use super::*;
use crate::core::projects::{ProjectMigrationRegistry, ProjectMigrationState};
use crate::environment::native::content_manifest::read_directory;
use crate::environment::planning::RuntimeTargetFactResolver;
use crate::environment::wsl::WslRuntime;
use crate::runtime::skill_libraries::RuntimeSkillLibraryRepository;
use std::fs;
use std::path::PathBuf;

struct NativeMember {
    _temp: tempfile::TempDir,
    repository: Arc<RuntimeSkillLibraryRepository>,
    module: SkillLibraryModule,
    manager: PayloadSessionManager,
    targets: RuntimeTargetFactResolver,
    request: PreviewAddLibrarySkillsRequest,
    path: PathBuf,
}

impl NativeMember {
    async fn added() -> Result<Self, AppError> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("storage");
        let wsl = Arc::new(WslRuntime::new_with_support(false, false));
        let targets = RuntimeTargetFactResolver::new(wsl.clone());
        let repository = Arc::new(RuntimeSkillLibraryRepository::new(
            root.clone(),
            wsl,
            Arc::new(ProjectMigrationRegistry::new(
                ProjectMigrationState::NotNeeded,
            )),
        ));
        let module = SkillLibraryModule::new(repository.clone());
        let env = EnvironmentRef::Native;
        let id = module.create(env.clone(), "Tools".into()).await?.libraries[0]
            .id
            .clone();
        let manager = payload_manager();
        let discovery = manager
            .discover(env.clone(), "https://example.com/repo.git")
            .await?;
        let source = temp.path().join("demo");
        fs::create_dir_all(source.join("assets/empty"))?;
        let script = source.join("run.sh");
        fs::write(&script, "#!/bin/sh\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        }
        let path = root
            .join("libraries")
            .join(id.as_str())
            .join("skills")
            .join("demo");
        let request = PreviewAddLibrarySkillsRequest {
            environment: env,
            library_id: id,
            discovery_session: discovery.clone(),
            skills: vec![acquired_item(&manager, &discovery, temp.path(), "demo").await],
        };
        let member = Self {
            _temp: temp,
            repository,
            module,
            manager,
            targets,
            request,
            path,
        };
        member.add().await?;
        let catalog = member.repository.load(&EnvironmentRef::Native).await?;
        let recorded = &catalog.libraries[0].skills[0].content_manifest_hash;
        assert_eq!(recorded, read_directory(&member.path)?.hash().as_str());
        assert_ne!(recorded, &member.request.skills[0].payload.manifest_hash);
        Ok(member)
    }

    async fn preview(&self) -> Result<LibraryAddPreview, AppError> {
        self.module
            .preview_add_skills(
                &self.manager,
                &self.targets,
                self.request.clone(),
                membership_preview(&self.request.environment, &self.request.library_id),
            )
            .await
    }

    async fn add(&self) -> Result<(), AppError> {
        let preview = self.preview().await?;
        let response = self
            .module
            .execute_add_skills(
                &self.manager,
                &self.targets,
                ExecuteAddLibrarySkillsRequest {
                    request: self.request.clone(),
                    expected_token: preview.token,
                    membership: preview.membership,
                    acknowledge_redirect: false,
                },
            )
            .await?;
        assert_eq!(response.results[0].status, LibraryAddSkillStatus::Succeeded);
        Ok(())
    }

    async fn retire(&self) -> Result<PurgeRetiredLibraryMemberRequest, AppError> {
        let request = RemoveLibrarySkillRequest {
            environment: EnvironmentRef::Native,
            library_id: self.request.library_id.clone(),
            skill_name: "demo".into(),
        };
        let membership = membership_preview(&request.environment, &request.library_id);
        let (retirement, _) = self
            .module
            .prepare_retire_skill_with_catalog(&self.targets, request.clone(), membership.clone())
            .await?;
        let preview = retirement.bind(membership)?;
        self.module
            .retire_skill(
                &self.targets,
                ExecuteRetireLibrarySkillRequest {
                    request,
                    expected_token: preview.token,
                    membership: preview.membership,
                },
            )
            .await?;
        let catalog = self.repository.load(&EnvironmentRef::Native).await?;
        Ok(PurgeRetiredLibraryMemberRequest {
            environment: EnvironmentRef::Native,
            library_id: self.request.library_id.clone(),
            skill_name: "demo".into(),
            retirement_id: catalog.libraries[0].retired_skills[0].retirement_id.clone(),
        })
    }

    async fn assert_protected(
        &self,
        purge: &PurgeRetiredLibraryMemberRequest,
    ) -> Result<(), AppError> {
        let before = read_directory(&self.path)?;
        assert!(self.preview().await.is_err());
        assert!(matches!(
            self.repository.purge_retired(purge.clone()).await,
            Err(AppError::StaleTarget)
        ));
        assert_eq!(before, read_directory(&self.path)?);
        let catalog = self.repository.load(&EnvironmentRef::Native).await?;
        assert_eq!(
            catalog.libraries[0].retired_skills[0].retirement_id,
            purge.retirement_id
        );
        Ok(())
    }
}

#[tokio::test]
async fn native_added_member_can_be_reactivated() -> Result<(), AppError> {
    let member = NativeMember::added().await?;
    let purge = member.retire().await?;
    let before = read_directory(&member.path)?;
    member.add().await?;
    assert!(matches!(
        member.repository.purge_retired(purge).await,
        Err(AppError::PathNotFound { .. })
    ));
    assert_eq!(before, read_directory(&member.path)?);
    assert!(member
        .repository
        .load(&EnvironmentRef::Native)
        .await?
        .libraries[0]
        .retired_skills
        .is_empty());
    Ok(())
}

#[tokio::test]
async fn native_added_member_can_be_purged() -> Result<(), AppError> {
    let member = NativeMember::added().await?;
    member
        .repository
        .purge_retired(member.retire().await?)
        .await?;
    assert!(!member.path.exists());
    Ok(())
}

#[tokio::test]
async fn native_retired_member_rejects_external_edits() -> Result<(), AppError> {
    let member = NativeMember::added().await?;
    let purge = member.retire().await?;
    let extra = member.path.join("metadata.json");
    fs::write(&extra, "{}")?;
    member.assert_protected(&purge).await?;
    fs::remove_file(extra)?;
    let script = member.path.join("run.sh");
    fs::write(&script, "changed")?;
    member.assert_protected(&purge).await?;
    fs::remove_file(&script)?;
    member.assert_protected(&purge).await?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("SKILL.md", &script)?;
        member.assert_protected(&purge).await?;
    }
    Ok(())
}

#[tokio::test]
async fn native_legacy_payload_digest_cannot_authorize_cleanup_or_reactivation(
) -> Result<(), AppError> {
    let member = NativeMember::added().await?;
    // 637a392 通过实际添加流程写入的单文件快照根摘要。
    const LEGACY: &str = "7c46da9488c23310efac9c3ca7fee1b9c7a252b3b12b9877664c5e32bef971d6";
    fs::remove_dir_all(member.path.join("assets"))?;
    fs::remove_file(member.path.join("run.sh"))?;
    assert_eq!(build_skill_payload(&member.path)?.payload_root_hash, LEGACY);
    let env = EnvironmentRef::Native;
    let mut catalog = member.repository.load(&env).await?;
    let active = &mut catalog.libraries[0].skills[0];
    active.content_manifest_hash = LEGACY.into();
    active.updated_at = None;
    active
        .extra
        .insert("extension".into(), serde_json::json!(42));
    member.repository.save(&env, &catalog).await?;
    let detail = member
        .module
        .detail(env.clone(), member.request.library_id.clone())
        .await?;
    assert_eq!(detail.skills[0].content_hash, LEGACY);
    assert_eq!(detail.skills[0].updated_at, None);
    let purge = member.retire().await?;
    member.assert_protected(&purge).await?;
    let original = read_directory(&member.path)?;
    fs::write(member.path.join("metadata.json"), "user data")?;
    // 来源打包会忽略该文件，即使旧摘要完全相同也不足以证明目录未变。
    assert_eq!(build_skill_payload(&member.path)?.payload_root_hash, LEGACY);
    assert_ne!(read_directory(&member.path)?, original);
    member.assert_protected(&purge).await?;
    let catalog = member.repository.load(&env).await?;
    let retired = &catalog.libraries[0].retired_skills[0].member;
    assert_eq!(retired.content_manifest_hash, LEGACY);
    assert_eq!(retired.extra["extension"], 42);
    Ok(())
}
