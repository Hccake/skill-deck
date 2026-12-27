// list_skills command

use std::sync::Arc;

use crate::application::agents::{AgentCommandError, ManagedAgentRegistry};
use crate::application::installed_skill_resolver::InstalledSkillResolver;
use crate::application::skill_read::{
    build_skill_read_plan, discover_eve_skill_targets, project_direct_skill_snapshot,
    ListSkillsResult,
};
use crate::core::local_lock::LocalSkillLockEntry;
use crate::core::lossless_lock::{LockSchema, LosslessLockDocument};
use crate::core::skill::InstalledSkill;
use crate::core::skill_lock::SkillLockEntry;
use crate::environment::context_resolver::{ContextResolver, ResolvedContext};
use crate::environment::lock_io::EnvironmentLockIo;
use crate::environment::native::inspection::NativeInspector;
use crate::environment::read_service::ReadService;
use crate::environment::types::{EnvironmentRef, SkillLocationRef};
use crate::environment::wsl::WslRuntime;
use crate::error::AppError;

fn agent_command_error(error: AgentCommandError) -> AppError {
    match error {
        AgentCommandError::Application { error } => error,
        error => AppError::Custom {
            message: format!("agent runtime unavailable: {error:?}"),
        },
    }
}

#[cfg(test)]
fn enrich_environment_skills_from_lock(
    skills: Vec<InstalledSkill>,
    bytes: Option<&[u8]>,
    schema: LockSchema,
) -> Result<Vec<InstalledSkill>, AppError> {
    enrich_environment_skills_from_lock_at(skills, bytes, schema, None)
}

#[cfg(test)]
fn enrich_environment_skills_from_lock_at(
    skills: Vec<InstalledSkill>,
    bytes: Option<&[u8]>,
    schema: LockSchema,
    project_root: Option<&str>,
) -> Result<Vec<InstalledSkill>, AppError> {
    let document = bytes
        .map(|bytes| LosslessLockDocument::parse_for_display(bytes, schema))
        .transpose()?;
    enrich_environment_skills_from_document(skills, document.as_ref(), schema, project_root)
}

fn enrich_environment_skills_from_document(
    mut skills: Vec<InstalledSkill>,
    document: Option<&LosslessLockDocument>,
    schema: LockSchema,
    project_root: Option<&str>,
) -> Result<Vec<InstalledSkill>, AppError> {
    for skill in &mut skills {
        skill.can_run_update = Some(false);
        skill.can_check_for_updates = Some(false);
        skill.can_check_automatically = Some(false);
        skill.update_reason = Some("local-source".to_string());
        skill.source_filter = Some(crate::core::source_filter::SourceFilterInfo::local());
    }
    let Some(document) = document else {
        return Ok(skills);
    };
    let entries = document.skills();

    for skill in &mut skills {
        let mut resolved = InstalledSkillResolver::resolve(&skill.name, document)?;
        if skill.maintenance_error.is_none()
            && InstalledSkillResolver::legacy_directory(&skill.name)
                .is_some_and(|old| std::path::Path::new(&skill.canonical_path).ends_with(old))
        {
            resolved = resolved.with_legacy_record(document);
        }
        let Some(value) = entries.get(&resolved.lock_key).cloned() else {
            continue;
        };
        let record_context = crate::core::InstallationRecordContext::from_document(
            schema,
            document,
            &resolved.lock_key,
            &value,
        );
        let enriched = match schema {
            LockSchema::Global => serde_json::from_value::<SkillLockEntry>(value)
                .map(|entry| skill.clone().with_lock_entry(Some(&entry), record_context)),
            LockSchema::Project => {
                serde_json::from_value::<LocalSkillLockEntry>(value).map(|mut entry| {
                    if entry.source_type == "local" {
                        if let Some(project_root) = project_root {
                            entry.source =
                                crate::core::portable_project_path::resolve_project_source(
                                    project_root,
                                    &entry.source,
                                );
                        }
                    }
                    skill
                        .clone()
                        .with_local_lock_entry(Some(&entry), record_context)
                })
            }
        };
        match enriched {
            Ok(enriched) => *skill = enriched,
            Err(_) => {
                skill.can_run_update = Some(false);
                skill.can_check_for_updates = Some(false);
                skill.can_check_automatically = Some(false);
                skill.update_reason = Some("missingSource".to_string());
                skill.source_filter =
                    Some(crate::core::source_filter::SourceFilterInfo::incomplete());
            }
        }
    }
    Ok(skills)
}

#[cfg(test)]
#[expect(
    clippy::items_after_test_module,
    reason = "lock enrichment tests stay adjacent to their private projection helper"
)]
mod environment_tests {
    use super::{
        enrich_environment_skills_from_lock, enrich_environment_skills_from_lock_at, LockSchema,
    };
    use crate::core::agent_definition::AgentId;
    use crate::core::skill::{InstalledSkill, InstalledSkillLocation};

    async fn read_global_fixture(bytes: &[u8]) -> super::ListSkillsResult {
        use super::*;
        use crate::environment::agent_environment::AgentRuntimeSnapshot;
        use crate::environment::planning::RuntimeTargetFactResolver;
        use crate::environment::types::{EnvironmentStatus, SkillLocation};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".agents").join("skills");
        for name in ["healthy", "broken"] {
            let directory = root.join(name);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Test\n---\nContent\n"),
            )
            .unwrap();
        }
        let lock = temp.path().join(".agents").join(".skill-lock.json");
        std::fs::write(&lock, bytes).unwrap();
        let resolved = ContextResolver::resolve_native_from(
            SkillLocationRef {
                environment: EnvironmentRef::Native,
                scope: SkillLocation::Global,
            },
            temp.path().into(),
            lock.clone(),
            Vec::new(),
        )
        .unwrap();
        let runtime = AgentRuntimeSnapshot {
            environment: EnvironmentRef::Native,
            registry_revision: "test".into(),
            environment_revision: "test".into(),
            availability: EnvironmentStatus::Available,
            project_path: None,
            agents: Default::default(),
        };
        let plan = build_skill_read_plan(&resolved, &runtime, &[]).unwrap();
        let inspector = Arc::new(NativeInspector::new(EnvironmentRef::Native));
        let snapshot = ReadService::new(vec![inspector.clone()])
            .execute(&plan.read_plan)
            .await
            .unwrap();
        let targets = RuntimeTargetFactResolver::new(Arc::new(WslRuntime::default()));
        let libraries = crate::runtime::skill_libraries::RuntimeSkillLibraryRepository::new(
            temp.path().join("libraries"),
            Arc::new(WslRuntime::default()),
            Arc::new(crate::core::projects::ProjectMigrationRegistry::new(
                crate::core::projects::ProjectMigrationState::NotNeeded,
            )),
        );
        let result = project_direct_skill_snapshot(
            &plan,
            snapshot,
            &runtime,
            &libraries,
            &targets,
            inspector.as_ref(),
        )
        .await
        .unwrap();
        let bytes_read = read_context_lock(&resolved, EnvironmentLockIo::Native)
            .await
            .unwrap();
        let result = enrich_from_lock_bytes(result, &resolved, bytes_read).unwrap();
        assert_eq!(
            std::fs::read(lock).unwrap(),
            bytes,
            "listing must not repair records on disk"
        );
        result
    }

    #[tokio::test]
    async fn list_preserves_skills_and_known_sources_with_a_damaged_global_record() {
        let result = read_global_fixture(br#"{"version":3,"skills":{
            "healthy":{"source":"owner/repo","sourceType":"github","sourceUrl":"https://github.com/owner/repo","skillFolderHash":"tree","installedAt":"then","updatedAt":"now"},
            "broken":null
        }}"#).await;
        assert_eq!(result.skills.len(), 2);
        let healthy = result
            .skills
            .iter()
            .find(|skill| skill.name == "healthy")
            .unwrap();
        assert_eq!(healthy.source.as_deref(), Some("owner/repo"));
        let broken = result
            .skills
            .iter()
            .find(|skill| skill.name == "broken")
            .unwrap();
        assert_eq!(
            broken.source_filter.as_ref().unwrap().kind,
            crate::core::source_filter::SourceFilterKind::Incomplete
        );
        assert!(!result.read_status.as_ref().unwrap().complete);
        assert!(result
            .skills
            .iter()
            .all(|skill| skill.can_run_update == Some(false) && skill.maintenance_error.is_some()));
    }

    #[tokio::test]
    async fn list_preserves_local_content_when_global_records_cannot_be_interpreted() {
        for bytes in [
            b"{broken".as_slice(),
            br#"{"skills":{}}"#,
            br#"{"version":0,"skills":{}}"#,
            br#"{"version":4,"skills":{}}"#,
            br#"{"version":3,"skills":[]}"#,
        ] {
            let result = read_global_fixture(bytes).await;
            assert_eq!(result.skills.len(), 2);
            assert!(!result.read_status.unwrap().complete);
            assert!(result.skills.iter().all(|skill| {
                skill.source.is_none()
                    && skill.source_filter.as_ref().unwrap().kind
                        == crate::core::source_filter::SourceFilterKind::Incomplete
                    && skill.can_run_update == Some(false)
                    && skill.maintenance_error.is_some()
            }));
        }
    }

    fn installed_skill(
        name: &str,
        description: &str,
        canonical_path: &str,
        scope: InstalledSkillLocation,
        agents: Vec<AgentId>,
    ) -> InstalledSkill {
        InstalledSkill {
            dependency: None,
            name: name.to_string(),
            description: description.to_string(),
            path: canonical_path.to_string(),
            canonical_path: canonical_path.to_string(),
            scope,
            associated_agents: agents.clone(),
            library_versions: None,
            maintenance_error: None,
            comparison_fingerprint: None,
            default_available_agent_count: Some(agents.len() as u32),
            private_adapted_agent_count: Some(0),
            duplicate_copy_count: Some(0),
            default_available_agents: Some(agents.clone()),
            private_adapted_agents: Some(Vec::new()),
            duplicate_copy_agents: Some(Vec::new()),
            private_only_agents: Some(Vec::new()),
            private_copy_agents: Some(Vec::new()),
            agents,
            source: None,
            source_type: None,
            source_filter: None,
            source_url: None,
            installed_at: None,
            updated_at: None,
            has_update: None,
            can_run_update: None,
            can_check_for_updates: None,
            can_check_automatically: None,
            update_reason: None,
            plugin_name: None,
            git_ref: None,
            ref_kind: None,
            skill_path: None,
        }
    }

    #[test]
    fn project_v1_listing_matches_verified_check_without_loading_the_payload() {
        use crate::application::collection_records::{
            CollectionRecordReader, LockCollectionRecordReader,
        };
        use crate::core::lossless_lock::LosslessLockDocument;
        use crate::environment::types::EnvironmentRef;
        let old = serde_json::json!({"version":1,"skills":{"demo":{
            "source":"owner/repo","sourceType":"git","sourceUrl":"https://example.com/demo.git",
            "skillPath":"demo/SKILL.md","computedHash":"a".repeat(64)
        }}});
        let raw = serde_json::to_vec(&old).unwrap();
        let listed = enrich_environment_skills_from_lock(
            vec![installed_skill(
                "demo",
                "Demo",
                "demo",
                InstalledSkillLocation::Project,
                vec![],
            )],
            Some(&raw),
            LockSchema::Project,
        )
        .unwrap()
        .remove(0);
        assert_eq!(listed.source.as_deref(), Some("owner/repo"));
        assert_eq!(listed.can_check_for_updates, Some(true));
        let mut changed = old.clone();
        changed["skills"]["demo"]["computedHash"] = serde_json::json!("c".repeat(64));
        let refreshed = enrich_environment_skills_from_lock(
            vec![listed.clone()],
            Some(&serde_json::to_vec(&changed).unwrap()),
            LockSchema::Project,
        )
        .unwrap();
        assert_ne!(
            listed.comparison_fingerprint,
            refreshed[0].comparison_fingerprint
        );
        for hash in ["b".repeat(64), String::new()] {
            let mut lock = LosslessLockDocument::parse(&raw).unwrap();
            lock.convert_project_hashes([("demo".into(), hash.clone())].into())
                .unwrap();
            let records = LockCollectionRecordReader::new(
                &EnvironmentRef::Native,
                LockSchema::Project,
                &lock,
                None,
            )
            .load_snapshot(["demo".into()].into())
            .unwrap();
            let verified = records.records[0].projection.metadata().unwrap();
            assert_eq!(
                listed.comparison_fingerprint,
                Some(verified.comparison_fingerprint("demo"))
            );
            assert_eq!(verified.comparison_baseline().is_some(), !hash.is_empty());
        }
    }

    #[test]
    fn converts_environment_snapshot_to_project_skill_without_inventing_metadata() {
        let skill = installed_skill(
            "toolkit",
            "",
            "/work/app/.agents/skills/toolkit",
            InstalledSkillLocation::Project,
            Vec::new(),
        );

        assert_eq!(skill.name, "toolkit");
        assert_eq!(skill.scope, InstalledSkillLocation::Project);
        assert!(skill.agents.is_empty());
        assert_eq!(skill.source, None);
    }

    #[test]
    fn downloaded_lock_records_are_projected_without_credentials_or_update_permission() {
        for (kind, version, scope) in [
            (LockSchema::Global, 3, InstalledSkillLocation::Global),
            (LockSchema::Project, 2, InstalledSkillLocation::Project),
        ] {
            let skill = installed_skill(
                "toolkit",
                "downloaded content",
                "fixture/skills/toolkit",
                scope,
                Vec::new(),
            );
            let address =
                "https://user:secret@downloads.example/tool.zip?token=query-private-value";
            let lock = serde_json::to_vec(&serde_json::json!({"version":version,"skills":{"toolkit":{
                "source":address,"sourceType":"download","sourceUrl":address,"skillPath":"toolkit/SKILL.md",
                "computedHash":"content","skillFolderHash":"content","installedAt":"time","updatedAt":"time"
            }}})).unwrap();
            let result =
                enrich_environment_skills_from_lock(vec![skill], Some(&lock), kind).unwrap();
            assert_eq!(result[0].source.as_deref(), Some("downloads.example"));
            assert_eq!(result[0].source_type.as_deref(), Some("download"));
            assert!(result[0].source_url.is_none());
            assert_eq!(result[0].can_run_update, Some(false));
            let exposed = serde_json::to_string(&result).unwrap();
            for secret in ["user:", "secret", "token=", "query-private-value"] {
                assert!(!exposed.contains(secret));
            }
        }
    }

    #[test]
    fn preserves_environment_presence_summary_and_global_lock_metadata() {
        let skill = installed_skill(
            "toolkit",
            "Shared toolkit",
            "/home/alice/.agents/skills/toolkit",
            InstalledSkillLocation::Global,
            vec![AgentId::parse("codex").unwrap()],
        );
        let lock = br#"{
          "version": 3,
          "futureRoot": true,
          "skills": {
            "toolkit": {
              "source": "owner/repo",
              "sourceType": "github",
              "sourceUrl": "https://github.com/owner/repo",
              "skillPath": "skills/toolkit/SKILL.md",
              "skillFolderHash": "abc",
              "installedAt": "2026-07-01T00:00:00Z",
              "updatedAt": "2026-07-02T00:00:00Z",
              "futureEntry": 42
            }
          }
        }"#;

        let skill =
            enrich_environment_skills_from_lock(vec![skill], Some(lock), LockSchema::Global)
                .unwrap()
                .pop()
                .expect("enriched skill");

        assert_eq!(skill.description, "Shared toolkit");
        assert_eq!(
            skill.associated_agents,
            vec![AgentId::parse("codex").unwrap()]
        );
        assert_eq!(skill.source.as_deref(), Some("owner/repo"));
        assert_eq!(
            skill.source_url.as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(skill.installed_at.as_deref(), Some("2026-07-01T00:00:00Z"));
        assert_eq!(skill.can_run_update, Some(true));
        assert_eq!(skill.skill_path.as_deref(), Some("skills/toolkit/SKILL.md"));
        assert_eq!(skill.agents, vec![AgentId::parse("codex").unwrap()]);
    }

    #[test]
    fn legacy_global_records_keep_their_source_in_the_skill_list() {
        for version in [1, 2] {
            let skill = installed_skill(
                "toolkit",
                "Toolkit",
                "fixture/skills/toolkit",
                InstalledSkillLocation::Global,
                Vec::new(),
            );
            let lock = serde_json::to_vec(&serde_json::json!({"version":version,"skills":{"toolkit":{
                "source":"owner/repo","sourceType":"github","sourceUrl":"https://github.com/owner/repo",
                "contentHash":"obsolete","skillFolderHash":42,"installedAt":"2026-01-01","updatedAt":"2026-02-01"
            }}})).unwrap();
            let result =
                enrich_environment_skills_from_lock(vec![skill], Some(&lock), LockSchema::Global)
                    .unwrap();
            assert_eq!(result[0].source.as_deref(), Some("owner/repo"));
            assert_eq!(result[0].source_type.as_deref(), Some("github"));
            assert_eq!(result[0].installed_at.as_deref(), Some("2026-01-01"));
        }
    }

    #[test]
    fn dependency_records_expose_the_package_and_declarer_without_a_git_update() {
        let skill = installed_skill(
            "toolkit",
            "Toolkit",
            "/work/app/.agents/skills/toolkit",
            InstalledSkillLocation::Project,
            Vec::new(),
        );
        let lock = br#"{"version":2,"skills":{"toolkit":{
            "source":"@example/tools","sourceType":"node_modules","computedHash":"content",
            "version":"2.0.0","via":".","skillPath":"skills/toolkit/SKILL.md"
        }}}"#;
        let skill =
            enrich_environment_skills_from_lock(vec![skill], Some(lock), LockSchema::Project)
                .unwrap()
                .pop()
                .unwrap();
        assert_eq!(skill.can_run_update, Some(false));
        assert_eq!(skill.can_check_for_updates, Some(false));
        assert_eq!(skill.source_url, None);
        let json = serde_json::to_value(skill).unwrap();
        assert_eq!(json["dependency"]["packageName"], "@example/tools");
        assert_eq!(json["dependency"]["recordedVersion"], "2.0.0");
        assert_eq!(json["dependency"]["declaredBy"], ".");
    }

    #[test]
    fn distinguishes_an_invalid_source_record_from_an_unregistered_skill() {
        let invalid_record = br#"{
          "version": 3,
          "skills": {
            "toolkit": {
              "source": 42,
              "sourceType": "github"
            }
          }
        }"#;
        let skill = || {
            installed_skill(
                "toolkit",
                "Toolkit",
                "/home/alice/.agents/skills/toolkit",
                InstalledSkillLocation::Global,
                Vec::new(),
            )
        };
        let enrich = |bytes: Option<&[u8]>| {
            enrich_environment_skills_from_lock(vec![skill()], bytes, LockSchema::Global)
                .unwrap()
                .pop()
                .unwrap()
        };

        let invalid = enrich(Some(invalid_record));
        assert_eq!(invalid.can_check_for_updates, Some(false));
        assert_eq!(invalid.update_reason.as_deref(), Some("missingSource"));
        for local in [enrich(Some(br#"{"version":3,"skills":{}}"#)), enrich(None)] {
            assert_eq!(local.can_check_for_updates, Some(false));
            assert_eq!(local.update_reason.as_deref(), Some("local-source"));
        }
    }

    #[test]
    fn enriches_raw_skill_name_from_a_unique_legacy_sanitized_lock_key() {
        let skill = installed_skill(
            "ce:review",
            "Review",
            "/work/app/.agents/skills/ce-review",
            InstalledSkillLocation::Project,
            Vec::new(),
        );
        let lock = br#"{
          "version": 2,
          "skills": {
            "ce-review": {
              "skillName": "ce:review",
              "source": "skills.example.com",
              "sourceType": "well-known",
              "sourceUrl": "https://skills.example.com/catalog",
              "computedHash": "abc",
              "wellKnownDigest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }
          }
        }"#;

        let skill =
            enrich_environment_skills_from_lock(vec![skill], Some(lock), LockSchema::Project)
                .unwrap()
                .pop()
                .expect("skill");

        assert_eq!(skill.can_check_for_updates, Some(false));
        assert_eq!(skill.can_run_update, Some(false));
        assert_eq!(
            skill.update_reason.as_deref(),
            Some("unsupportedInstallationMetadata")
        );
        assert_eq!(skill.name, "ce:review");
        assert_eq!(skill.source.as_deref(), Some("skills.example.com"));
    }

    #[test]
    fn project_local_source_is_resolved_from_the_current_project_root() {
        let skill = installed_skill(
            "toolkit",
            "Toolkit",
            "/new/work/app/.agents/skills/toolkit",
            InstalledSkillLocation::Project,
            Vec::new(),
        );
        let lock = br#"{
          "version": 2,
          "skills": {
            "toolkit": {
              "source": "../shared/skills",
              "sourceType": "local",
              "computedHash": "abc"
            }
          }
        }"#;

        let skill = enrich_environment_skills_from_lock_at(
            vec![skill],
            Some(lock),
            LockSchema::Project,
            Some("/new/work/app"),
        )
        .unwrap()
        .pop()
        .expect("skill");

        assert_eq!(skill.source.as_deref(), Some("/new/work/shared/skills"));
    }
}

pub async fn list_skills(
    context: SkillLocationRef,
    environment_registry: &WslRuntime,
    agent_registry: &ManagedAgentRegistry,
    libraries: &dyn crate::application::skill_libraries::SkillLibraryRepository,
    targets: &dyn crate::environment::planning::TargetFactResolver,
) -> Result<ListSkillsResult, AppError> {
    let runtime = crate::application::agents::list_agents(
        context.clone(),
        environment_registry,
        agent_registry,
    )
    .await
    .map_err(agent_command_error)?;
    let (mut result, resolved, lock_bytes) = match &context.environment {
        EnvironmentRef::Native => {
            let resolved = ContextResolver::resolve_native(context)?;
            let eve_targets = discover_eve_skill_targets(&resolved, &runtime, None).await?;
            let mut plan = build_skill_read_plan(&resolved, &runtime, &eve_targets)?;
            let inspector = Arc::new(NativeInspector::new(EnvironmentRef::Native));
            let read_service = ReadService::new(vec![inspector.clone()]);
            let snapshot = read_service.execute(&plan.read_plan).await?;
            let lock_bytes = read_context_lock(&resolved, EnvironmentLockIo::Native).await?;
            plan.set_project_lock(lock_bytes.as_deref());
            let result = project_direct_skill_snapshot(
                &plan,
                snapshot,
                &runtime,
                libraries,
                targets,
                inspector.as_ref(),
            )
            .await?;
            (result, resolved, lock_bytes)
        }
        EnvironmentRef::Wsl { distro_name } => {
            let distro_name = distro_name.clone();
            let retry_context = context.clone();
            let retry_runtime = runtime.clone();
            let workspace = environment_registry.workspace(&distro_name)?;
            let (resolved, mut plan) = environment_registry
                .with_session_read_retry(&distro_name, move |session| {
                    let context = retry_context.clone();
                    let runtime = retry_runtime.clone();
                    let workspace = workspace.clone();
                    async move {
                        let resolved =
                            ContextResolver::resolve_wsl(context, &session, &workspace).await?;
                        let eve_targets =
                            discover_eve_skill_targets(&resolved, &runtime, Some(&workspace))
                                .await?;
                        let plan = build_skill_read_plan(&resolved, &runtime, &eve_targets)?;
                        Ok((resolved, plan))
                    }
                })
                .await?;
            let workspace = environment_registry.workspace(&distro_name)?;
            let inspector = Arc::new(
                crate::environment::wsl::operations::inspection::WslInspector::new(
                    workspace.clone(),
                ),
            );
            let read_service = ReadService::new(vec![inspector.clone()]);
            let snapshot = read_service.execute(&plan.read_plan).await?;
            let retry_resolved = resolved.clone();
            let lock_bytes = environment_registry
                .with_session_read_retry(&distro_name, move |session| {
                    let resolved = retry_resolved.clone();
                    let workspace = workspace.clone();
                    async move {
                        read_context_lock(
                            &resolved,
                            EnvironmentLockIo::ActiveWsl {
                                session: Box::new(session),
                                workspace,
                            },
                        )
                        .await
                    }
                })
                .await?;
            plan.set_project_lock(lock_bytes.as_deref());
            let result = project_direct_skill_snapshot(
                &plan,
                snapshot,
                &runtime,
                libraries,
                targets,
                inspector.as_ref(),
            )
            .await?;
            (result, resolved, lock_bytes)
        }
    };
    result.path_base = Some(resolved.path_base(targets).await);
    enrich_from_lock_bytes(result, &resolved, lock_bytes)
}

async fn read_context_lock(
    context: &ResolvedContext,
    lock_io: EnvironmentLockIo,
) -> Result<Option<Vec<u8>>, AppError> {
    if let Some(bytes) = lock_io.read_optional(&context.lock).await? {
        return Ok(Some(bytes));
    }
    if let Some(legacy) = context.legacy_project_lock() {
        if let Some(bytes) = lock_io.read_optional(&legacy).await? {
            let document = crate::core::lossless_lock::convert_legacy_project_document(
                LosslessLockDocument::parse(&bytes)?,
            )?;
            return Ok(Some(document.to_pretty_bytes()?));
        }
    }
    Ok(None)
}

fn enrich_from_lock_bytes(
    mut result: ListSkillsResult,
    context: &ResolvedContext,
    lock_bytes: Option<Vec<u8>>,
) -> Result<ListSkillsResult, AppError> {
    use crate::application::skill_read::{
        SkillReadIssue, SkillReadIssueCount, SkillReadStatus, MAX_PUBLIC_READ_ISSUES,
    };
    let schema = if context.project.is_some() {
        LockSchema::Project
    } else {
        LockSchema::Global
    };
    let document = match lock_bytes
        .as_deref()
        .map(|bytes| LosslessLockDocument::parse_for_display(bytes, schema))
        .transpose()
    {
        Ok(document) => document,
        Err(AppError::Json { .. } | AppError::ConfigurationCorrupted { .. }) => None,
        Err(error) => return Err(error),
    };
    let incomplete = lock_bytes.is_some()
        && document
            .as_ref()
            .is_none_or(|document| document.skills().values().any(|record| !record.is_object()));
    result.skills = enrich_environment_skills_from_document(
        result.skills,
        document.as_ref(),
        schema,
        context
            .project
            .as_ref()
            .map(|project| project.native_path.as_str()),
    )?;
    for skill in &mut result.skills {
        if incomplete
            || skill.maintenance_error.is_some()
            || !result.direct_names.contains(&skill.name)
        {
            skill.can_run_update = Some(false);
            skill.can_check_for_updates = Some(false);
            skill.can_check_automatically = Some(false);
            skill.comparison_fingerprint = None;
        }
        if incomplete {
            skill
                .maintenance_error
                .get_or_insert_with(|| AppError::CapabilityUnavailable {
                    capability: "installationRecordsInvalid".into(),
                    path: Some(context.lock.native_path.clone()),
                });
            if document.is_none() {
                skill.source_filter =
                    Some(crate::core::source_filter::SourceFilterInfo::incomplete());
                skill.update_reason = Some("missingSource".into());
            }
        }
    }
    if incomplete {
        let status = result.read_status.get_or_insert_with(|| SkillReadStatus {
            complete: true,
            issues: Vec::new(),
            counts: Vec::new(),
            omitted_count: 0,
        });
        status.complete = false;
        let code = "invalidInstallationRecords".to_string();
        status.counts.push(SkillReadIssueCount {
            code: code.clone(),
            count: 1,
        });
        if status.issues.len() < MAX_PUBLIC_READ_ISSUES {
            status.issues.push(SkillReadIssue {
                code,
                path: context.lock.clone(),
                agent_ids: Vec::new(),
            });
        } else {
            status.omitted_count += 1;
        }
    }
    Ok(result)
}
