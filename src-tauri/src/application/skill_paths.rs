use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::application::installed_skill_resolver::InstalledSkillResolver;
use crate::application::mutation::plan::stable_digest;
use crate::core::mutation::CancellationSignal;
use crate::environment::content_manifest::{
    ContentManifestHash, ContentManifestReader, ContentManifestTarget,
};
use crate::environment::context_resolver::ResolvedContext;
use crate::environment::planning::{ResolvedTargetFact, TargetEntryKind, TargetFactResolver};
use crate::environment::types::{
    same_environment_identity, EnvironmentKey, EnvironmentRef, ResourceLocator, SkillLocation,
};
use crate::error::AppError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootResolutionRevision(String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TargetRevision(String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContentRevision(Option<ContentManifestHash>);

impl RootResolutionRevision {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn for_test(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[cfg(test)]
impl TargetRevision {
    pub(crate) fn for_test(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl ContentRevision {
    pub fn manifest_hash(&self) -> Option<&ContentManifestHash> {
        self.0.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn missing_for_test() -> Self {
        Self(None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkillRoot {
    pub environment: EnvironmentRef,
    pub root: ResourceLocator,
    pub resolution_revision: RootResolutionRevision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkillTarget {
    pub skill_name: String,
    pub root: ResolvedSkillRoot,
    pub install_dir_name: String,
    pub target: ResolvedTargetFact,
    pub(crate) other_legacy_owner: Option<String>,
    pub target_revision: TargetRevision,
    pub content_revision: ContentRevision,
}

pub struct SkillTargetRequest {
    pub skill_name: String,
}

/// 一个名称可以有两种目录拼写。只在拼写有变化时检查旧目录，多个名称共用一次读取。
#[derive(Default)]
pub(crate) struct LegacyDirectories {
    paths: Vec<ResourceLocator>,
    indices: std::collections::HashMap<ResourceLocator, usize>,
    candidates: Vec<(usize, usize, String, LegacyOwner)>,
}

pub(crate) enum LegacyOwner {
    Document,
    Eve {
        recorded: Option<String>,
        root: bool,
    },
}

#[derive(Default)]
pub(crate) struct LegacySelection {
    pub observations: Vec<ResolvedTargetFact>,
    pub other_owners: BTreeMap<String, String>,
    pub other_documents: Vec<ResourceLocator>,
}

impl LegacyDirectories {
    pub(crate) fn add_member(
        &mut self,
        index: usize,
        destination: &ResourceLocator,
        name: &str,
    ) -> Result<(), AppError> {
        if name.is_ascii() {
            return Ok(());
        }
        let root =
            crate::environment::types::parent_locator(destination).ok_or(AppError::StaleTarget)?;
        self.add(index, &root, name, LegacyOwner::Document);
        Ok(())
    }

    pub(crate) fn add(
        &mut self,
        index: usize,
        root: &ResourceLocator,
        name: &str,
        owner: LegacyOwner,
    ) {
        let Some(directory) = InstalledSkillResolver::legacy_directory(name) else {
            return;
        };
        let path = root.join_child(&directory);
        let old = *self.indices.entry(path.clone()).or_insert_with(|| {
            self.paths.push(path);
            self.paths.len() - 1
        });
        self.candidates.push((index, old, name.to_owned(), owner));
    }

    /// 返回没有选作写入目标的另一个位置，用于确认时检测新出现的副本。
    pub(crate) async fn select(
        self,
        targets: &(impl TargetFactResolver + ?Sized),
        current: &mut [ResolvedTargetFact],
        cancellation: Option<CancellationSignal>,
    ) -> Result<LegacySelection, AppError> {
        use crate::application::scope_skill_placements::{
            ambiguous_installed_source, declared_name, read_documents,
        };
        let Some(first) = self.paths.first() else {
            return Ok(LegacySelection::default());
        };
        let old = targets
            .resolve_environment(&first.environment, &self.paths, cancellation)
            .await?;
        if old.len() != self.paths.len() {
            return Err(AppError::StaleTarget);
        }
        let indices = self
            .candidates
            .iter()
            .filter_map(|(_, pos, _, owner)| {
                (matches!(owner, LegacyOwner::Document)
                    && old[*pos].entry_kind != TargetEntryKind::Missing)
                    .then_some(*pos)
            })
            .collect::<BTreeSet<_>>();
        let files = indices
            .iter()
            .map(|pos| old[*pos].destination.join_child("SKILL.md"))
            .collect::<Vec<_>>();
        let metadata = read_documents(targets, &files).await?;
        let headers = indices
            .into_iter()
            .zip(metadata)
            .collect::<BTreeMap<_, _>>();
        let mut selection = LegacySelection::default();
        for (index, pos, name, owner) in self.candidates {
            let actual = current.get_mut(index).ok_or(AppError::StaleTarget)?;
            let legacy = &old[pos];
            if legacy.key == actual.key {
                continue;
            }
            if legacy.entry_kind == TargetEntryKind::Missing {
                selection.observations.push(legacy.clone());
                continue;
            }
            let ambiguous = || ambiguous_installed_source(&legacy.destination.native_path);
            let original = match owner {
                LegacyOwner::Document => {
                    let header = headers.get(&pos).ok_or(AppError::StaleTarget)?;
                    if header.error_code.is_some() {
                        return Err(ambiguous());
                    }
                    let declared = declared_name(header)?.ok_or_else(ambiguous)?;
                    if declared != name {
                        selection.other_documents.push(header.locator.clone());
                    }
                    declared
                }
                LegacyOwner::Eve { recorded, root } => {
                    let original = recorded.ok_or_else(ambiguous)?;
                    // 没有 subagents 的项目记录也可能指向根 Agent。不能让新记录占用它的旧位置。
                    if root && original != name {
                        return Err(AppError::SkillDirectoryConflict {
                            skill_name: name,
                            other_name: original,
                            directory: legacy.directory_component()?.to_owned(),
                            existing: true,
                        });
                    }
                    original
                }
            };
            if name != original {
                selection.other_owners.insert(name, original);
                continue;
            }
            if actual.entry_kind != TargetEntryKind::Missing {
                return Err(ambiguous());
            }
            selection
                .observations
                .push(std::mem::replace(actual, legacy.clone()));
        }
        Ok(selection)
    }
}

enum TargetPurpose {
    Inspect,
    Install,
}

pub struct SkillPathObserver;

impl SkillPathObserver {
    pub fn resolve_collection(
        environment: EnvironmentRef,
        root: ResourceLocator,
        environment_revision: &str,
    ) -> Result<ResolvedSkillRoot, AppError> {
        if environment_revision.trim().is_empty()
            || !same_environment_identity(&environment, &root.environment)
        {
            return Err(AppError::StaleEnvironment);
        }
        let environment_key = EnvironmentKey::from_ref(&environment);
        let resolution_revision = RootResolutionRevision(stable_digest(&(
            "skill-collection-resolution-v1",
            environment_key,
            &root.native_path,
            environment_revision,
        ))?);
        Ok(ResolvedSkillRoot {
            environment,
            root,
            resolution_revision,
        })
    }

    pub fn resolve_installed_collection(
        resolved: &ResolvedContext,
        environment_revision: &str,
    ) -> Result<ResolvedSkillRoot, AppError> {
        if environment_revision.trim().is_empty()
            || !same_environment_identity(
                &resolved.context.environment,
                &resolved.skill_root.environment,
            )
        {
            return Err(AppError::StaleEnvironment);
        }
        match (&resolved.context.scope, resolved.project.as_ref()) {
            (SkillLocation::Global, None) => {}
            (SkillLocation::Project { project_id }, Some(project)) if project_id == &project.id => {
            }
            _ => return Err(AppError::StaleContext),
        }
        Self::resolve_collection(
            resolved.context.environment.clone(),
            resolved.skill_root.clone(),
            environment_revision,
        )
    }

    pub async fn resolve_skill_targets<T>(
        targets: &T,
        root: &ResolvedSkillRoot,
        requests: Vec<SkillTargetRequest>,
        cancellation: Option<CancellationSignal>,
    ) -> Result<Vec<ResolvedSkillTarget>, AppError>
    where
        T: TargetFactResolver + ContentManifestReader + ?Sized,
    {
        Self::resolve_targets(
            TargetPurpose::Inspect,
            targets,
            root,
            requests
                .into_iter()
                .map(|request| request.skill_name)
                .collect(),
            std::iter::empty(),
            cancellation,
        )
        .await
    }

    pub async fn resolve_install_targets<T>(
        targets: &T,
        root: &ResolvedSkillRoot,
        requested_names: Vec<String>,
        existing_names: impl IntoIterator<Item = String>,
        cancellation: Option<CancellationSignal>,
    ) -> Result<Vec<ResolvedSkillTarget>, AppError>
    where
        T: TargetFactResolver + ContentManifestReader + ?Sized,
    {
        Self::resolve_targets(
            TargetPurpose::Install,
            targets,
            root,
            requested_names,
            existing_names,
            cancellation,
        )
        .await
    }

    async fn resolve_targets<T>(
        purpose: TargetPurpose,
        targets: &T,
        root: &ResolvedSkillRoot,
        requested_names: Vec<String>,
        existing_names: impl IntoIterator<Item = String>,
        cancellation: Option<CancellationSignal>,
    ) -> Result<Vec<ResolvedSkillTarget>, AppError>
    where
        T: TargetFactResolver + ContentManifestReader + ?Sized,
    {
        if requested_names.is_empty() {
            return Err(AppError::Validation {
                field: Some("skills".to_string()),
                message: "at least one Skill is required".to_string(),
            });
        }
        let mut destinations = Vec::with_capacity(requested_names.len());
        let mut legacy = LegacyDirectories::default();
        let mut requested = BTreeSet::new();
        let mut directory_owners = BTreeMap::new();
        let mut directories = Vec::with_capacity(requested_names.len());
        for name in &requested_names {
            if !requested.insert(name.as_str()) {
                return Err(skill_name_conflict(name));
            }
            let directory = InstalledSkillResolver::install_dir_name(name)?;
            // 安装前按新规则判重。读取历史成员时，只要实际位置不同就能分别读取。
            if matches!(purpose, TargetPurpose::Install) {
                if let Some(other_name) = directory_owners.insert(directory.clone(), name) {
                    return Err(AppError::SkillDirectoryConflict {
                        skill_name: name.clone(),
                        other_name: other_name.clone(),
                        directory,
                        existing: false,
                    });
                }
            }
            legacy.add(destinations.len(), &root.root, name, LegacyOwner::Document);
            destinations.push(root.root.join_child(&directory));
            directories.push(directory);
        }

        // 一次解析所有目标的物理位置。历史记录只参与归属核对，不读取无关目录的内容。
        let mut other_names = Vec::new();
        for name in existing_names {
            if !requested.contains(name.as_str()) {
                let directory = InstalledSkillResolver::install_dir_name(&name)?;
                if let Some(owner) = directory_owners.get(&directory) {
                    return Err(AppError::SkillDirectoryConflict {
                        skill_name: (*owner).clone(),
                        other_name: name,
                        directory,
                        existing: true,
                    });
                }
                destinations.push(root.root.join_child(&directory));
                other_names.push(name);
            }
        }
        let mut facts = targets
            .resolve_environment(&root.environment, &destinations, cancellation.clone())
            .await?;
        if facts.len() != destinations.len() {
            return Err(AppError::StaleTarget);
        }

        let mut legacy = legacy.select(targets, &mut facts, cancellation).await?;
        let mut owners = BTreeMap::new();
        for (index, fact) in facts[..requested_names.len()].iter().enumerate() {
            if let Some(previous) = owners.insert(&fact.key, index) {
                return Err(AppError::SkillDirectoryConflict {
                    skill_name: requested_names[index].clone(),
                    other_name: requested_names[previous].clone(),
                    directory: directories[index].clone(),
                    existing: false,
                });
            }
        }
        for (other_name, fact) in other_names.into_iter().zip(&facts[requested_names.len()..]) {
            if let Some(&index) = owners.get(&fact.key) {
                // 已由 SKILL.md 确认的旧目录可能也是该项的历史记录键。
                if InstalledSkillResolver::legacy_directory(&requested_names[index]).as_ref()
                    == Some(&other_name)
                {
                    continue;
                }
                return Err(AppError::SkillDirectoryConflict {
                    skill_name: requested_names[index].clone(),
                    other_name,
                    directory: directories[index].clone(),
                    existing: true,
                });
            }
        }

        let mut resolved = Vec::with_capacity(requested_names.len());
        for ((skill_name, install_dir_name), canonical) in
            requested_names.into_iter().zip(directories).zip(facts)
        {
            let target_revision = TargetRevision(stable_digest(&(
                "skill-target-revision-v1",
                &canonical.key,
                &canonical.fingerprint,
                canonical.entry_kind as u8,
                &canonical.link_target,
                canonical.storage_access,
            ))?);
            let content_revision = if canonical.entry_kind == TargetEntryKind::Directory {
                let manifest = targets
                    .read(&ContentManifestTarget {
                        key: canonical.key.clone(),
                        location: canonical.destination.clone(),
                    })
                    .await?;
                ContentRevision(Some(manifest.hash().clone()))
            } else {
                ContentRevision(None)
            };
            resolved.push(ResolvedSkillTarget {
                other_legacy_owner: legacy.other_owners.remove(&skill_name),
                skill_name,
                root: root.clone(),
                install_dir_name,
                target: canonical,
                target_revision,
                content_revision,
            });
        }
        Ok(resolved)
    }

    pub(crate) fn revisions_for_observation(
        target: &ResolvedTargetFact,
        content_manifest: Option<ContentManifestHash>,
    ) -> Result<(TargetRevision, ContentRevision), AppError> {
        let target_revision = TargetRevision(stable_digest(&(
            "skill-target-revision-v1",
            &target.key,
            &target.fingerprint,
            target.entry_kind as u8,
            &target.link_target,
            target.storage_access,
        ))?);
        Ok((target_revision, ContentRevision(content_manifest)))
    }
}

fn skill_name_conflict(skill_name: &str) -> AppError {
    AppError::Validation {
        field: Some("skillName".to_string()),
        message: format!("Skill '{skill_name}' conflicts with another Skill directory"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::environment::planning::RuntimeTargetFactResolver;
    use crate::environment::planning::{TargetEntryKind, TargetFactFuture};
    use crate::environment::runtime::{
        EntryFingerprint, ExecutionBackend, PhysicalParentIdentity, PhysicalTargetKey,
    };
    use crate::environment::types::SkillLocationRef;
    use crate::environment::types::{RegisteredProject, StorageAccess};

    #[derive(Default)]
    struct RecordingTargets {
        destinations: Arc<Mutex<Vec<ResourceLocator>>>,
    }

    impl TargetFactResolver for RecordingTargets {
        fn resolve<'a>(
            &'a self,
            _context: &'a SkillLocationRef,
            logical_destinations: &'a [ResourceLocator],
            _cancellation: Option<CancellationSignal>,
        ) -> TargetFactFuture<'a, Result<Vec<ResolvedTargetFact>, AppError>> {
            let destinations = logical_destinations.to_vec();
            *self.destinations.lock().unwrap() = destinations.clone();
            Box::pin(async move {
                destinations
                    .into_iter()
                    .enumerate()
                    .map(|(index, destination)| {
                        let (backend, physical_parent, child_name) = match &destination.environment
                        {
                            EnvironmentRef::Native if cfg!(windows) => (
                                ExecutionBackend::NativeWindows,
                                PhysicalParentIdentity::Windows {
                                    volume_serial: 1,
                                    file_id: 1,
                                },
                                std::path::Path::new(&destination.native_path)
                                    .file_name()
                                    .unwrap()
                                    .to_string_lossy()
                                    .to_ascii_lowercase(),
                            ),
                            EnvironmentRef::Native => (
                                ExecutionBackend::NativeUnix,
                                PhysicalParentIdentity::Unix {
                                    device: 1,
                                    inode: 1,
                                },
                                std::path::Path::new(&destination.native_path)
                                    .file_name()
                                    .unwrap()
                                    .to_string_lossy()
                                    .into_owned(),
                            ),
                            EnvironmentRef::Wsl { distro_name } => (
                                ExecutionBackend::WslPosix {
                                    distro_name: distro_name.to_ascii_lowercase(),
                                },
                                PhysicalParentIdentity::Wsl {
                                    distro_name: distro_name.to_ascii_lowercase(),
                                    device: 1,
                                    inode: 1,
                                },
                                destination
                                    .native_path
                                    .rsplit('/')
                                    .next()
                                    .unwrap()
                                    .to_string(),
                            ),
                        };
                        Ok(ResolvedTargetFact {
                            key: PhysicalTargetKey {
                                backend,
                                physical_parent,
                                normalized_final_child_name: child_name,
                            },
                            destination,
                            storage_access: StorageAccess::Native,
                            fingerprint: EntryFingerprint(format!("entry-v1-{index}")),
                            entry_kind: TargetEntryKind::Missing,
                            link_target: None,
                            link_target_identity: None,
                        })
                    })
                    .collect()
            })
        }
    }

    impl ContentManifestReader for RecordingTargets {
        fn read<'a>(
            &'a self,
            _target: &'a ContentManifestTarget,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::environment::content_manifest::ContentManifest,
                            AppError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Err(AppError::StaleTarget) })
        }
    }

    fn context(
        environment: EnvironmentRef,
        scope: SkillLocation,
        root: &str,
        project: Option<RegisteredProject>,
    ) -> ResolvedContext {
        ResolvedContext {
            context: SkillLocationRef {
                environment: environment.clone(),
                scope,
            },
            project,
            home: ResourceLocator {
                environment: environment.clone(),
                native_path: "/home/alice".to_string(),
            },
            skill_root: ResourceLocator {
                environment: environment.clone(),
                native_path: root.to_string(),
            },
            lock: ResourceLocator {
                environment,
                native_path: "/ignored/skills-lock.json".to_string(),
            },
        }
    }

    #[tokio::test]
    async fn content_revision_changes_without_changing_the_skill_target() {
        let root = tempfile::tempdir().unwrap();
        let skill_root = root.path().join("skills");
        let skill_dir = skill_root.join("demo");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo\n---\nfirst",
        )
        .unwrap();
        let resolved = context(
            EnvironmentRef::Native,
            SkillLocation::Global,
            &skill_root.to_string_lossy(),
            None,
        );
        let collection =
            SkillPathObserver::resolve_installed_collection(&resolved, "environment-v1").unwrap();
        let targets = RuntimeTargetFactResolver::new(Arc::new(
            crate::environment::wsl::WslRuntime::default(),
        ));
        let request = || SkillTargetRequest {
            skill_name: "demo".to_string(),
        };

        let first =
            SkillPathObserver::resolve_skill_targets(&targets, &collection, vec![request()], None)
                .await
                .unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo\n---\nsecond",
        )
        .unwrap();
        let second =
            SkillPathObserver::resolve_skill_targets(&targets, &collection, vec![request()], None)
                .await
                .unwrap();

        assert_eq!(first[0].target_revision, second[0].target_revision);
        assert_ne!(first[0].content_revision, second[0].content_revision);
    }

    #[test]
    fn installed_collection_keeps_environment_scope_root_and_path_revision() {
        let project = RegisteredProject {
            id: "project-1".to_string(),
            native_path: "/work/app".to_string(),
            display_name: None,
            order: None,
            suppress_cross_storage_warning: false,
        };
        let resolved = context(
            EnvironmentRef::Wsl {
                distro_name: "Ubuntu".to_string(),
            },
            SkillLocation::Project {
                project_id: project.id.clone(),
            },
            "/work/app/.agents/skills",
            Some(project),
        );

        let first =
            SkillPathObserver::resolve_installed_collection(&resolved, "environment-v1").unwrap();
        let second =
            SkillPathObserver::resolve_installed_collection(&resolved, "environment-v2").unwrap();
        let mut display_only = resolved.clone();
        display_only.project.as_mut().unwrap().display_name = Some("Renamed".to_string());
        display_only.project.as_mut().unwrap().order = Some(9);
        let display_only =
            SkillPathObserver::resolve_installed_collection(&display_only, "environment-v1")
                .unwrap();
        let mut moved = resolved.clone();
        moved.project.as_mut().unwrap().native_path = "/work/moved".to_string();
        moved.skill_root.native_path = "/work/moved/.agents/skills".to_string();
        let moved =
            SkillPathObserver::resolve_installed_collection(&moved, "environment-v1").unwrap();
        let mut equivalent_environment = resolved.clone();
        equivalent_environment.context.environment = EnvironmentRef::Wsl {
            distro_name: "UBUNTU".to_string(),
        };
        equivalent_environment.home.environment =
            equivalent_environment.context.environment.clone();
        equivalent_environment.skill_root.environment =
            equivalent_environment.context.environment.clone();
        equivalent_environment.lock.environment =
            equivalent_environment.context.environment.clone();
        let equivalent_environment = SkillPathObserver::resolve_installed_collection(
            &equivalent_environment,
            "environment-v1",
        )
        .unwrap();

        assert_eq!(first.environment, resolved.context.environment);
        assert_eq!(first.root, resolved.skill_root);
        assert_eq!(
            first.resolution_revision.0,
            display_only.resolution_revision.0
        );
        assert_ne!(
            first.resolution_revision.0.as_str(),
            second.resolution_revision.0.as_str()
        );
        assert_ne!(first.resolution_revision.0, moved.resolution_revision.0);
        assert_eq!(
            first.resolution_revision.0,
            equivalent_environment.resolution_revision.0
        );
    }

    #[tokio::test]
    async fn skill_targets_use_safe_directory_names() {
        let resolved = context(
            EnvironmentRef::Wsl {
                distro_name: "Ubuntu".to_string(),
            },
            SkillLocation::Global,
            "/home/alice/.agents/skills",
            None,
        );
        let collection =
            SkillPathObserver::resolve_installed_collection(&resolved, "environment-v1").unwrap();
        let targets = RecordingTargets::default();
        let observed = SkillPathObserver::resolve_skill_targets(
            &targets,
            &collection,
            vec![SkillTargetRequest {
                skill_name: "ce:review".to_string(),
            }],
            None,
        )
        .await
        .unwrap();

        assert_eq!(observed[0].install_dir_name, "ce-review");
        assert_eq!(
            observed[0].target.destination.native_path,
            "/home/alice/.agents/skills/ce-review"
        );
        assert!(observed[0]
            .target_revision
            .0
            .as_str()
            .starts_with("digest-v1-"));
    }

    #[tokio::test]
    async fn install_targets_isolate_unrelated_existing_directory_conflicts() {
        let root = tempfile::tempdir().unwrap();
        let existing = root.path().join("ce-review");
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("SKILL.md"), "original").unwrap();
        let resolved = context(
            EnvironmentRef::Native,
            SkillLocation::Global,
            &root.path().to_string_lossy(),
            None,
        );
        let collection =
            SkillPathObserver::resolve_installed_collection(&resolved, "environment-v1").unwrap();
        let targets = RuntimeTargetFactResolver::new(Arc::new(
            crate::environment::wsl::WslRuntime::default(),
        ));
        let records = ["CE Review".to_string(), "ce-review".to_string()];
        let observed = SkillPathObserver::resolve_install_targets(
            &targets,
            &collection,
            vec!["independent".into()],
            records.clone(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].skill_name, "independent");
        for name in ["CE Review", "CE:Review"] {
            let error = SkillPathObserver::resolve_install_targets(
                &targets,
                &collection,
                vec![name.into()],
                records.clone(),
                None,
            )
            .await
            .unwrap_err();
            assert!(matches!(error, AppError::SkillDirectoryConflict {
                ref skill_name, ref other_name, ref directory, existing: true
            } if skill_name == name && other_name != name && directory == "ce-review"));
            let report =
                crate::application::mutation::result::ErrorReport::from_app_error(error, None);
            assert_eq!(report.parameters["skillName"], name);
            assert_eq!(report.parameters["directory"], "ce-review");
            assert_eq!(report.parameters["existing"], "true");
        }
        assert_eq!(
            fs::read_to_string(existing.join("SKILL.md")).unwrap(),
            "original"
        );
    }

    #[tokio::test]
    async fn distinct_legacy_directories_remain_readable_when_new_names_collide() {
        let root = tempfile::tempdir().unwrap();
        let names = ["é", "e\u{301}"];
        for (name, old) in names.into_iter().zip(["unnamed-skill", "e"]) {
            let path = root.path().join(old);
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: original\n---\n"),
            )
            .unwrap();
        }
        let collection = SkillPathObserver::resolve_collection(
            EnvironmentRef::Native,
            ResourceLocator {
                environment: EnvironmentRef::Native,
                native_path: root.path().to_string_lossy().into_owned(),
            },
            "test",
        )
        .unwrap();
        let targets = RuntimeTargetFactResolver::new(Arc::new(
            crate::environment::wsl::WslRuntime::default(),
        ));
        let requests = names.map(|name| SkillTargetRequest {
            skill_name: name.into(),
        });
        let read =
            SkillPathObserver::resolve_skill_targets(&targets, &collection, requests.into(), None)
                .await
                .unwrap();
        assert_eq!(
            read[0].target.directory_component().unwrap(),
            "unnamed-skill"
        );
        assert_eq!(read[1].target.directory_component().unwrap(), "e");
        let install = SkillPathObserver::resolve_install_targets(
            &targets,
            &collection,
            vec![names[1].into()],
            [names[0].into()],
            None,
        )
        .await;
        assert!(matches!(
            install,
            Err(AppError::SkillDirectoryConflict { existing: true, .. })
        ));
    }

    #[tokio::test]
    async fn different_skill_names_cannot_resolve_to_one_physical_directory() {
        let resolved = context(
            EnvironmentRef::Native,
            SkillLocation::Global,
            "/home/alice/.agents/skills",
            None,
        );
        let collection =
            SkillPathObserver::resolve_installed_collection(&resolved, "environment-v1").unwrap();
        let targets = RecordingTargets::default();
        let requests = ["ce:review", "ce review"]
            .into_iter()
            .map(|skill_name| SkillTargetRequest {
                skill_name: skill_name.to_string(),
            })
            .collect();

        assert!(matches!(
            SkillPathObserver::resolve_skill_targets(
                &targets,
                &collection,
                requests,
                None,
            )
            .await,
            Err(AppError::SkillDirectoryConflict { skill_name, other_name, directory, existing: false })
                if skill_name == "ce review" && other_name == "ce:review" && directory == "ce-review"
        ));
    }
}
