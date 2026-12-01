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

fn enrich_environment_skills_from_lock_at(
    mut skills: Vec<InstalledSkill>,
    bytes: Option<&[u8]>,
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
    let Some(bytes) = bytes else {
        return Ok(skills);
    };
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Ok(skills);
    };
    let minimum_version = schema.current_version();
    let Some(version) = root.get("version").and_then(serde_json::Value::as_u64) else {
        return Ok(skills);
    };
    if version > schema.current_version() {
        return Err(AppError::ConfigurationCorrupted {
            message: format!("unsupported lock version {version}"),
        });
    }
    if version < minimum_version {
        return Ok(skills);
    }
    let Some(entries) = root.get("skills").and_then(serde_json::Value::as_object) else {
        return Ok(skills);
    };
    let Ok(document) = LosslessLockDocument::parse(bytes) else {
        return Ok(skills);
    };

    for skill in &mut skills {
        let resolved = InstalledSkillResolver::resolve(&skill.name, &document)?;
        let Some(value) = entries.get(&resolved.lock_key).cloned() else {
            continue;
        };
        let record_context =
            crate::core::InstallationRecordContext::from_lock(schema, &resolved.lock_key, &value);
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
    fn ignores_project_lock_with_unsupported_version() {
        let skill = installed_skill(
            "toolkit",
            "Toolkit",
            "/work/app/.agents/skills/toolkit",
            InstalledSkillLocation::Project,
            Vec::new(),
        );
        let lock = br#"{
          "version": 0,
          "skills": {
            "toolkit": {
              "source": "owner/repo",
              "sourceType": "github",
              "computedHash": "abc"
            }
          }
        }"#;

        let skill =
            enrich_environment_skills_from_lock(vec![skill], Some(lock), LockSchema::Project)
                .unwrap()
                .pop()
                .expect("skill");

        assert_eq!(skill.source, None);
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
    let (mut result, resolved, mut lock_bytes, eve_targets) = match &context.environment {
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
            (result, resolved, lock_bytes, eve_targets)
        }
        EnvironmentRef::Wsl { distro_name } => {
            let distro_name = distro_name.clone();
            let retry_context = context.clone();
            let retry_runtime = runtime.clone();
            let workspace = environment_registry.workspace(&distro_name)?;
            let (resolved, mut plan, eve_targets) = environment_registry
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
                        Ok((resolved, plan, eve_targets))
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
            (result, resolved, lock_bytes, eve_targets)
        }
    };
    result.path_base = Some(resolved.path_base(targets).await);
    if resolved.project.is_some() {
        if let Some(bytes) = &lock_bytes {
            let mut document = LosslessLockDocument::parse(bytes)?;
            let eve_targets = eve_targets
                .into_iter()
                .map(|target| crate::models::InstallTargetInfo {
                    target_id: target.target_id,
                    agent: target.agent,
                    display_name: target.display_name,
                    subagent: target.subagent,
                    path: target.path,
                })
                .collect::<Vec<_>>();
            crate::application::project_lock_conversion::convert_project_lock(
                &mut document,
                &resolved,
                &runtime,
                &eve_targets,
                targets,
                libraries,
                environment_registry,
            )
            .await?;
            lock_bytes = Some(document.to_pretty_bytes()?);
        }
    }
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
    result.skills = enrich_environment_skills_from_lock_at(
        result.skills,
        lock_bytes.as_deref(),
        if context.project.is_some() {
            LockSchema::Project
        } else {
            LockSchema::Global
        },
        context
            .project
            .as_ref()
            .map(|project| project.native_path.as_str()),
    )?;
    Ok(result)
}
