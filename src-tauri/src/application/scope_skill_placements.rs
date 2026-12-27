use std::collections::{BTreeMap, BTreeSet};

use crate::application::agent_selection::{
    AgentSelectionCatalog, DirectoryContentKind, DirectoryPlacementId, SkillDirectoryAccess,
};
use crate::application::installed_skill_resolver::{
    InstalledSkillResolver, ResolvedInstalledSkill,
};
use crate::application::library_candidates::{
    LibraryVersionCandidate, ResolvedLibraryCandidateIndex,
};
use crate::application::mutation::plan::stable_digest;
use crate::application::planning_facts::ScopePlanningSnapshot;
use crate::application::scope_skill_planning::ScopeSkillPlacementSet;
use crate::application::skill_entry_projection::{
    observed_entry_kind, ObservedEntryReader, ObservedPhysicalEntry, ObservedPlannedEntry,
};
use crate::environment::content_manifest::ContentManifestTarget;
use crate::environment::planning::{
    locator_comparison_key, ResolvedTargetFact, TargetEntryKind, TargetFactResolver,
};
use crate::environment::runtime::observed_entry_id;
use crate::environment::types::{ResourceLocator, SkillLocationRef};
use crate::error::AppError;

#[derive(Clone)]
pub struct ResolvedScopeSkillPlacements {
    pub resolved: ResolvedInstalledSkill,
    pub(crate) placements: ScopeSkillPlacementSet,
    pub(crate) additional_observations: Vec<crate::environment::planning::ResolvedTargetFact>,
    recorded_eve_targets: Option<Vec<String>>,
    pub(crate) unnamed_directories: Vec<ContentManifestTarget>,
    pub(crate) other_legacy_documents: Vec<ResourceLocator>,
}

pub(crate) fn ambiguous_installed_source(path: &str) -> AppError {
    AppError::CapabilityUnavailable {
        capability: "installedSkillSourceAmbiguous".into(),
        path: Some(path.into()),
    }
}

fn directory_conflict(name: &str, other_name: &str, directory: &str) -> AppError {
    AppError::SkillDirectoryConflict {
        skill_name: name.to_owned(),
        other_name: other_name.to_owned(),
        directory: directory.to_owned(),
        existing: true,
    }
}

/// 单文件多出 .md 后缀。Windows 和 macOS 按 UTF-16 计长，Linux 与 WSL 按字节计长。
pub(crate) fn eve_single_file_name(
    environment: &crate::environment::types::EnvironmentRef,
    directory: &str,
) -> Option<String> {
    let utf16 = matches!(
        environment,
        crate::environment::types::EnvironmentRef::Native
    ) && cfg!(any(windows, target_os = "macos"));
    let length = if utf16 {
        directory.encode_utf16().count()
    } else {
        directory.len()
    };
    (length + ".md".len() <= 255).then(|| format!("{directory}.md"))
}

pub(crate) fn eve_single_files(
    root: &ResourceLocator,
    name: &str,
    directory: &str,
) -> Vec<ResourceLocator> {
    let legacy = InstalledSkillResolver::legacy_directory(name);
    std::iter::once(directory)
        .chain(legacy.as_deref())
        .filter_map(|entry| eve_single_file_name(&root.environment, entry))
        .map(|file| root.join_child(&file))
        .collect()
}

pub(crate) fn reject_eve_single_file(fact: &ResolvedTargetFact) -> Result<(), AppError> {
    if fact.entry_kind != TargetEntryKind::Missing {
        return Err(AppError::CapabilityUnavailable {
            capability: "eveSingleFile".into(),
            path: Some(fact.destination.native_path.clone()),
        });
    }
    Ok(())
}

pub(crate) fn eve_target_ids(subagents: Option<&[String]>) -> Result<Vec<String>, AppError> {
    let Some(subagents) = subagents else {
        return Ok(["eve:root".to_string()].into());
    };
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    for subagent in subagents {
        let name = if subagent.is_empty() {
            "root".into()
        } else {
            crate::application::installed_skill_resolver::validate_skill_entry_name(subagent)?;
            let name = crate::core::eve::subagent_directory_name(subagent);
            if name == "root" {
                return Err(ambiguous_installed_source(subagent));
            }
            name
        };
        let id = format!("eve:{name}");
        if !seen.insert(id.clone()) {
            return Err(ambiguous_installed_source(subagent));
        }
        ids.push(id);
    }
    Ok(ids)
}

fn eve_record(value: &serde_json::Value) -> Option<crate::core::local_lock::LocalSkillLockEntry> {
    use serde::Deserialize;
    let entry = crate::core::local_lock::LocalSkillLockEntry::deserialize(value).ok()?;
    (!entry.source.trim().is_empty() && !entry.source_type.trim().is_empty()).then_some(entry)
}

pub(crate) fn legacy_owner(
    name: &str,
    id: &DirectoryPlacementId,
    catalog: &AgentSelectionCatalog,
    document: &crate::core::lossless_lock::LosslessLockDocument,
) -> Result<crate::application::skill_paths::LegacyOwner, AppError> {
    use crate::application::skill_paths::LegacyOwner;
    let DirectoryPlacementId::Option(id) = id else {
        return Ok(LegacyOwner::Document);
    };
    let option = catalog.option(id).ok_or(AppError::StaleTarget)?;
    if !option.placement.content.uses_eve_payload() {
        return Ok(LegacyOwner::Document);
    }
    let Some(legacy) = InstalledSkillResolver::legacy_directory(name) else {
        return Ok(LegacyOwner::Document);
    };
    let root = option.adapter_target_ids.iter().any(|id| id == "eve:root");
    let mut owner = None;
    for key in document.skills().keys() {
        if environment_engine::directory::legacy_directory_name(key) == legacy
            && recorded_eve_target_ids(key, document)?
                .is_some_and(|ids| option.adapter_target_ids.iter().any(|id| ids.contains(id)))
        {
            if owner.is_some() {
                return Ok(LegacyOwner::Eve {
                    recorded: None,
                    root,
                });
            }
            owner = Some(key.clone());
        }
    }
    Ok(LegacyOwner::Eve {
        recorded: owner,
        root,
    })
}

fn recorded_eve_target_ids(
    lock_key: &str,
    document: &crate::core::lossless_lock::LosslessLockDocument,
) -> Result<Option<Vec<String>>, AppError> {
    document
        .skills()
        .get(lock_key)
        .and_then(eve_record)
        .map(|entry| eve_target_ids(entry.subagents.as_deref()))
        .transpose()
}

/// Eve 的派生文件可能不包含名称，写入后必须仍能从项目记录定位这些文件。
pub(crate) fn require_eve_installation_record(
    record: Option<&serde_json::Value>,
) -> Result<(), AppError> {
    if record.and_then(eve_record).is_none() {
        return Err(AppError::CapabilityUnavailable {
            capability: "eveInstallationRecordRequired".into(),
            path: None,
        });
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct ObservedSkillPlacement {
    pub id: DirectoryPlacementId,
    pub entry: ObservedPlannedEntry,
    pub content: DirectoryContentKind,
    pub library: Option<LibraryVersionCandidate>,
}

impl ObservedSkillPlacement {
    pub(crate) fn is_direct_directory(&self) -> bool {
        self.library.is_none() && self.entry.fact.entry_kind == TargetEntryKind::Directory
    }
}

impl ResolvedScopeSkillPlacements {
    pub(crate) fn describe(
        &self,
        catalog: &AgentSelectionCatalog,
        libraries: &ResolvedLibraryCandidateIndex,
    ) -> Result<Vec<ObservedSkillPlacement>, AppError> {
        let skill = crate::application::installed_skill_resolver::SkillDirectoryName::try_from(
            self.resolved.skill_name.as_str(),
        )?;
        let mut placements = self
            .placements
            .facts()
            .iter()
            .filter(|(id, _)| match id {
                DirectoryPlacementId::Standard => true,
                DirectoryPlacementId::Option(id) => catalog.option(id).is_none_or(|option| {
                    !option.placement.content.uses_eve_payload()
                        || self.recorded_eve_targets.as_ref().is_some_and(|ids| {
                            option.adapter_target_ids.iter().any(|id| ids.contains(id))
                        })
                }),
            })
            .map(|(id, fact)| {
                let (content, readers) = match id {
                    DirectoryPlacementId::Standard => (
                        DirectoryContentKind::Original,
                        catalog
                            .snapshot()
                            .agents
                            .iter()
                            .filter(|agent| {
                                matches!(
                                    agent.directory_access,
                                    Some(
                                        SkillDirectoryAccess::StandardOnly
                                            | SkillDirectoryAccess::Both
                                    )
                                )
                            })
                            .map(|agent| ObservedEntryReader {
                                agent_id: agent.id.clone(),
                                display_name: agent.display_name.clone(),
                                logical_target_id: "canonical".to_string(),
                            })
                            .collect(),
                    ),
                    DirectoryPlacementId::Option(option_id) => {
                        let option = catalog.option(option_id).ok_or(AppError::StaleTarget)?;
                        let mut readers = Vec::new();
                        for agent_id in &option.public.agent_ids {
                            let agent = catalog
                                .snapshot()
                                .agents
                                .iter()
                                .find(|agent| &agent.id == agent_id)
                                .ok_or(AppError::StaleRegistry)?;
                            let target_ids = if option.adapter_target_ids.is_empty() {
                                vec![format!("agent:{}:private", agent_id.as_str())]
                            } else {
                                option.adapter_target_ids.clone()
                            };
                            for target_id in target_ids {
                                readers.push(ObservedEntryReader {
                                    agent_id: agent_id.clone(),
                                    display_name: if option.placement.content.uses_eve_payload() {
                                        option.public.display_name.clone()
                                    } else {
                                        agent.display_name.clone()
                                    },
                                    logical_target_id: target_id,
                                });
                            }
                        }
                        (option.placement.content.clone(), readers)
                    }
                };
                Ok(ObservedSkillPlacement {
                    id: id.clone(),
                    content,
                    library: libraries.owner(&skill, fact).cloned(),
                    entry: ObservedPlannedEntry {
                        public: ObservedPhysicalEntry {
                            entry_id: observed_entry_id(&fact.key, &fact.fingerprint)?,
                            display_path: fact.destination.clone(),
                            kind: observed_entry_kind(fact.entry_kind),
                            physical_target_key: stable_digest(&fact.key)?,
                            readers,
                            will_break_if_standard_removed: false,
                        },
                        fact: fact.clone(),
                    },
                })
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        let links = placements
            .iter()
            .filter(|placement| {
                placement.library.is_none()
                    && matches!(
                        placement.entry.fact.entry_kind,
                        TargetEntryKind::Symlink | TargetEntryKind::Junction
                    )
            })
            .filter_map(|placement| {
                placement
                    .entry
                    .fact
                    .link_target_identity
                    .clone()
                    .map(|identity| (identity, placement.entry.public.readers.clone()))
            })
            .collect::<Vec<_>>();
        for placement in placements
            .iter_mut()
            .filter(|placement| placement.is_direct_directory())
        {
            for (identity, readers) in &links {
                if identity.matches(&placement.entry.fact.destination) {
                    placement.entry.public.readers.extend(readers.clone());
                }
            }
            placement.entry.public.readers.sort_by(|a, b| {
                (&a.agent_id, &a.logical_target_id).cmp(&(&b.agent_id, &b.logical_target_id))
            });
            placement.entry.public.readers.dedup();
        }
        Ok(placements)
    }
}

pub(crate) fn readable_placements(
    placements: &[ObservedSkillPlacement],
) -> Vec<&ObservedSkillPlacement> {
    let mut candidates = placements
        .iter()
        .filter(|placement| {
            placement.is_direct_directory()
                || (placement.library.is_none()
                    && matches!(
                        placement.entry.fact.entry_kind,
                        TargetEntryKind::Symlink | TargetEntryKind::Junction
                    ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|placement| {
        (
            placement.id != DirectoryPlacementId::Standard,
            placement.content.uses_eve_payload(),
            placement.entry.fact.destination.native_path.as_str(),
        )
    });
    candidates
}

pub struct ScopeSkillPlacementResolver<T> {
    targets: T,
}

impl<T> ScopeSkillPlacementResolver<T> {
    pub fn new(targets: T) -> Self {
        Self { targets }
    }
}

impl<T> ScopeSkillPlacementResolver<T>
where
    T: TargetFactResolver,
{
    pub(crate) async fn observe(
        &self,
        context: &SkillLocationRef,
        skill_name: &str,
        facts: &ScopePlanningSnapshot,
        catalog: &AgentSelectionCatalog,
        libraries: &[LibraryVersionCandidate],
    ) -> Result<ResolvedScopeSkillPlacements, AppError> {
        observe_scope_skill_placements(
            &self.targets,
            context,
            skill_name,
            facts,
            catalog,
            NameCheck::Exact,
            |fact| {
                libraries
                    .iter()
                    .any(|candidate| candidate.matches_target(fact))
            },
        )
        .await
    }
}

pub(crate) async fn observe_scope_skill_placements<T: TargetFactResolver + ?Sized>(
    targets: &T,
    context: &SkillLocationRef,
    skill_name: &str,
    facts: &ScopePlanningSnapshot,
    catalog: &AgentSelectionCatalog,
    check: NameCheck,
    library_owns: impl Fn(&ResolvedTargetFact) -> bool,
) -> Result<ResolvedScopeSkillPlacements, AppError> {
    if facts.resolved_context.context != *context {
        return Err(AppError::StaleContext);
    }
    let mut observed = observe_recorded_skill_placements(
        targets,
        context,
        skill_name,
        &facts.lock_document,
        catalog,
        library_owns,
        check,
    )
    .await?;
    observed.placements = observed
        .placements
        .protect_dependency_content(skill_name, facts, targets)
        .await?;
    Ok(observed)
}

fn content_location(
    fact: &ResolvedTargetFact,
) -> Result<(crate::environment::types::EnvironmentKey, String), AppError> {
    match fact.entry_kind {
        TargetEntryKind::Directory => locator_comparison_key(&fact.destination),
        TargetEntryKind::Symlink | TargetEntryKind::Junction => fact
            .link_target_identity
            .as_ref()
            .map(|target| target.comparison_key()),
        _ => None,
    }
    .ok_or_else(|| ambiguous_installed_source(&fact.destination.native_path))
}

pub(crate) async fn read_documents(
    targets: &(impl TargetFactResolver + ?Sized),
    files: &[ResourceLocator],
) -> Result<Vec<crate::environment::inspection::RawSkillMetadata>, AppError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let metadata = targets.read_skill_metadata(files).await?;
    if metadata.iter().map(|data| &data.locator).ne(files) {
        return Err(AppError::StaleTarget);
    }
    Ok(metadata)
}

pub(crate) fn declared_name(
    data: &crate::environment::inspection::RawSkillMetadata,
) -> Result<Option<String>, AppError> {
    let invalid = || ambiguous_installed_source(&data.locator.native_path);
    let text = std::str::from_utf8(&data.bytes)
        .map_err(|_| invalid())?
        .trim_start_matches('\u{feff}');
    if !text.starts_with("---") {
        return Ok(None);
    }
    let header = crate::core::skill::parse_skill_header(text).map_err(|_| invalid())?;
    if header.name.is_empty() {
        return Err(invalid());
    }
    Ok(Some(header.name))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameCheck {
    Exact,
    Update,
    LegacyProjectKey,
}

/// 普通目录和独立链接以文件声明为准。Eve 派生文件可能没有名称，身份由对应位置的记录提供。
pub(crate) async fn verify_skill_directories<'a, T: TargetFactResolver + ?Sized>(
    targets: &T,
    catalog: &AgentSelectionCatalog,
    document: &crate::core::lossless_lock::LosslessLockDocument,
    check: NameCheck,
    entries: impl IntoIterator<Item = (&'a str, &'a DirectoryPlacementId, &'a ResolvedTargetFact)>,
) -> Result<Vec<ContentManifestTarget>, AppError> {
    let mut directories = BTreeMap::new();
    let mut declared = BTreeMap::new();
    for (name, id, fact) in entries {
        if fact.entry_kind == TargetEntryKind::Missing {
            continue;
        }
        if let DirectoryPlacementId::Option(id) = id {
            let option = catalog.option(id).ok_or(AppError::StaleTarget)?;
            if option.placement.content.uses_eve_payload() {
                if !matches!(
                    catalog.context().scope,
                    crate::environment::types::SkillLocation::Project { .. }
                ) {
                    continue;
                }
                let resolved = InstalledSkillResolver::resolve(name, document)?;
                if resolved.requires_lock_key_migration() {
                    return Err(directory_conflict(
                        name,
                        &resolved.lock_key,
                        &resolved.install_dir_name,
                    ));
                }
                if !recorded_eve_target_ids(&resolved.lock_key, document)?
                    .is_some_and(|ids| option.adapter_target_ids.iter().any(|id| ids.contains(id)))
                {
                    return Err(ambiguous_installed_source(name));
                }
                declared.insert(name, resolved.lock_key);
                continue;
            }
        }
        if !matches!(
            fact.entry_kind,
            TargetEntryKind::Directory | TargetEntryKind::Symlink | TargetEntryKind::Junction
        ) {
            continue;
        }
        let identity = content_location(fact)?;
        // 同一安装的通用目录和多个 Agent 链接只读取一次。
        let location = directories.entry((name, identity)).or_insert(fact);
        if fact.entry_kind == TargetEntryKind::Directory {
            *location = fact;
        }
    }
    let files = directories
        .values()
        .map(|fact| fact.destination.join_child("SKILL.md"))
        .collect::<Vec<_>>();
    let metadata = read_documents(targets, &files).await?;
    let mut missing = Vec::new();
    let mut unnamed_directories = Vec::new();
    for (((name, _), fact), data) in directories.into_iter().zip(metadata) {
        let path = &data.locator;
        let kind = fact.entry_kind;
        if data.error_code.as_deref() == Some("missing") && kind == TargetEntryKind::Directory {
            missing.push((name, data.locator));
            continue;
        }
        if data.error_code.is_some() {
            // 更新始终保留独立链接。其目标不可读时仍可更新其他已确认的实体目录。
            if check == NameCheck::Update && kind != TargetEntryKind::Directory {
                continue;
            }
            return Err(ambiguous_installed_source(&path.native_path));
        }
        let Some(original_name) = declared_name(&data)? else {
            // 纯正文没有名称可供复核。移除时按内容确认，更新沿用本地修改检查。
            if kind == TargetEntryKind::Directory {
                unnamed_directories.push(ContentManifestTarget {
                    key: fact.key.clone(),
                    location: fact.destination.clone(),
                });
                continue;
            }
            return Err(ambiguous_installed_source(&path.native_path));
        };
        // 只有转换旧摘要时，记录键才可能是目录名。所有实际副本仍须声明同一个原名。
        let matches_legacy_key = check == NameCheck::LegacyProjectKey
            && InstalledSkillResolver::legacy_lock_key(&original_name)? == name;
        if original_name != name && !matches_legacy_key {
            return Err(directory_conflict(
                name,
                &original_name,
                &InstalledSkillResolver::install_dir_name(name)?,
            ));
        }
        if let Some(previous) = declared.get(name) {
            if previous != &original_name {
                return Err(directory_conflict(previous, &original_name, name));
            }
        } else {
            declared.insert(name, original_name);
        }
    }
    // 一个位置已有明确的安装，另一个位置却只剩同名目录时，不能连带清理后者。
    if let Some((_, path)) = missing.iter().find(|(name, _)| declared.contains_key(name)) {
        return Err(ambiguous_installed_source(&path.native_path));
    }
    Ok(unnamed_directories)
}

pub(crate) async fn observe_recorded_skill_placements<T: TargetFactResolver + ?Sized>(
    targets: &T,
    context: &SkillLocationRef,
    skill_name: &str,
    document: &crate::core::lossless_lock::LosslessLockDocument,
    catalog: &AgentSelectionCatalog,
    library_owns: impl Fn(&ResolvedTargetFact) -> bool,
    check: NameCheck,
) -> Result<ResolvedScopeSkillPlacements, AppError> {
    let resolved_identity = InstalledSkillResolver::resolve(skill_name, document)?;
    let install_dir_name = &resolved_identity.install_dir_name;
    // 安装记录按名称保存。即使 Eve 的子目录不同，也不能用同一个目录名区分两份安装。
    if let Some(other) = document
        .keys_for_directory(install_dir_name)
        .iter()
        .find(|key| *key != &resolved_identity.lock_key)
    {
        return Err(directory_conflict(skill_name, other, install_dir_name));
    }
    let mut observed = locate_skill_placements(
        targets,
        context,
        resolved_identity,
        document,
        catalog,
        &library_owns,
    )
    .await?;
    observed.unnamed_directories = verify_skill_directories(
        targets,
        catalog,
        document,
        check,
        observed
            .placements
            .facts()
            .iter()
            .filter(|(_, fact)| !library_owns(fact))
            .map(|(id, fact)| (skill_name, id, fact))
            .collect::<Vec<_>>(),
    )
    .await?;
    Ok(observed)
}

/// 查看正文时只选取归属明确的位置。不同记录可以分别读取各自的 Eve 副本。
pub(crate) async fn readable_skill_locations(
    targets: &impl TargetFactResolver,
    context: &SkillLocationRef,
    skill_name: &str,
    document: &crate::core::lossless_lock::LosslessLockDocument,
    catalog: &AgentSelectionCatalog,
    libraries: &ResolvedLibraryCandidateIndex,
) -> Result<Vec<ResourceLocator>, AppError> {
    let identity = InstalledSkillResolver::resolve(skill_name, document)?;
    let directory =
        crate::application::installed_skill_resolver::SkillDirectoryName::try_from(skill_name)?;
    let observed = locate_skill_placements(targets, context, identity, document, catalog, |fact| {
        libraries.owner(&directory, fact).is_some()
    })
    .await?;
    let placements = observed.describe(catalog, libraries)?;
    let candidates = readable_placements(&placements);
    let mut other_eve = BTreeSet::new();
    if candidates
        .iter()
        .any(|placement| placement.content.uses_eve_payload())
    {
        for key in document.keys_for_directory(&observed.resolved.install_dir_name) {
            if key != skill_name {
                if let Some(ids) = recorded_eve_target_ids(key, document)? {
                    other_eve.extend(ids);
                }
            }
        }
    }
    let mut occupied = BTreeSet::new();
    for option in catalog.options().filter(|option| {
        option
            .adapter_target_ids
            .iter()
            .any(|id| other_eve.contains(id))
    }) {
        let fact = observed
            .placements
            .facts()
            .get(&option.placement.id)
            .ok_or(AppError::StaleTarget)?;
        if fact.entry_kind != TargetEntryKind::Missing {
            occupied.insert(content_location(fact)?);
        }
    }
    let files = candidates
        .iter()
        .map(|candidate| candidate.entry.fact.destination.join_child("SKILL.md"))
        .collect::<Vec<_>>();
    let metadata = read_documents(targets, &files).await?;
    let mut locations = Vec::new();
    for (candidate, data) in candidates.iter().zip(metadata) {
        let fact = &candidate.entry.fact;
        if data.error_code.is_some() || occupied.contains(&content_location(fact)?) {
            continue;
        }
        let matches = if candidate.content.uses_eve_payload() {
            observed.resolved.lock_key == skill_name
        } else {
            declared_name(&data).is_ok_and(|name| name.as_deref() == Some(skill_name))
        };
        if matches {
            locations.push(fact.destination.clone());
        }
    }
    if locations.is_empty() && !candidates.is_empty() {
        return Err(ambiguous_installed_source(skill_name));
    }
    Ok(locations)
}

/// 读取时允许跳过不可用的链接。写入方还需核对所有相关安装的归属。
async fn locate_skill_placements<T: TargetFactResolver + ?Sized>(
    targets: &T,
    context: &SkillLocationRef,
    resolved_identity: ResolvedInstalledSkill,
    document: &crate::core::lossless_lock::LosslessLockDocument,
    catalog: &AgentSelectionCatalog,
    library_owns: impl Fn(&ResolvedTargetFact) -> bool,
) -> Result<ResolvedScopeSkillPlacements, AppError> {
    let standard = catalog.standard();
    if catalog.context() != context {
        return Err(AppError::StaleContext);
    }
    let skill_name = &resolved_identity.skill_name;
    let install_dir_name = &resolved_identity.install_dir_name;
    let mut destinations = vec![standard.root.join_child(install_dir_name)];
    let mut placement_ids = vec![DirectoryPlacementId::Standard];
    let recorded_eve = if matches!(
        context.scope,
        crate::environment::types::SkillLocation::Project { .. }
    ) {
        recorded_eve_target_ids(&resolved_identity.lock_key, document)?
    } else {
        None
    };
    let mut single_files = Vec::new();
    let mut unrecorded_eve = Vec::new();
    if let Some(ids) = &recorded_eve {
        for id in ids {
            let roots = catalog
                .options()
                .filter(|option| option.adapter_target_ids.contains(id))
                .map(|option| &option.placement.physical_key)
                .collect::<BTreeSet<_>>();
            if roots.len() > 1 {
                return Err(ambiguous_installed_source(skill_name));
            }
        }
    }
    for option in catalog.options() {
        if option.placement.content.uses_eve_payload() {
            if recorded_eve
                .as_ref()
                .is_some_and(|ids| option.adapter_target_ids.iter().any(|id| ids.contains(id)))
            {
                single_files.extend(
                    eve_single_files(&option.placement.root, skill_name, install_dir_name)
                        .into_iter()
                        .map(|file| (destinations.len(), file)),
                );
            } else {
                unrecorded_eve.push(destinations.len());
            }
        }
        destinations.push(option.placement.root.join_child(install_dir_name));
        placement_ids.push(option.placement.id.clone());
    }
    destinations.extend(single_files.iter().map(|(_, path)| path.clone()));
    let mut resolved = targets.resolve(context, &destinations, None).await?;
    if resolved.len() != destinations.len() || resolved.is_empty() {
        return Err(AppError::StaleTarget);
    }
    let mut legacy = crate::application::skill_paths::LegacyDirectories::default();
    for (index, id) in placement_ids.iter().enumerate() {
        let root = match id {
            DirectoryPlacementId::Standard => &standard.root,
            DirectoryPlacementId::Option(id) => {
                &catalog
                    .option(id)
                    .ok_or(AppError::StaleTarget)?
                    .placement
                    .root
            }
        };
        legacy.add(
            index,
            root,
            skill_name,
            legacy_owner(skill_name, id, catalog, document)?,
        );
    }
    let alternatives = legacy.select(targets, &mut resolved, None).await?;
    let mut additional_observations = resolved[placement_ids.len()..].to_vec();
    for ((directory_index, _), file) in single_files.iter().zip(&additional_observations) {
        if file.entry_kind != TargetEntryKind::Missing
            && resolved[*directory_index].entry_kind != TargetEntryKind::Missing
        {
            return Err(ambiguous_installed_source(&file.destination.native_path));
        }
        reject_eve_single_file(file)?;
    }
    // 未记录的空位置不参与更新选择。确认前被占用时，原预览也应失效。
    additional_observations.extend(
        unrecorded_eve
            .into_iter()
            .map(|index| &resolved[index])
            .filter(|fact| fact.entry_kind == TargetEntryKind::Missing)
            .cloned(),
    );
    additional_observations.extend(alternatives.observations);
    let placement_facts = placement_ids
        .into_iter()
        .zip(resolved.iter().cloned())
        .collect::<BTreeMap<_, _>>();
    let other = alternatives.other_owners.get(skill_name);
    let resolved = resolved_identity.at_observed_targets(
        document,
        placement_facts.values(),
        other,
        library_owns,
    )?;
    Ok(ResolvedScopeSkillPlacements {
        resolved,
        placements: ScopeSkillPlacementSet::new(context.clone(), placement_facts),
        additional_observations,
        recorded_eve_targets: recorded_eve,
        unnamed_directories: Vec::new(),
        other_legacy_documents: alternatives.other_documents,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::agent_selection::build_agent_selection_catalog;
    use crate::application::installed_skill_payload::InstalledSkillPayloadAcquirer;
    use crate::application::mutation::plan::RuntimeRevisions;
    use crate::application::payload_session::{PayloadSessionLimits, PayloadSessionManager};
    use crate::core::agent_definition::AgentId;
    use crate::core::agent_definition::{
        AgentAdapter, AgentDefinition, AgentSource, DetectionSpec, PathSpec, ScopeDefinition,
    };
    use crate::core::lossless_lock::{LockSchema, LosslessLockDocument};
    use crate::environment::agent_environment::{
        AgentRuntimeSnapshot, DetectionState, ResolvedAgent, ResolvedAgentScope,
    };
    use crate::environment::context_resolver::ResolvedContext;
    use crate::environment::planning::{ResolvedTargetFact, TargetEntryKind};
    use crate::environment::runtime::{
        EntryFingerprint, ExecutionBackend, PhysicalParentIdentity, PhysicalTargetKey,
    };
    use crate::environment::types::{
        EnvironmentRef, EnvironmentStatus, ResourceLocator, SkillLocation, SkillLocationRef,
    };
    use crate::environment::wsl::WslRuntime;
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::Arc;
    use tempfile::tempdir;

    #[derive(Clone)]
    struct PathTargets;

    impl TargetFactResolver for PathTargets {
        fn read_skill_metadata<'a>(
            &'a self,
            documents: &'a [ResourceLocator],
        ) -> crate::environment::planning::TargetFactFuture<
            'a,
            Result<Vec<crate::environment::inspection::RawSkillMetadata>, AppError>,
        > {
            Box::pin(async move {
                Ok(documents
                    .iter()
                    .map(|locator| crate::environment::inspection::RawSkillMetadata {
                        locator: locator.clone(),
                        bytes: b"---\nname: demo\ndescription: sample\n---\n".to_vec(),
                        truncated: false,
                        error_code: None,
                    })
                    .collect())
            })
        }

        fn resolve<'a>(
            &'a self,
            _context: &'a SkillLocationRef,
            logical_destinations: &'a [ResourceLocator],
            _cancellation: Option<crate::core::mutation::CancellationSignal>,
        ) -> crate::environment::planning::TargetFactFuture<
            'a,
            Result<Vec<ResolvedTargetFact>, AppError>,
        > {
            Box::pin(async move {
                Ok(logical_destinations
                    .iter()
                    .map(|destination| {
                        let name = Path::new(&destination.native_path)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("target");
                        let has_component = |expected: &str| {
                            Path::new(&destination.native_path)
                                .components()
                                .any(|component| component.as_os_str() == expected)
                        };
                        let inode = if has_component("shared") {
                            2
                        } else if has_component("eve") {
                            3
                        } else {
                            1
                        };
                        ResolvedTargetFact {
                            key: PhysicalTargetKey {
                                backend: if cfg!(windows) {
                                    ExecutionBackend::NativeWindows
                                } else {
                                    ExecutionBackend::NativeUnix
                                },
                                physical_parent: if cfg!(windows) {
                                    PhysicalParentIdentity::Windows {
                                        volume_serial: 1,
                                        file_id: u128::from(inode),
                                    }
                                } else {
                                    PhysicalParentIdentity::Unix { device: 1, inode }
                                },
                                normalized_final_child_name: name.to_string(),
                            },
                            destination: destination.clone(),
                            storage_access: crate::environment::types::StorageAccess::Native,
                            fingerprint: EntryFingerprint(format!("entry-v1-{name}")),
                            entry_kind: TargetEntryKind::Directory,
                            link_target: None,
                            link_target_identity: None,
                        }
                    })
                    .collect())
            })
        }
    }

    fn observer_facts() -> ScopePlanningSnapshot {
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Global,
        };
        let locator = |path: &str| ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string(),
        };
        ScopePlanningSnapshot {
            resolved_context: ResolvedContext {
                context,
                project: None,
                home: locator("/scope"),
                skill_root: locator("/scope/.agents/skills"),
                lock: locator("/scope/.agents/.skill-lock.json"),
            },
            agent_runtime: AgentRuntimeSnapshot {
                registry_revision: "registry-1".to_string(),
                environment_revision: "environment-1".to_string(),
                environment: EnvironmentRef::Native,
                availability: EnvironmentStatus::Available,
                project_path: None,
                agents: BTreeMap::new(),
            },
            revisions: RuntimeRevisions {
                registry: "registry-1".to_string(),
                environment: "environment-1".to_string(),
                context: crate::environment::runtime::ContextSnapshotRevision::parse("context-1")
                    .unwrap(),
            },
            lock_schema: LockSchema::Global,
            lock_document: LosslessLockDocument::empty(LockSchema::Global),
            eve_targets: Vec::new(),
        }
    }

    fn observed_agent(
        id: &str,
        display_name: &str,
        adapter: AgentAdapter,
        private_path: Option<&str>,
    ) -> (AgentId, ResolvedAgent) {
        let id = AgentId::parse(id).unwrap();
        let scope_definition = ScopeDefinition {
            enabled: true,
            reads_standard: false,
            private_path: private_path.map(PathSpec::home),
        };
        let resolved_scope = ResolvedAgentScope {
            enabled: true,
            reads_standard: false,
            standard_path: Some("/scope/.agents/skills".to_string()),
            private_path: private_path.map(str::to_string),
            read_paths: private_path.into_iter().map(str::to_string).collect(),
            standard_presence: None,
            private_presence: None,
            legacy_paths: Vec::new(),
        };
        (
            id.clone(),
            ResolvedAgent {
                definition: AgentDefinition {
                    id,
                    display_name: display_name.to_string(),
                    source: AgentSource::Builtin,
                    aliases: Vec::new(),
                    global: scope_definition,
                    project: ScopeDefinition {
                        enabled: false,
                        reads_standard: false,
                        private_path: None,
                    },
                    detection: DetectionSpec::AnyPathExists {
                        paths: vec![PathSpec::home(".agent")],
                    },
                    legacy_paths: Vec::new(),
                    adapter,
                },
                detection: DetectionState::Detected,
                detection_reason: None,
                global: resolved_scope,
                project: ResolvedAgentScope {
                    enabled: false,
                    reads_standard: false,
                    standard_path: None,
                    private_path: None,
                    read_paths: Vec::new(),
                    standard_presence: None,
                    private_presence: None,
                    legacy_paths: Vec::new(),
                },
            },
        )
    }

    #[tokio::test]
    async fn direct_placement_includes_readers_of_leaf_links() {
        let temp = tempdir().unwrap();
        let direct_root = temp.path().join("direct");
        let linked_root = temp.path().join("linked");
        std::fs::create_dir_all(direct_root.join("demo")).unwrap();
        std::fs::create_dir_all(&linked_root).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(direct_root.join("demo"), linked_root.join("demo")).unwrap();
        #[cfg(windows)]
        junction::create(direct_root.join("demo"), linked_root.join("demo")).unwrap();
        let mut facts = observer_facts();
        facts.resolved_context.home.native_path = temp.path().to_string_lossy().into_owned();
        facts.resolved_context.skill_root.native_path =
            temp.path().join("standard").to_string_lossy().into_owned();
        facts.agent_runtime.agents = [
            observed_agent(
                "direct",
                "Direct",
                AgentAdapter::Standard,
                direct_root.to_str(),
            ),
            observed_agent(
                "linked",
                "Linked",
                AgentAdapter::Standard,
                linked_root.to_str(),
            ),
        ]
        .into();
        let context = &facts.resolved_context.context;
        let targets = crate::environment::planning::RuntimeTargetFactResolver::new(Arc::new(
            WslRuntime::default(),
        ));
        let catalog = build_agent_selection_catalog(
            context,
            &facts.agent_runtime,
            &[],
            &facts.resolved_context.skill_root,
            &targets,
        )
        .await
        .unwrap();
        let libraries =
            crate::native_workflow_integration_support::update_library_repository(temp.path());
        let known = ResolvedLibraryCandidateIndex::load_known(
            libraries.as_ref(),
            &targets,
            &context.environment,
            &["demo".try_into().unwrap()].into(),
        )
        .await
        .unwrap();
        let observed = observe_scope_skill_placements(
            &targets,
            context,
            "demo",
            &facts,
            &catalog,
            NameCheck::Exact,
            |_| false,
        )
        .await
        .unwrap();
        let placements = observed.describe(&catalog, &known).unwrap();
        let candidates = readable_placements(&placements);
        let direct = candidates.first().unwrap();
        assert_eq!(
            direct
                .entry
                .public
                .readers
                .iter()
                .map(|r| r.agent_id.as_str())
                .collect::<BTreeSet<_>>(),
            ["direct", "linked"].into()
        );
        assert_eq!(
            placements
                .iter()
                .filter(|p| p.is_direct_directory())
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn catalog_observation_reuses_shared_overlap_and_eve_placements() {
        let mut facts = observer_facts();
        let (eve_id, eve) = observed_agent("eve", "Eve", AgentAdapter::Eve, None);
        facts.agent_runtime.agents = [
            observed_agent(
                "shared-a",
                "Shared A",
                AgentAdapter::Standard,
                Some("/scope/shared/skills"),
            ),
            observed_agent(
                "shared-b",
                "Shared B",
                AgentAdapter::Standard,
                Some("/scope/shared/skills"),
            ),
            observed_agent(
                "overlap",
                "Overlap",
                AgentAdapter::Standard,
                Some("/scope/.agents/skills"),
            ),
            (eve_id.clone(), eve),
        ]
        .into_iter()
        .collect();
        facts.eve_targets = vec![crate::models::InstallTargetInfo {
            target_id: "eve:root".to_string(),
            agent: eve_id,
            display_name: "Eve (root)".to_string(),
            subagent: None,
            path: "/scope/eve/skills".to_string(),
        }];
        let context = facts.resolved_context.context.clone();
        let targets = PathTargets;
        let catalog = build_agent_selection_catalog(
            &context,
            &facts.agent_runtime,
            &facts.eve_targets,
            &facts.resolved_context.skill_root,
            &targets,
        )
        .await
        .unwrap();
        let observer = ScopeSkillPlacementResolver::new(targets);

        let observed = observer
            .observe(&context, "demo", &facts, &catalog, &[])
            .await
            .unwrap();
        assert_eq!(observed.placements.facts().len(), 3);
        assert!(observed
            .placements
            .facts()
            .contains_key(&DirectoryPlacementId::Standard));
    }

    #[tokio::test]
    async fn observation_rejects_catalog_from_another_scope_in_the_same_environment() {
        let facts = observer_facts();
        let global = facts.resolved_context.context.clone();
        let targets = PathTargets;
        let catalog = build_agent_selection_catalog(
            &global,
            &facts.agent_runtime,
            &facts.eve_targets,
            &facts.resolved_context.skill_root,
            &targets,
        )
        .await
        .unwrap();
        let project = SkillLocationRef {
            environment: global.environment.clone(),
            scope: SkillLocation::Project {
                project_id: "another-project".to_string(),
            },
        };
        let observer = ScopeSkillPlacementResolver::new(targets);

        assert!(matches!(
            observer
                .observe(&project, "demo", &facts, &catalog, &[])
                .await,
            Err(AppError::StaleContext)
        ));
    }

    #[tokio::test]
    async fn installed_canonical_acquisition_keeps_the_complete_directory_payload() {
        let temp = tempdir().unwrap();
        let standard = temp.path().join("demo");
        std::fs::create_dir_all(standard.join("scripts")).unwrap();
        std::fs::write(
            standard.join("SKILL.md"),
            b"---\nname: demo\ndescription: Demo\n---\nbody",
        )
        .unwrap();
        std::fs::write(standard.join("scripts/run.sh"), b"#!/bin/sh\n").unwrap();
        let manager = Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000_000,
            },
            || 1_000,
        ));
        let acquirer = InstalledSkillPayloadAcquirer::new(
            Arc::clone(&manager),
            Arc::new(WslRuntime::default()),
        );
        let context = crate::environment::types::SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: crate::environment::types::SkillLocation::Global,
        };
        let canonical_fact = fact(
            "demo",
            standard.to_string_lossy().as_ref(),
            TargetEntryKind::Directory,
            None,
        );

        let handle = acquirer
            .acquire(&context, "demo", &canonical_fact)
            .await
            .unwrap();
        let payload = manager
            .pin_verified(&handle)
            .await
            .unwrap()
            .load_payload()
            .await
            .unwrap();

        assert!(payload
            .entries
            .iter()
            .any(|entry| entry.relative_path == "scripts/run.sh"));
    }

    fn fact(
        name: &str,
        path: &str,
        entry_kind: TargetEntryKind,
        link_target: Option<&str>,
    ) -> ResolvedTargetFact {
        let destination = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string(),
        };
        ResolvedTargetFact {
            key: PhysicalTargetKey {
                backend: if cfg!(windows) {
                    ExecutionBackend::NativeWindows
                } else {
                    ExecutionBackend::NativeUnix
                },
                physical_parent: if cfg!(windows) {
                    PhysicalParentIdentity::Windows {
                        volume_serial: 1,
                        file_id: if name == "copy" { 2 } else { 3 },
                    }
                } else {
                    PhysicalParentIdentity::Unix {
                        device: 1,
                        inode: if name == "copy" { 2 } else { 3 },
                    }
                },
                normalized_final_child_name: name.to_string(),
            },
            link_target_identity: link_target.and_then(|raw| {
                crate::environment::planning::resolve_link_target_identity(&destination, raw)
            }),
            destination,
            storage_access: crate::environment::types::StorageAccess::Native,
            fingerprint: EntryFingerprint(format!("entry-v1-{name}")),
            entry_kind,
            link_target: link_target.map(str::to_string),
        }
    }
}
