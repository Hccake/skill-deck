use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use uuid::Uuid;

use crate::core::skill_payload::{verify_skill_payload_integrity, PayloadEntryKind, SkillPayload};
use crate::environment::content_manifest::ContentManifestHash;
use crate::environment::native::content_manifest::read_directory;
use crate::environment::native::tree::{
    inspect_entry_no_follow, physical_parent_identity, project_target, remove_entry_no_follow,
    NativeEntryKind,
};
use crate::environment::recovery::RecoveryExpectedEntryState;
use crate::environment::runtime::{EntryFingerprint, ExecutionBackend, PhysicalTargetKey};
use crate::error::AppError;

#[derive(Debug, Clone)]
pub enum NativeEntryAction {
    Keep,
    Materialize { payload: Arc<SkillPayload> },
    Symlink { target: PathBuf },
    Remove,
}

#[derive(Debug, Clone)]
pub struct NativeEntryIntent {
    pub target: PhysicalTargetKey,
    pub destination: PathBuf,
    pub expected_fingerprint: EntryFingerprint,
    pub expected_content_manifest_hash: Option<ContentManifestHash>,
    pub action: NativeEntryAction,
}

#[derive(Debug, Clone)]
struct StagedEntry {
    intent: NativeEntryIntent,
    parent_identity: crate::environment::runtime::PhysicalParentIdentity,
    staged_path: Option<PathBuf>,
    backup_path: PathBuf,
    backup_created: bool,
    installed: Option<EntryFingerprint>,
}

#[derive(Debug, Clone)]
pub struct NativeEntrySet {
    entries: Vec<StagedEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRecoveryPath {
    pub target: PhysicalTargetKey,
    pub destination: PathBuf,
    pub backup: PathBuf,
    pub expected_state: RecoveryExpectedEntryState,
    pub original_fingerprint: EntryFingerprint,
}

pub fn stage_entry_set(intents: &[NativeEntryIntent]) -> Result<NativeEntrySet, AppError> {
    preflight_initial_intents(intents)?;
    let mut entries = Vec::with_capacity(intents.len());
    for intent in intents {
        match stage_one(intent) {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                cleanup_staged(&mut entries);
                return Err(error);
            }
        }
    }
    Ok(NativeEntrySet { entries })
}

fn stage_one(intent: &NativeEntryIntent) -> Result<StagedEntry, AppError> {
    let parent = intent
        .destination
        .parent()
        .ok_or_else(|| unsafe_destination(&intent.destination))?;
    let parent_identity = if matches!(intent.action, NativeEntryAction::Keep) {
        intent.target.physical_parent.clone()
    } else {
        fs::create_dir_all(parent)?;
        physical_parent_identity(parent)?
    };
    let backup_path = unique_sibling(&intent.destination, "backup")?;
    let staged_path = match &intent.action {
        NativeEntryAction::Keep => None,
        NativeEntryAction::Materialize { payload } => {
            let stage = unique_sibling(&intent.destination, "stage")?;
            if let Err(error) = materialize_payload(payload, &stage) {
                let _ = remove_entry_no_follow(&stage);
                return Err(error);
            }
            Some(stage)
        }
        NativeEntryAction::Symlink { target } => {
            let stage = unique_sibling(&intent.destination, "stage")?;
            if let Err(error) = create_directory_link(target, &stage) {
                let _ = remove_entry_no_follow(&stage);
                return Err(error);
            }
            Some(stage)
        }
        NativeEntryAction::Remove => None,
    };
    Ok(StagedEntry {
        intent: intent.clone(),
        parent_identity,
        staged_path,
        backup_path,
        backup_created: false,
        installed: None,
    })
}

pub fn preflight_entry_writes(intents: &[NativeEntryIntent]) -> Result<(), AppError> {
    preflight_initial_intents(intents)?;
    for intent in intents {
        if matches!(intent.action, NativeEntryAction::Keep) {
            continue;
        }
        let mut parent = intent
            .destination
            .parent()
            .ok_or_else(|| unsafe_destination(&intent.destination))?;
        while matches!(fs::symlink_metadata(parent), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            parent = parent
                .parent()
                .ok_or_else(|| unsafe_destination(&intent.destination))?;
        }
        if !fs::metadata(parent).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(unsafe_destination(&intent.destination));
        }
        let probe = parent.join(format!(".skill-deck-preflight-{}", Uuid::new_v4().simple()));
        let renamed = parent.join(format!(
            ".skill-deck-preflight-renamed-{}",
            Uuid::new_v4().simple()
        ));
        let result = (|| {
            match &intent.action {
                NativeEntryAction::Symlink { target } => {
                    create_directory_link(target, &probe)?;
                }
                NativeEntryAction::Keep => unreachable!(),
                NativeEntryAction::Materialize { .. } | NativeEntryAction::Remove => {
                    fs::create_dir(&probe)?;
                }
            }
            fs::rename(&probe, &renamed)?;
            remove_entry_no_follow(&renamed)
        })();
        if result.is_err() {
            let _ = remove_entry_no_follow(&probe);
            let _ = remove_entry_no_follow(&renamed);
        }
        result?;
    }
    Ok(())
}

pub fn planned_recovery_paths(entries: &NativeEntrySet) -> Vec<NativeRecoveryPath> {
    entries
        .entries
        .iter()
        .filter(|entry| !matches!(entry.intent.action, NativeEntryAction::Keep))
        .map(|entry| NativeRecoveryPath {
            target: entry.intent.target.clone(),
            destination: entry.intent.destination.clone(),
            backup: entry.backup_path.clone(),
            expected_state: match entry.intent.action {
                NativeEntryAction::Remove => RecoveryExpectedEntryState::Missing,
                NativeEntryAction::Materialize { .. } | NativeEntryAction::Symlink { .. } => {
                    RecoveryExpectedEntryState::Present
                }
                NativeEntryAction::Keep => unreachable!("Keep entries are filtered"),
            },
            original_fingerprint: entry.intent.expected_fingerprint.clone(),
        })
        .collect()
}

pub fn swap_entry_set(entries: &mut NativeEntrySet) -> Result<(), AppError> {
    recheck_entry_set(entries)?;

    for index in 0..entries.entries.len() {
        let result = swap_one(&mut entries.entries[index]);
        if let Err(primary) = result {
            if let Err(restore) = restore_entry_set(entries) {
                return Err(AppError::RestoreFailed {
                    message: format!("{primary}; {restore}"),
                });
            }
            return Err(primary);
        }
    }
    Ok(())
}

pub fn recheck_entry_set(entries: &NativeEntrySet) -> Result<(), AppError> {
    for entry in &entries.entries {
        let parent = entry
            .intent
            .destination
            .parent()
            .ok_or_else(|| unsafe_destination(&entry.intent.destination))?;
        let target_is_current = if matches!(entry.intent.action, NativeEntryAction::Keep) {
            matches_projected_target(&entry.intent)?
        } else {
            physical_parent_identity(parent)? == entry.parent_identity
        };
        if !target_is_current
            || inspect_entry_no_follow(&entry.intent.destination)?.fingerprint
                != entry.intent.expected_fingerprint
        {
            return Err(AppError::StaleTarget);
        }
        if let Some(expected) = &entry.intent.expected_content_manifest_hash {
            let actual =
                read_directory(&entry.intent.destination).map_err(|_| AppError::StaleTarget)?;
            if actual.hash() != expected {
                return Err(AppError::StaleTarget);
            }
        }
        if !matches!(entry.intent.action, NativeEntryAction::Keep)
            && inspect_entry_no_follow(&entry.backup_path)?.kind != NativeEntryKind::Missing
        {
            return Err(AppError::StaleTarget);
        }
        verify_staged_action(&entry.intent.action, entry.staged_path.as_deref())?;
        if !matches!(entry.intent.action, NativeEntryAction::Keep) {
            preflight_atomic_replace(parent)?;
        }
    }
    Ok(())
}

fn checked_destination(
    entry: &StagedEntry,
) -> Result<crate::environment::native::tree::NativeEntryInspection, AppError> {
    let current = inspect_entry_no_follow(&entry.intent.destination)?;
    if matches!(entry.intent.action, NativeEntryAction::Keep) {
        return Ok(current);
    }
    let destination = &entry.intent.destination;
    let parent = destination
        .parent()
        .ok_or_else(|| unsafe_destination(destination))?;
    if physical_parent_identity(parent)? != entry.parent_identity
        || (entry.backup_created
            && inspect_entry_no_follow(&entry.backup_path)?.fingerprint
                != entry.intent.expected_fingerprint)
    {
        return Err(AppError::StaleTarget);
    }
    if entry
        .installed
        .as_ref()
        .is_some_and(|id| current.fingerprint != *id)
    {
        return Err(AppError::StaleTarget);
    }
    Ok(current)
}

pub fn verify_entry_set(entries: &NativeEntrySet) -> Result<(), AppError> {
    for entry in &entries.entries {
        let inspected = checked_destination(entry)?;
        let valid = match &entry.intent.action {
            NativeEntryAction::Keep => {
                inspected.fingerprint == entry.intent.expected_fingerprint
                    && entry
                        .intent
                        .expected_content_manifest_hash
                        .as_ref()
                        .is_none_or(|expected| {
                            read_directory(&entry.intent.destination)
                                .is_ok_and(|actual| actual.hash() == expected)
                        })
            }
            NativeEntryAction::Materialize { payload } => {
                verify_materialized_payload(payload, &entry.intent.destination).is_ok()
            }
            NativeEntryAction::Symlink { target } => {
                matches!(
                    inspected.kind,
                    NativeEntryKind::Symlink | NativeEntryKind::ReparsePoint
                ) && fs::canonicalize(&entry.intent.destination).is_ok_and(|actual| {
                    fs::canonicalize(target).is_ok_and(|expected| actual == expected)
                })
            }
            NativeEntryAction::Remove => inspected.kind == NativeEntryKind::Missing,
        };
        if !valid {
            return Err(AppError::ExecutionFailed {
                message: "native entry verification failed".to_string(),
            });
        }
    }
    Ok(())
}

pub fn restore_entry_set(entries: &mut NativeEntrySet) -> Result<(), AppError> {
    // 先核对整组，避免回退一半才发现其他目录已被外部改写。
    for entry in &entries.entries {
        if entry.installed.is_none() && !entry.backup_created {
            continue;
        }
        let current = checked_destination(entry)?;
        match &entry.installed {
            Some(_) => {
                verify_staged_action(&entry.intent.action, Some(&entry.intent.destination))?;
            }
            None if current.kind == NativeEntryKind::Missing => {}
            _ => return Err(AppError::StaleTarget),
        }
    }
    for entry in entries.entries.iter_mut().rev() {
        if entry.installed.is_some() {
            remove_entry_no_follow(&entry.intent.destination)?;
            entry.installed = None;
        }
        if entry.backup_created {
            fs::rename(&entry.backup_path, &entry.intent.destination)?;
            entry.backup_created = false;
        }
    }
    Ok(())
}

pub fn cleanup_entry_set(entries: NativeEntrySet) -> Result<Vec<String>, AppError> {
    let mut warnings = Vec::new();
    for entry in entries.entries {
        let mut paths = entry.staged_path.into_iter().collect::<Vec<_>>();
        if entry.backup_created {
            paths.push(entry.backup_path);
        }
        for path in paths {
            if let Err(error) = remove_entry_no_follow(&path) {
                warnings.push(format!("{}: {error}", path.display()));
            }
        }
    }
    Ok(warnings)
}

fn preflight_initial_intents(intents: &[NativeEntryIntent]) -> Result<(), AppError> {
    let mut keys = BTreeSet::new();
    for intent in intents {
        if !keys.insert(intent.target.clone()) {
            return Err(AppError::StaleTarget);
        }
        if !matches_projected_target(intent)? {
            return Err(AppError::StaleTarget);
        }
        if inspect_entry_no_follow(&intent.destination)?.fingerprint != intent.expected_fingerprint
        {
            return Err(AppError::StaleTarget);
        }
    }
    Ok(())
}

fn matches_projected_target(intent: &NativeEntryIntent) -> Result<bool, AppError> {
    let expected = &intent.target;
    let projection = project_target(&intent.destination, expected.backend.clone())?;
    if projection.physical_destination != intent.destination {
        return Err(AppError::StaleTarget);
    }
    if projection.key == *expected {
        return Ok(true);
    }
    // 同批前一项可能已创建公共父目录。仍须从预览时的祖先核对完整相对路径。
    let depth = expected.normalized_final_child_name.split('/').count();
    if depth <= 1
        || projection
            .key
            .normalized_final_child_name
            .split('/')
            .count()
            >= depth
    {
        return Ok(false);
    }
    let ancestor = intent
        .destination
        .ancestors()
        .nth(depth)
        .ok_or(AppError::StaleTarget)?;
    let relative = intent
        .destination
        .strip_prefix(ancestor)
        .map_err(|_| AppError::StaleTarget)?;
    let original = crate::environment::runtime::projected_physical_target_key(
        expected.backend.clone(),
        physical_parent_identity(ancestor)?,
        relative.iter().map(|part| part.to_string_lossy()),
        !matches!(expected.backend, ExecutionBackend::NativeWindows),
    )?;
    Ok(original == *expected)
}

fn unsafe_destination(destination: &Path) -> AppError {
    AppError::UnsafePath {
        path: destination.to_string_lossy().into_owned(),
        reason: "destination has no safe existing ancestor".to_string(),
    }
}

fn swap_one(entry: &mut StagedEntry) -> Result<(), AppError> {
    if matches!(entry.intent.action, NativeEntryAction::Keep) {
        return Ok(());
    }
    if inspect_entry_no_follow(&entry.intent.destination)?.kind != NativeEntryKind::Missing {
        fs::rename(&entry.intent.destination, &entry.backup_path)?;
        entry.backup_created = true;
    }
    if let Some(stage) = &entry.staged_path {
        let fingerprint = inspect_entry_no_follow(stage)?.fingerprint;
        fs::rename(stage, &entry.intent.destination)?;
        entry.staged_path = None;
        entry.installed = Some(fingerprint);
    }
    Ok(())
}

pub(crate) fn materialize_payload(
    payload: &SkillPayload,
    destination: &Path,
) -> Result<(), AppError> {
    verify_skill_payload_integrity(payload)?;
    fs::create_dir(destination)?;
    for entry in &payload.entries {
        let path = destination.join(&entry.relative_path);
        match entry.kind {
            PayloadEntryKind::Directory => fs::create_dir_all(&path)?,
            PayloadEntryKind::File => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let blob_id = entry.blob_id.as_deref().ok_or(AppError::StalePayload)?;
                fs::write(
                    &path,
                    payload.blobs.get(blob_id).ok_or(AppError::StalePayload)?,
                )?;
                set_executable(&path, entry.executable)?;
            }
        }
    }
    Ok(())
}

fn verify_staged_action(action: &NativeEntryAction, path: Option<&Path>) -> Result<(), AppError> {
    match (action, path) {
        (NativeEntryAction::Materialize { payload }, Some(stage)) => {
            verify_materialized_payload(payload, stage)
        }
        (NativeEntryAction::Symlink { target }, Some(stage)) => {
            let kind = inspect_entry_no_follow(stage)?.kind;
            if !matches!(
                kind,
                NativeEntryKind::Symlink | NativeEntryKind::ReparsePoint
            ) || !staged_directory_link_matches(stage, target)?
            {
                return Err(stage_preflight_failed(stage, "staged link target mismatch"));
            }
            Ok(())
        }
        (NativeEntryAction::Keep | NativeEntryAction::Remove, None) => Ok(()),
        _ => Err(AppError::StaleTarget),
    }
}

pub(crate) fn verify_materialized_payload(
    payload: &SkillPayload,
    stage: &Path,
) -> Result<(), AppError> {
    verify_skill_payload_integrity(payload)?;
    let metadata = fs::symlink_metadata(stage)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(stage_preflight_failed(
            stage,
            "staged payload root is not a directory",
        ));
    }

    let expected = payload
        .entries
        .iter()
        .map(|entry| (PathBuf::from(&entry.relative_path), entry))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut pending = vec![stage.to_path_buf()];
    let mut actual = BTreeSet::new();
    while let Some(directory) = pending.pop() {
        for child in fs::read_dir(&directory)? {
            let child = child?;
            let path = child.path();
            let relative = path
                .strip_prefix(stage)
                .map_err(|_| stage_preflight_failed(&path, "staged path escaped payload root"))?
                .to_path_buf();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() || !actual.insert(relative.clone()) {
                return Err(stage_preflight_failed(&path, "unexpected staged entry"));
            }
            let Some(manifest_entry) = expected.get(&relative) else {
                return Err(stage_preflight_failed(
                    &path,
                    "entry is absent from manifest",
                ));
            };
            match manifest_entry.kind {
                PayloadEntryKind::Directory if metadata.is_dir() => pending.push(path),
                PayloadEntryKind::File if metadata.is_file() => {
                    let blob_id = manifest_entry
                        .blob_id
                        .as_deref()
                        .ok_or(AppError::StalePayload)?;
                    let expected_blob = payload.blobs.get(blob_id).ok_or(AppError::StalePayload)?;
                    if metadata.len() != manifest_entry.size || fs::read(&path)? != *expected_blob {
                        return Err(stage_preflight_failed(
                            &path,
                            "staged file content mismatch",
                        ));
                    }
                    verify_executable_mode(&path, manifest_entry.executable)?;
                }
                _ => return Err(stage_preflight_failed(&path, "staged entry type mismatch")),
            }
        }
    }
    if actual.len() != expected.len() {
        return Err(stage_preflight_failed(stage, "staged tree is incomplete"));
    }
    Ok(())
}

fn preflight_atomic_replace(parent: &Path) -> Result<(), AppError> {
    let probe = unique_sibling(&parent.join("skill-deck-probe"), "probe")?;
    let renamed = unique_sibling(&parent.join("skill-deck-probe"), "probe-renamed")?;
    fs::create_dir(&probe)?;
    fs::write(probe.join(".skill-deck-owner"), b"stage-preflight-v1\n")?;
    let result = fs::rename(&probe, &renamed).and_then(|_| fs::rename(&renamed, &probe));
    let cleanup_result =
        remove_entry_no_follow(&probe).or_else(|_| remove_entry_no_follow(&renamed));
    result?;
    cleanup_result?;
    Ok(())
}

#[cfg(unix)]
fn verify_executable_mode(path: &Path, expected: bool) -> Result<(), AppError> {
    use std::os::unix::fs::PermissionsExt;
    let executable = fs::metadata(path)?.permissions().mode() & 0o111 != 0;
    if executable != expected {
        return Err(stage_preflight_failed(
            path,
            "staged executable mode mismatch",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_executable_mode(_path: &Path, _expected: bool) -> Result<(), AppError> {
    Ok(())
}

fn stage_preflight_failed(path: &Path, reason: &str) -> AppError {
    AppError::ExecutionFailed {
        message: format!(
            "native stage preflight failed for {}: {reason}",
            path.display()
        ),
    }
}

fn unique_sibling(destination: &Path, kind: &str) -> Result<PathBuf, AppError> {
    let parent = destination.parent().ok_or_else(|| AppError::UnsafePath {
        path: destination.to_string_lossy().into_owned(),
        reason: "destination has no parent".to_string(),
    })?;
    for _ in 0..8 {
        let candidate = parent.join(format!(".skill-deck-{kind}-{}", Uuid::new_v4().simple()));
        match fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Err(error) => return Err(error.into()),
            Ok(_) => continue,
        }
    }
    Err(AppError::ExecutionFailed {
        message: "failed to allocate native staging entry".to_string(),
    })
}

#[cfg(unix)]
fn create_directory_link(target: &Path, link: &Path) -> Result<(), AppError> {
    use std::os::unix::fs::symlink;

    let parent = link.parent().ok_or_else(|| AppError::UnsafePath {
        path: link.to_string_lossy().into_owned(),
        reason: "link has no parent".to_string(),
    })?;
    symlink(unix_link_target(parent, target), link)?;
    Ok(())
}

#[cfg(unix)]
fn staged_directory_link_matches(link: &Path, target: &Path) -> Result<bool, AppError> {
    let parent = link.parent().ok_or_else(|| AppError::UnsafePath {
        path: link.to_string_lossy().into_owned(),
        reason: "link has no parent".to_string(),
    })?;
    Ok(fs::read_link(link)? == unix_link_target(parent, target))
}

#[cfg(unix)]
fn unix_link_target(parent: &Path, target: &Path) -> PathBuf {
    relative_path(parent, target).unwrap_or_else(|| target.to_path_buf())
}

#[cfg(windows)]
fn create_directory_link(target: &Path, link: &Path) -> Result<(), AppError> {
    if junction::create(target, link).is_ok() {
        return Ok(());
    }
    std::os::windows::fs::symlink_dir(target, link)?;
    Ok(())
}

#[cfg(windows)]
fn staged_directory_link_matches(link: &Path, target: &Path) -> Result<bool, AppError> {
    if target.exists() {
        return Ok(fs::canonicalize(link)? == fs::canonicalize(target)?);
    }
    let actual = fs::read_link(link)?;
    Ok(normalized_windows_link_target(&actual) == normalized_windows_link_target(target))
}

#[cfg(windows)]
fn normalized_windows_link_target(path: &Path) -> String {
    let mut value = path.to_string_lossy().replace('/', "\\");
    if let Some(suffix) = value.strip_prefix(r"\\?\UNC\") {
        value = format!(r"\\{suffix}");
    } else if let Some(suffix) = value
        .strip_prefix(r"\\?\")
        .or_else(|| value.strip_prefix(r"\??\"))
    {
        value = suffix.to_string();
    }
    value.to_lowercase()
}

#[cfg(not(any(unix, windows)))]
fn create_directory_link(_target: &Path, link: &Path) -> Result<(), AppError> {
    Err(AppError::CapabilityUnavailable {
        capability: "createLink".to_string(),
        path: Some(link.to_string_lossy().into_owned()),
    })
}

#[cfg(not(any(unix, windows)))]
fn staged_directory_link_matches(_link: &Path, _target: &Path) -> Result<bool, AppError> {
    Ok(false)
}

#[cfg(unix)]
fn relative_path(from: &Path, to: &Path) -> Option<PathBuf> {
    let from = fs::canonicalize(from).ok()?;
    // 目标目录项可能在本次事务中被替换，链接必须继续指向该目录项。
    let to = fs::canonicalize(to.parent()?).ok()?.join(to.file_name()?);
    let from_components = from.components().collect::<Vec<_>>();
    let to_components = to.components().collect::<Vec<_>>();
    let common = from_components
        .iter()
        .zip(&to_components)
        .take_while(|(left, right)| left == right)
        .count();
    if common == 0
        || matches!(
            (from_components.first(), to_components.first()),
            (Some(Component::Prefix(_)), Some(Component::Prefix(_)))
        ) && from_components.first() != to_components.first()
    {
        return None;
    }
    let mut relative = PathBuf::new();
    for _ in common..from_components.len() {
        relative.push("..");
    }
    for component in &to_components[common..] {
        relative.push(component.as_os_str());
    }
    Some(relative)
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<(), AppError> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)?.permissions();
    let mode = permissions.mode();
    permissions.set_mode(if executable {
        mode | 0o111
    } else {
        mode & !0o111
    });
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path, _executable: bool) -> Result<(), AppError> {
    Ok(())
}

fn cleanup_staged(entries: &mut Vec<StagedEntry>) {
    for entry in entries.drain(..) {
        if let Some(path) = entry.staged_path {
            let _ = remove_entry_no_follow(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::*;
    use crate::core::skill_payload::build_skill_payload;
    use crate::environment::native::tree::{inspect_entry_no_follow, physical_parent_identity};
    use crate::environment::runtime::{
        physical_target_key, projected_physical_target_key, ExecutionBackend,
    };

    fn payload() -> Arc<SkillPayload> {
        let temp = tempdir().expect("payload source");
        let root = temp.path().join("demo");
        fs::create_dir_all(root.join("scripts")).expect("scripts");
        fs::write(root.join("SKILL.md"), b"new skill").expect("skill");
        fs::write(root.join("scripts/run.sh"), b"#!/bin/sh\n").expect("script");
        Arc::new(build_skill_payload(&root).expect("payload"))
    }

    fn native_backend() -> ExecutionBackend {
        if cfg!(windows) {
            ExecutionBackend::NativeWindows
        } else {
            ExecutionBackend::NativeUnix
        }
    }

    fn native_case_sensitive() -> bool {
        !cfg!(windows)
    }

    fn existing_destination(parent: &Path, name: &str, content: &[u8]) -> PathBuf {
        let destination = parent.join(name);
        fs::create_dir(&destination).expect("destination");
        fs::write(destination.join("SKILL.md"), content).expect("old skill");
        destination
    }

    fn intent(
        parent: &Path,
        destination: PathBuf,
        payload: Arc<SkillPayload>,
    ) -> NativeEntryIntent {
        let destination = fs::canonicalize(&destination).expect("physical destination");
        let expected = inspect_entry_no_follow(&destination).expect("inspect");
        let expected_content_manifest_hash = read_directory(&destination)
            .expect("content manifest")
            .hash()
            .clone();
        NativeEntryIntent {
            target: physical_target_key(
                native_backend(),
                physical_parent_identity(parent).expect("parent identity"),
                destination.file_name().unwrap().to_str().unwrap(),
                native_case_sensitive(),
            )
            .expect("target"),
            destination,
            expected_fingerprint: expected.fingerprint,
            expected_content_manifest_hash: Some(expected_content_manifest_hash),
            action: NativeEntryAction::Materialize { payload },
        }
    }

    #[test]
    fn full_entry_set_can_swap_verify_restore_and_cleanup() {
        let temp = tempdir().expect("temp");
        let first = existing_destination(temp.path(), "first", b"old first");
        let second = existing_destination(temp.path(), "second", b"old second");
        let payload = payload();
        let mut entries = stage_entry_set(&[
            intent(temp.path(), first.clone(), payload.clone()),
            intent(temp.path(), second.clone(), payload),
        ])
        .expect("stage");
        let recovery_paths = planned_recovery_paths(&entries);
        assert_eq!(recovery_paths.len(), 2);
        assert!(recovery_paths.iter().all(|path| {
            path.backup.parent() == path.destination.parent() && !path.backup.exists()
        }));

        swap_entry_set(&mut entries).expect("swap");
        verify_entry_set(&entries).expect("verify");
        assert_eq!(fs::read(first.join("SKILL.md")).unwrap(), b"new skill");
        assert_eq!(
            fs::read(second.join("scripts/run.sh")).unwrap(),
            b"#!/bin/sh\n"
        );

        restore_entry_set(&mut entries).expect("restore");
        assert_eq!(fs::read(first.join("SKILL.md")).unwrap(), b"old first");
        assert_eq!(fs::read(second.join("SKILL.md")).unwrap(), b"old second");
        assert!(cleanup_entry_set(entries).expect("cleanup").is_empty());
    }

    #[test]
    fn stale_target_is_detected_for_the_whole_set_before_any_swap() {
        let temp = tempdir().expect("temp");
        let first = existing_destination(temp.path(), "first", b"old first");
        let second = existing_destination(temp.path(), "second", b"old second");
        let payload = payload();
        let mut entries = stage_entry_set(&[
            intent(temp.path(), first.clone(), payload.clone()),
            intent(temp.path(), second.clone(), payload),
        ])
        .expect("stage");
        fs::write(second.join("external.txt"), b"changed").expect("external change");

        assert!(matches!(
            swap_entry_set(&mut entries),
            Err(AppError::StaleTarget)
        ));
        assert_eq!(fs::read(first.join("SKILL.md")).unwrap(), b"old first");
        assert_eq!(fs::read(second.join("SKILL.md")).unwrap(), b"old second");
        cleanup_entry_set(entries).expect("cleanup stages");
    }

    #[test]
    fn existing_child_content_change_is_detected_before_swap() {
        let temp = tempdir().expect("temp");
        let destination = existing_destination(temp.path(), "demo", b"old skill");
        let mut entries =
            stage_entry_set(&[intent(temp.path(), destination.clone(), payload())]).expect("stage");
        fs::write(destination.join("SKILL.md"), b"locally changed").expect("local change");

        assert!(matches!(
            swap_entry_set(&mut entries),
            Err(AppError::StaleTarget)
        ));
        assert_eq!(
            fs::read(destination.join("SKILL.md")).expect("preserved destination"),
            b"locally changed"
        );
        cleanup_entry_set(entries).expect("cleanup stages");
    }

    #[test]
    fn tampered_stage_is_rejected_before_destination_or_backup_changes() {
        let temp = tempdir().expect("temp");
        let destination = existing_destination(temp.path(), "demo", b"old skill");
        let mut entries =
            stage_entry_set(&[intent(temp.path(), destination.clone(), payload())]).expect("stage");
        let stage = entries.entries[0]
            .staged_path
            .as_ref()
            .expect("materialized stage");
        fs::write(stage.join("unexpected.txt"), b"tampered").expect("tamper stage");

        assert!(swap_entry_set(&mut entries).is_err());
        assert_eq!(
            fs::read(destination.join("SKILL.md")).expect("original destination"),
            b"old skill"
        );
        assert!(!entries.entries[0].backup_path.exists());
        cleanup_entry_set(entries).expect("cleanup stage");
    }

    #[test]
    fn committed_cleanup_removes_backups_and_keeps_new_entries() {
        let temp = tempdir().expect("temp");
        let destination = existing_destination(temp.path(), "demo", b"old");
        let mut entries =
            stage_entry_set(&[intent(temp.path(), destination.clone(), payload())]).expect("stage");
        swap_entry_set(&mut entries).expect("swap");
        verify_entry_set(&entries).expect("verify");

        assert!(cleanup_entry_set(entries).expect("cleanup").is_empty());
        assert_eq!(
            fs::read(destination.join("SKILL.md")).unwrap(),
            b"new skill"
        );
        assert_eq!(
            fs::read_dir(temp.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".skill-deck-"))
                .count(),
            0
        );
    }

    #[test]
    fn post_swap_verification_rejects_tampered_payload_content() {
        let temp = tempdir().expect("temp");
        let destination = existing_destination(temp.path(), "demo", b"old");
        let mut entries =
            stage_entry_set(&[intent(temp.path(), destination.clone(), payload())]).expect("stage");
        swap_entry_set(&mut entries).expect("swap");
        fs::write(destination.join("SKILL.md"), b"tampered").expect("tamper installed payload");

        assert!(matches!(
            verify_entry_set(&entries),
            Err(AppError::ExecutionFailed { .. })
        ));
        let backup = planned_recovery_paths(&entries).remove(0).backup;
        assert!(restore_entry_set(&mut entries).is_err());
        assert_eq!(fs::read(destination.join("SKILL.md")).unwrap(), b"tampered");
        assert_eq!(fs::read(backup.join("SKILL.md")).unwrap(), b"old");
    }

    #[test]
    fn rollback_preserves_external_files_and_backup() {
        let root = tempdir().unwrap();
        let destination = existing_destination(root.path(), "demo", b"old");
        let mut entries =
            stage_entry_set(&[intent(root.path(), destination.clone(), payload())]).unwrap();
        let backup = planned_recovery_paths(&entries).remove(0).backup;
        swap_entry_set(&mut entries).unwrap();
        verify_entry_set(&entries).unwrap();
        fs::write(destination.join("personal.md"), b"external").unwrap();
        assert!(restore_entry_set(&mut entries).is_err());
        assert_eq!(
            fs::read(destination.join("personal.md")).unwrap(),
            b"external"
        );
        assert_eq!(fs::read(backup.join("SKILL.md")).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn later_parent_failure_cleans_earlier_stages() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let existing = existing_destination(&root, "demo", b"old");
        let parent = root.join("other");
        fs::create_dir(&parent).unwrap();
        let destination = parent.join("nested/demo");
        let projection = project_target(&destination, native_backend()).unwrap();
        let intents = [
            intent(&root, existing, payload()),
            NativeEntryIntent {
                target: projection.key,
                destination,
                expected_fingerprint: projection.fingerprint,
                expected_content_manifest_hash: None,
                action: NativeEntryAction::Materialize { payload: payload() },
            },
        ];
        preflight_entry_writes(&intents).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
        let failed = stage_entry_set(&intents);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(failed.is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    }

    #[test]
    fn rollback_preserves_a_replacement_directory_with_identical_contents() {
        let root = tempdir().unwrap();
        let destination = existing_destination(root.path(), "demo", b"old");
        let payload = payload();
        let mut entries =
            stage_entry_set(&[intent(root.path(), destination.clone(), payload.clone())]).unwrap();
        swap_entry_set(&mut entries).unwrap();
        fs::rename(&destination, root.path().join("moved")).unwrap();
        materialize_payload(&payload, &destination).unwrap();
        assert!(restore_entry_set(&mut entries).is_err());
        assert_eq!(
            fs::read(destination.join("SKILL.md")).unwrap(),
            b"new skill"
        );
    }

    #[test]
    fn rollback_keeps_a_retargeted_link() {
        let root = tempdir().unwrap();
        let destination = existing_destination(root.path(), "demo", b"old");
        let original = existing_destination(root.path(), "first", b"a");
        let other = existing_destination(root.path(), "other", b"b");
        let mut link = intent(root.path(), destination.clone(), payload());
        link.action = NativeEntryAction::Symlink { target: original };
        let mut entries = stage_entry_set(&[link]).unwrap();
        swap_entry_set(&mut entries).unwrap();
        remove_entry_no_follow(&destination).unwrap();
        create_directory_link(&other, &destination).unwrap();
        assert!(restore_entry_set(&mut entries).is_err());
        assert_eq!(
            fs::canonicalize(&destination).unwrap(),
            fs::canonicalize(&other).unwrap()
        );
    }

    #[test]
    fn swap_rejects_a_backup_path_claimed_after_staging() {
        let temp = tempdir().expect("temp");
        let destination = existing_destination(temp.path(), "demo", b"old");
        let mut entries =
            stage_entry_set(&[intent(temp.path(), destination.clone(), payload())]).expect("stage");
        let backup = entries.entries[0].backup_path.clone();
        fs::write(&backup, b"external backup").expect("claim backup");

        assert!(matches!(
            swap_entry_set(&mut entries),
            Err(AppError::StaleTarget)
        ));
        assert_eq!(fs::read(destination.join("SKILL.md")).unwrap(), b"old");
        cleanup_entry_set(entries).expect("cleanup");
        fs::remove_file(backup).expect("remove external backup");
    }

    #[test]
    fn stage_creates_a_missing_configured_root_without_making_it_the_mutation_target() {
        let temp = tempdir().expect("temp");
        let destination = temp.path().join(".custom/skills/demo");
        let physical_root = fs::canonicalize(temp.path()).expect("physical temp root");
        let physical_destination = physical_root.join(".custom/skills/demo");
        let target = projected_physical_target_key(
            native_backend(),
            physical_parent_identity(&physical_root).expect("ancestor identity"),
            [".custom", "skills", "demo"],
            native_case_sensitive(),
        )
        .unwrap();
        let intent = NativeEntryIntent {
            target,
            destination: physical_destination.clone(),
            expected_fingerprint: inspect_entry_no_follow(&destination).unwrap().fingerprint,
            expected_content_manifest_hash: None,
            action: NativeEntryAction::Materialize { payload: payload() },
        };

        let mut entries = stage_entry_set(&[intent]).expect("stage missing root");
        assert!(destination.parent().unwrap().is_dir());
        assert!(!destination.exists());

        swap_entry_set(&mut entries).expect("swap");
        verify_entry_set(&entries).expect("verify");
        assert!(destination.join("SKILL.md").is_file());
        cleanup_entry_set(entries).expect("cleanup");
        assert!(destination.parent().unwrap().is_dir());
    }

    #[test]
    fn projected_install_rejects_a_replaced_ancestor_even_after_the_parent_appears() {
        let temp = tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("project");
        fs::create_dir(&root).unwrap();
        let destination = root.join("skills/文档生成");
        let projection = project_target(&destination, native_backend()).unwrap();
        let intent = NativeEntryIntent {
            target: projection.key,
            destination,
            expected_fingerprint: projection.fingerprint,
            expected_content_manifest_hash: None,
            action: NativeEntryAction::Materialize { payload: payload() },
        };
        fs::rename(&root, root.with_file_name("original")).unwrap();
        fs::create_dir_all(root.join("skills")).unwrap();
        assert!(matches!(
            stage_entry_set(&[intent]),
            Err(AppError::StaleTarget)
        ));
    }

    #[test]
    fn keep_only_stage_does_not_create_a_missing_parent_or_operation_paths() {
        let temp = tempdir().expect("temp");
        let physical_root = fs::canonicalize(temp.path()).expect("physical temp root");
        let destination = physical_root.join(".custom/skills/demo");
        let target = projected_physical_target_key(
            native_backend(),
            physical_parent_identity(&physical_root).expect("ancestor identity"),
            [".custom", "skills", "demo"],
            native_case_sensitive(),
        )
        .expect("projected target");
        let intent = NativeEntryIntent {
            target,
            destination: destination.clone(),
            expected_fingerprint: inspect_entry_no_follow(&destination)
                .expect("missing entry")
                .fingerprint,
            expected_content_manifest_hash: None,
            action: NativeEntryAction::Keep,
        };

        let entries = stage_entry_set(&[intent]).expect("stage Keep observation");

        assert!(!destination.parent().expect("parent").exists());
        assert!(planned_recovery_paths(&entries).is_empty());
        assert_eq!(
            fs::read_dir(&physical_root)
                .expect("physical root")
                .filter_map(Result::ok)
                .filter(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".skill-deck-"))
                .count(),
            0
        );
        assert!(cleanup_entry_set(entries).expect("cleanup").is_empty());
    }

    #[test]
    fn keep_verification_rechecks_the_optional_content_manifest() {
        let temp = tempdir().expect("temp");
        let physical_root = fs::canonicalize(temp.path()).expect("physical temp root");
        let destination = existing_destination(&physical_root, "demo", b"version-one");
        let expected = inspect_entry_no_follow(&destination).expect("inspect");
        let expected_content_manifest_hash = read_directory(&destination)
            .expect("content manifest")
            .hash()
            .clone();
        let intent = NativeEntryIntent {
            target: physical_target_key(
                native_backend(),
                physical_parent_identity(&physical_root).expect("parent identity"),
                "demo",
                native_case_sensitive(),
            )
            .expect("target"),
            destination: destination.clone(),
            expected_fingerprint: expected.fingerprint,
            expected_content_manifest_hash: Some(expected_content_manifest_hash),
            action: NativeEntryAction::Keep,
        };
        let entries = stage_entry_set(&[intent]).expect("stage Keep observation");
        recheck_entry_set(&entries).expect("initial recheck");

        fs::write(destination.join("SKILL.md"), b"version-two").expect("change observed content");

        assert!(matches!(
            verify_entry_set(&entries),
            Err(AppError::ExecutionFailed { .. })
        ));
        assert!(cleanup_entry_set(entries).expect("cleanup").is_empty());
    }

    #[test]
    fn keep_recheck_rejects_a_target_replaced_after_stage() {
        let temp = tempdir().expect("temp");
        let physical_root = fs::canonicalize(temp.path()).expect("physical temp root");
        let destination = existing_destination(&physical_root, "demo", b"observed");
        let expected = inspect_entry_no_follow(&destination).expect("inspect");
        let intent = NativeEntryIntent {
            target: physical_target_key(
                native_backend(),
                physical_parent_identity(&physical_root).expect("parent identity"),
                "demo",
                native_case_sensitive(),
            )
            .expect("target"),
            destination: destination.clone(),
            expected_fingerprint: expected.fingerprint,
            expected_content_manifest_hash: None,
            action: NativeEntryAction::Keep,
        };
        let entries = stage_entry_set(&[intent]).expect("stage Keep observation");

        fs::remove_dir_all(&destination).expect("remove observed directory");
        fs::write(&destination, b"external replacement").expect("replace observed target");

        assert!(matches!(
            recheck_entry_set(&entries),
            Err(AppError::StaleTarget)
        ));
        assert!(cleanup_entry_set(entries).expect("cleanup").is_empty());
    }
}
