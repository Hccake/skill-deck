use std::collections::BTreeMap;

use crate::application::agent_selection::build_agent_selection_catalog;
use crate::application::installed_skill_resolver::SkillDirectoryName;
use crate::application::library_candidates::ResolvedLibraryCandidateIndex;
use crate::application::payload_session::{PayloadSessionStorage, PayloadStorageKey};
use crate::application::scope_skill_placements::{
    observe_recorded_skill_placements, readable_placements, NameCheck,
};
use crate::application::skill_libraries::SkillLibraryRepository;
use crate::core::lossless_lock::LosslessLockDocument;
use crate::environment::agent_environment::AgentRuntimeSnapshot;
use crate::environment::context_resolver::ResolvedContext;
use crate::environment::planning::TargetFactResolver;
use crate::environment::types::{EnvironmentRef, ResourceLocator};
use crate::environment::wsl::WslRuntime;
use crate::error::AppError;
use crate::models::InstallTargetInfo;

pub(crate) fn select_legacy_records(
    document: &mut LosslessLockDocument,
    names: &std::collections::BTreeSet<String>,
) -> Result<(), AppError> {
    if document.version()? == 1 {
        let mut keys = names.clone();
        for name in names {
            let directory = SkillDirectoryName::try_from(name.as_str())?;
            keys.extend(crate::application::installed_skill_resolver::InstalledSkillResolver::legacy_directory(name));
            keys.extend(
                document
                    .keys_for_directory(directory.as_ref())
                    .iter()
                    .cloned(),
            );
        }
        document.select_for_check(&keys);
    }
    Ok(())
}

/// 读取旧项目记录时验证实际安装内容；转换结果随下一次明确的记录修改保存。
pub(crate) async fn convert_project_lock(
    document: &mut LosslessLockDocument,
    resolved: &ResolvedContext,
    runtime: &AgentRuntimeSnapshot,
    eve_targets: &[InstallTargetInfo],
    targets: &dyn TargetFactResolver,
    libraries: &dyn SkillLibraryRepository,
    environments: &WslRuntime,
) -> Result<(), AppError> {
    if resolved.project.is_none() || document.version()? != 1 {
        return Ok(());
    }
    let records = document.root_snapshot("skills");
    let records = records
        .value()
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| AppError::ConfigurationCorrupted {
            message: "lock skills must be an object".into(),
        })?;
    let mut hashes = records
        .keys()
        .map(|name| (name.clone(), String::new()))
        .collect::<BTreeMap<_, _>>();
    let names = records
        .keys()
        .filter_map(|name| SkillDirectoryName::try_from(name.as_str()).ok())
        .collect();
    let known = ResolvedLibraryCandidateIndex::load_known(
        libraries,
        targets,
        &resolved.context.environment,
        &names,
    )
    .await?;
    let catalog = build_agent_selection_catalog(
        &resolved.context,
        runtime,
        eve_targets,
        &resolved.skill_root,
        targets,
    )
    .await?;
    for (name, record) in records {
        let Some(old_hash) = record
            .get("computedHash")
            .and_then(serde_json::Value::as_str)
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        else {
            continue;
        };
        let verified = async {
            let directory = SkillDirectoryName::try_from(name.as_str())?;
            let observed = observe_recorded_skill_placements(
                targets,
                &resolved.context,
                name,
                document,
                &catalog,
                |fact| known.owner(&directory, fact).is_some(),
                NameCheck::LegacyProjectKey,
            )
            .await?;
            let placements = observed.describe(&catalog, &known)?;
            let candidates = readable_placements(&placements);
            let has_original = candidates
                .iter()
                .any(|candidate| !candidate.content.uses_eve_payload());
            let mut portable = None;
            let mut checked: Vec<&crate::environment::planning::ResolvedTargetFact> = Vec::new();
            for candidate in candidates
                .iter()
                .filter(|candidate| !has_original || !candidate.content.uses_eve_payload())
            {
                let fact = &candidate.entry.fact;
                if checked.iter().any(|previous| {
                    previous.key == fact.key
                        || fact
                            .link_target_identity
                            .as_ref()
                            .is_some_and(|identity| identity.matches(&previous.destination))
                        || previous
                            .link_target_identity
                            .as_ref()
                            .is_some_and(|identity| identity.matches(&fact.destination))
                        || fact
                            .link_target_identity
                            .as_ref()
                            .zip(previous.link_target_identity.as_ref())
                            .is_some_and(|(left, right)| {
                                left.comparison_key() == right.comparison_key()
                            })
                }) {
                    continue;
                }
                checked.push(fact);
                let (legacy, current) =
                    installed_hashes(&candidate.entry.fact.destination, name, environments).await?;
                if !legacy.eq_ignore_ascii_case(old_hash)
                    || portable.as_ref().is_some_and(|hash| hash != &current)
                {
                    return Ok(None);
                }
                portable = Some(current);
            }
            Ok::<_, AppError>(portable)
        }
        .await;
        match verified {
            Ok(Some(hash)) => {
                hashes.insert(name.clone(), hash);
            }
            Ok(None) => {}
            Err(
                error @ (AppError::MutationCancelled
                | AppError::StaleEnvironment
                | AppError::EnvironmentUnavailable { .. }
                | AppError::WslCommandTimedOut),
            ) => return Err(error),
            Err(error) => log::warn!("Cannot verify historical project Skill {name}: {error}"),
        }
    }
    document.convert_project_hashes(hashes)
}

async fn installed_hashes(
    location: &ResourceLocator,
    name: &str,
    environments: &WslRuntime,
) -> Result<(String, String), AppError> {
    match &location.environment {
        EnvironmentRef::Native => {
            let path = std::path::PathBuf::from(&location.native_path);
            tokio::task::spawn_blocking(move || {
                let error = |error: environment_engine::payload::PayloadError| AppError::Io {
                    message: error.to_string(),
                };
                let before = environment_engine::payload::native_source_metadata_fingerprint(&path)
                    .map_err(error)?;
                let temporary = tempfile::tempdir()?;
                let payload = environment_engine::payload::build_payload(
                    &path,
                    &temporary.path().join("payload"),
                )
                .map_err(error)?;
                let after = environment_engine::payload::native_source_metadata_fingerprint(&path)
                    .map_err(error)?;
                if before != after {
                    return Err(AppError::StaleTarget);
                }
                Ok((payload.computed_hash, payload.portable_hash))
            })
            .await
            .map_err(|error| AppError::Io {
                message: error.to_string(),
            })?
        }
        EnvironmentRef::Wsl { distro_name } => {
            use crate::environment::wsl::operations::source_acquisition::{
                acquire_wsl_source_native, WslAcquisitionSource,
            };
            let workspace = environments.workspace(distro_name)?;
            let source = environments
                .with_session(distro_name, |session| {
                    let workspace = workspace.clone();
                    let path = location.native_path.clone();
                    async move {
                        acquire_wsl_source_native(
                            workspace,
                            &session,
                            WslAcquisitionSource::Local { native_path: path },
                            std::time::Duration::from_secs(30),
                            None,
                            Default::default(),
                        )
                        .await
                    }
                })
                .await?;
            let storage =
                crate::environment::wsl::operations::acquire::WslPayloadSessionStorage::for_source(
                    workspace, &source,
                );
            let source_path = source.native_root();
            let session = format!("project-conversion-{}", uuid::Uuid::new_v4().simple());
            let result = async {
                let before = storage.source_metadata_fingerprint(source_path).await?;
                let payload = storage
                    .acquire_from_path(&PayloadStorageKey::new(&session, name), source_path, None)
                    .await?;
                let after = storage.source_metadata_fingerprint(source_path).await?;
                if before != after {
                    return Err(AppError::StaleTarget);
                }
                Ok((payload.computed_hash, payload.portable_hash))
            }
            .await;
            let cleanup = storage.remove_session(&session).await;
            match (result, cleanup) {
                (Ok(hashes), Ok(())) => Ok(hashes),
                (Err(error), _) | (Ok(_), Err(error)) => Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::planning_facts::ScopePlanningSnapshotSource;
    use crate::application::skill_libraries::{
        LibraryCatalog, LibraryId, LibrarySkillRecord, SkillLibraryRecord,
    };
    use crate::environment::types::{SkillLocation, SkillLocationRef};
    use crate::native_workflow_integration_support::{
        test_registry, update_library_repository, StaticRegistry,
    };
    use crate::runtime::planning_facts::{NativeRuntimeSnapshot, RuntimePlanningFactSource};
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    fn write_files(root: &Path, files: &serde_json::Value) {
        for (relative, contents) in files.as_object().unwrap() {
            let path = relative
                .split('/')
                .fold(root.to_path_buf(), |path, part| path.join(part));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents.as_str().unwrap()).unwrap();
        }
    }

    #[cfg(any(unix, windows))]
    fn link_directory(target: &Path, link: &Path) {
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        junction::create(target, link).unwrap();
    }

    #[tokio::test]
    async fn historical_conversion_respects_copies_eve_and_library_ownership() {
        for case in [
            "private",
            "edited",
            "different-copies",
            "identical-copies",
            #[cfg(unix)]
            "unreadable",
            "ordinary-and-eve",
            "eve-only",
            "library-only",
            "library-and-private",
        ] {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("project");
            let home = root.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let fixtures: serde_json::Value = serde_json::from_str(include_str!(
                "../test_support/fixtures/project-lock-v1-installations.json"
            ))
            .unwrap();
            let samples = &fixtures["installations"];
            let mut lock = samples["private"]["lock"].clone();
            lock["skills"]["alpha"]["future"] = serde_json::json!({"preserved":true});
            let private = project.join(".codebuddy/skills/alpha");
            write_files(&project, &samples["private"]["files"]);
            let libraries = update_library_repository(root.path());
            match case {
                "edited" => fs::write(private.join("SKILL.md"), b"local edits").unwrap(),
                "different-copies" | "identical-copies" => {
                    write_files(&project, &samples["two-private"]["files"]);
                    if case == "different-copies" {
                        fs::write(
                            project.join(".minimax/skills/alpha/SKILL.md"),
                            b"different copy",
                        )
                        .unwrap();
                    }
                }
                "ordinary-and-eve" | "eve-only" => {
                    write_files(&project, &samples["eve"]["files"]);
                    lock["skills"]["alpha"]["subagents"] =
                        samples["eve"]["lock"]["skills"]["alpha"]["subagents"].clone();
                    fs::write(
                        project.join("package.json"),
                        br#"{"dependencies":{"eve":"*"}}"#,
                    )
                    .unwrap();
                    if case == "eve-only" {
                        fs::remove_dir_all(&private).unwrap();
                    }
                }
                "library-only" | "library-and-private" => {
                    let id = LibraryId::parse("conversion-library");
                    let member = Path::new(
                        &libraries
                            .resolve_collection(&EnvironmentRef::Native, &id)
                            .await
                            .unwrap()
                            .root
                            .native_path,
                    )
                    .join("alpha");
                    let member_files = samples["private"]["files"]
                        .as_object()
                        .unwrap()
                        .iter()
                        .map(|(path, contents)| {
                            (
                                path.strip_prefix(".codebuddy/skills/alpha/")
                                    .unwrap()
                                    .to_string(),
                                contents.clone(),
                            )
                        })
                        .collect::<serde_json::Map<_, _>>();
                    write_files(&member, &serde_json::Value::Object(member_files));
                    if case == "library-and-private" {
                        fs::write(member.join("SKILL.md"), b"different library content").unwrap();
                    }
                    libraries.save(&EnvironmentRef::Native, &LibraryCatalog {
                        schema_version: crate::application::skill_libraries::LIBRARY_SCHEMA_VERSION,
                        libraries: vec![SkillLibraryRecord {
                            id, name: "Library".into(), skills: vec![LibrarySkillRecord {
                                name: "alpha".into(), description: String::new(), source_record: serde_json::json!({"sourceType":"local","source":"fixture","skillPath":"alpha"}),
                                content_manifest_hash: "a".repeat(64), updated_at: None, extra: Default::default(),
                            }], retired_skills: Vec::new(), extra: Default::default(),
                        }], extra: Default::default(),
                    }).await.unwrap();
                    if case == "library-only" {
                        fs::remove_dir_all(&private).unwrap();
                        link_directory(&member, &private);
                    } else {
                        link_directory(&member, &project.join(".agents/skills/alpha"));
                    }
                }
                #[cfg(unix)]
                "unreadable" => {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(
                        private.join("SKILL.md"),
                        fs::Permissions::from_mode(0o000),
                    )
                    .unwrap();
                    assert!(fs::read(private.join("SKILL.md")).is_err());
                }
                _ => {}
            }
            let vector: serde_json::Value = serde_json::from_str(include_str!(
                "../../crates/environment-engine/tests/fixtures/cli-content-hashes.json"
            ))
            .unwrap();
            let vector = &vector["vectors"][0];
            write_files(&project.join(".agents/skills/demo"), &vector["files"]);
            lock["skills"]["demo"] = serde_json::json!({"source":"owner/repo","sourceType":"git","computedHash":vector["expected"]});
            let bytes = serde_json::to_vec(&lock).unwrap();
            fs::write(project.join("skills-lock.json"), &bytes).unwrap();
            let projects_path = root.path().join("projects.json");
            fs::write(&projects_path, serde_json::to_vec(&serde_json::json!({"schemaVersion":1,"projects":[{"id":"project","nativePath":project.to_str().unwrap(),"displayName":"Project","order":0,"suppressCrossStorageWarning":false}]})).unwrap()).unwrap();
            let facts = RuntimePlanningFactSource::with_native_snapshot(
                Arc::new(StaticRegistry(Arc::new(test_registry()))),
                Arc::new(WslRuntime::default()),
                NativeRuntimeSnapshot {
                    home,
                    config_home: root.path().join("config"),
                    projects_path,
                    global_lock_path: root.path().join("global.json"),
                    environment_variables: Default::default(),
                },
                libraries,
            );
            let context = SkillLocationRef {
                environment: EnvironmentRef::Native,
                scope: SkillLocation::Project {
                    project_id: "project".into(),
                },
            };
            let selected = facts
                .snapshot_for_check(&context, &["demo".to_string()].into())
                .await
                .unwrap();
            assert_eq!(selected.lock_document.skills().len(), 1);
            assert_eq!(
                selected.lock_document.skills()["demo"]["computedHash"],
                vector["expectedPortable"]
            );
            assert_eq!(fs::read(project.join("skills-lock.json")).unwrap(), bytes);
            let converted = facts.snapshot(&context).await.unwrap();
            let value = converted.lock_document.into_value();
            assert_eq!(value["version"], 2, "{case}");
            assert_eq!(
                value["skills"]["demo"]["computedHash"], vector["expectedPortable"],
                "unrelated entry: {case}"
            );
            let expected = if matches!(
                case,
                "private" | "identical-copies" | "ordinary-and-eve" | "library-and-private"
            ) {
                // skills@1.9.1 对同一 alpha v1 内容的真实安装摘要。
                "881cfbcbe70b4d7cb5acad1aefc9ca45b8227041748dc6349b91273d5b85aa26"
            } else {
                ""
            };
            assert_eq!(value["skills"]["alpha"]["computedHash"], expected, "{case}");
            assert_eq!(
                value["skills"]["alpha"]["future"], lock["skills"]["alpha"]["future"],
                "{case}"
            );
            assert_eq!(
                fs::read(project.join("skills-lock.json")).unwrap(),
                bytes,
                "{case}"
            );
        }
    }
}
