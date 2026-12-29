use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use specta::Type;

use crate::application::git_transport::GitSourceTransport;
use crate::application::payload_session::{
    AcquiredPayloadHandle, DiscoverySessionHandle, DiscoverySkillSnapshot,
    DiscoverySourceDescriptor, DiscoverySourceLocation, PayloadPlanningMetadata,
    PayloadSessionManager, PayloadSessionStorage, RetainedDiscoverySource, StoredPayload,
};
use crate::application::source_clone_gate::shared_source_clone_gate;
use crate::application::wellknown_access::{
    extract_hostname, WellKnownFetchError, WellKnownTrustMetadata,
};
use crate::application::wsl_source_access::WslSourceAccess;
use crate::core::mutation::CancellationSignal;
use crate::core::skill_paths::normalize_skill_folder_path;
#[cfg(test)]
use crate::core::skill_payload::compute_cli_project_hash_from_payload;
use crate::core::skill_payload::{build_skill_payload, compute_cli_project_hash};
use crate::core::{compute_local_tree_sha, get_owner_repo, CloneProgress, DiscoverOptions};
use crate::environment::types::EnvironmentRef;
use crate::error::{AppError, SkillBlockReason, SourceAcquisitionFailureReason};
use crate::models::{AvailableSkill, ParsedSource, SourceType};
use environment_engine::source_hash::ContentHashProfile;

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AcquireSelectedPayloadsRequest {
    pub discovery_session: DiscoverySessionHandle,
    pub skill_paths: Vec<String>,
}

/// 选择结果按请求路径排序。缺少子模块只影响对应的 Skill。
#[derive(Debug, Serialize, Type)]
#[serde(untagged)]
pub enum SelectedPayload {
    Ready(AcquiredPayloadHandle),
    Blocked {
        #[serde(rename = "skillPath")]
        #[specta(rename = "skillPath")]
        skill_path: String,
        error: AppError,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct SourceSelectionIntent {
    pub wildcard_requested: bool,
    pub explicit_skill_names: Vec<String>,
}

/// 来源发现结果
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct FetchResult {
    /// Opaque source snapshot shared by discovery, preview and execute.
    pub discovery_session: DiscoverySessionHandle,
    /// 来源类型
    pub source_type: String,
    /// 规范化 URL
    pub source_url: String,
    /// 跨主机重定向后的实际下载主机；同主机跳转不返回该字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirected_download_host: Option<String>,
    /// Git ref（branch/tag）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ref_kind: Option<crate::models::GitRefKind>,
    /// @skill 语法提取的名称（用于预选）
    pub skill_filter: Option<String>,
    /// 可用的 skills 列表
    pub skills: Vec<AvailableSkill>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_result: Option<crate::core::source_selection::SourceSelectionResult>,
}

#[derive(Debug, Clone, Default)]
pub(crate) enum InternalSkillVisibility {
    #[default]
    PublicOnly,
    Explicit(BTreeSet<String>),
    All,
    AllExplicit(BTreeSet<String>),
}

impl InternalSkillVisibility {
    pub(crate) fn resolve(
        selection: &SourceSelectionIntent,
        source_skill_filter: Option<&str>,
        install_internal_skills: bool,
    ) -> Self {
        if selection.wildcard_requested {
            return if install_internal_skills {
                Self::All
            } else {
                Self::PublicOnly
            };
        }
        let names = selection
            .explicit_skill_names
            .iter()
            .map(String::as_str)
            .chain(source_skill_filter)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        match (install_internal_skills, names.is_empty()) {
            (true, true) => Self::All,
            (true, false) => Self::AllExplicit(names),
            (false, true) => Self::PublicOnly,
            (false, false) => Self::Explicit(names),
        }
    }

    #[cfg(test)]
    pub(crate) fn allows(&self, skill_name: &str, internal: bool) -> bool {
        if !internal {
            return true;
        }
        match self {
            Self::PublicOnly => false,
            Self::Explicit(names) => names.contains(skill_name),
            Self::All | Self::AllExplicit(_) => true,
        }
    }

    pub(crate) fn explicit_names(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::Explicit(names) | Self::AllExplicit(names) => Some(names),
            _ => None,
        }
    }

    pub(crate) fn selection_result(
        &self,
        names: &[String],
    ) -> Option<crate::core::source_selection::SourceSelectionResult> {
        self.explicit_names()
            .map(|inputs| crate::core::source_selection::match_names(inputs, names))
    }

    pub(crate) fn select(
        &self,
        inventory: &crate::core::discovery::DiscoveryInventory,
        full_depth: bool,
    ) -> Result<Vec<crate::core::DiscoveredSkill>, AppError> {
        let mut ordinary = crate::core::discovery::select_discovered_skills(
            inventory,
            DiscoverOptions {
                include_internal: matches!(self, Self::All | Self::AllExplicit(_)),
                full_depth,
            },
        )?;
        if let Some(names) = self.explicit_names() {
            let complete = crate::core::discovery::select_complete_skills(inventory)?;
            let selection = crate::core::source_selection::match_names(
                names,
                &complete
                    .iter()
                    .map(|skill| skill.name.clone())
                    .collect::<Vec<_>>(),
            );
            for skill in complete {
                if selection.includes(&skill.name) {
                    if let Some(existing) = ordinary.iter_mut().find(|item| item.name == skill.name)
                    {
                        *existing = skill;
                    } else {
                        ordinary.push(skill);
                    }
                }
            }
        }
        Ok(ordinary)
    }
}

#[derive(Clone)]
pub(crate) struct SourceDiscoveryPolicy {
    pub(crate) allow_empty_catalog: bool,
    pub(crate) full_depth: bool,
    pub(crate) internal_skill_visibility: InternalSkillVisibility,
    pub(crate) selected_skill_names: Option<Vec<String>>,
}

#[derive(Clone)]
pub(crate) struct GitSourceDiscovery {
    sessions: Arc<PayloadSessionManager>,
    git_transport: Arc<dyn GitSourceTransport>,
    wsl_source: Arc<dyn WslSourceAccess>,
}

impl GitSourceDiscovery {
    pub(crate) fn new(
        sessions: Arc<PayloadSessionManager>,
        git_transport: Arc<dyn GitSourceTransport>,
        wsl_source: Arc<dyn WslSourceAccess>,
    ) -> Self {
        Self {
            sessions,
            git_transport,
            wsl_source,
        }
    }

    pub(crate) async fn discover<P>(
        &self,
        environment: EnvironmentRef,
        mut parsed: ParsedSource,
        requested_source: String,
        policy: SourceDiscoveryPolicy,
        on_progress: P,
        cancellation: CancellationSignal,
    ) -> Result<FetchResult, AppError>
    where
        P: Fn(CloneProgress) + Clone + Send + Sync + 'static,
    {
        if matches!(
            parsed.source_type,
            SourceType::Local | SourceType::WellKnown | SourceType::Download
        ) {
            return Err(invalid_source("Git source discovery requires a Git source"));
        }
        match &environment {
            EnvironmentRef::Native => {
                let clone_url = parsed.url.clone();
                let clone_ref = parsed.transport_ref();
                let clone_cancellation = cancellation.clone();
                let git_transport = Arc::clone(&self.git_transport);
                let clone_progress = on_progress.clone();
                let _clone_permit = shared_source_clone_gate().acquire(&cancellation).await?;
                let mut cloned = tokio::task::spawn_blocking(move || {
                    git_transport.clone_source(
                        &clone_url,
                        clone_ref.as_deref(),
                        &clone_progress,
                        clone_cancellation,
                    )
                })
                .await
                .map_err(|error| AppError::ExecutionFailed {
                    message: format!("native Git clone task failed: {error}"),
                })??;
                let root = cloned.repo_path.clone();
                let incomplete_submodules = std::mem::take(&mut cloned.incomplete_submodules);
                let ref_revision = cloned.ref_revision.clone();
                parsed.apply_resolved_ref(cloned.resolved_ref.as_deref());
                retain_discovered_source(
                    self.sessions.clone(),
                    environment.clone(),
                    parsed.clone(),
                    requested_source.clone(),
                    DiscoverySourceLocation::Native {
                        root: root.clone(),
                        ref_revision,
                    },
                    root,
                    cloned,
                    RetainedSourceOptions {
                        incomplete_submodules,
                        allow_empty_catalog: policy.allow_empty_catalog,
                        full_depth: policy.full_depth,
                        internal_skill_visibility: policy.internal_skill_visibility,
                        cancellation,
                        ..Default::default()
                    },
                )
                .await
            }
            EnvironmentRef::Wsl { distro_name } => {
                self.wsl_source
                    .discover(distro_name, parsed, requested_source, policy, cancellation)
                    .await
            }
        }
    }
}

pub(crate) async fn attempt_wellknown_then_download<T, WellKnownFuture, DownloadFuture>(
    well_known: WellKnownFuture,
    download: impl FnOnce() -> DownloadFuture,
    environment_label: &str,
) -> Result<T, AppError>
where
    WellKnownFuture: Future<Output = Result<T, WellKnownFetchError>>,
    DownloadFuture: Future<Output = Result<T, AppError>>,
{
    let well_known_failure = match well_known.await {
        Ok(result) => return Ok(result),
        Err(error) => error,
    };
    let allows_direct_download = well_known_failure.allows_direct_download();
    let well_known_error = well_known_failure.into_error();
    if matches!(
        well_known_error,
        AppError::MutationCancelled
            | AppError::WellKnownScopeNotFound { .. }
            | AppError::InvalidProxySettings { .. }
    ) || !allows_direct_download
    {
        return Err(well_known_error);
    }
    let well_known_reason = source_acquisition_failure_reason(&well_known_error);
    match download().await {
        Ok(result) => Ok(result),
        Err(error @ (AppError::MutationCancelled | AppError::InvalidProxySettings { .. })) => {
            Err(error)
        }
        Err(download_error) => {
            log::warn!(
                "{environment_label} Well-known and direct download acquisition failed: well-known={well_known_error}; download={download_error}"
            );
            Err(AppError::SourceAcquisitionFailed {
                well_known_reason,
                download_reason: source_acquisition_failure_reason(&download_error),
            })
        }
    }
}

pub(crate) fn source_acquisition_failure_reason(
    error: &AppError,
) -> SourceAcquisitionFailureReason {
    match error {
        AppError::GitRepoNotFound { .. } | AppError::PathNotFound { .. } => {
            SourceAcquisitionFailureReason::NotFound
        }
        AppError::GitAuthFailed { .. } => SourceAcquisitionFailureReason::AuthenticationRequired,
        AppError::GitTimeout { .. } | AppError::WslCommandTimedOut => {
            SourceAcquisitionFailureReason::Timeout
        }
        AppError::GitNetworkError { .. } | AppError::DiscoveryRequestFailed { .. } => {
            SourceAcquisitionFailureReason::Network
        }
        AppError::InvalidSkillMd { .. } | AppError::NoSkillsFound => {
            SourceAcquisitionFailureReason::InvalidContent
        }
        AppError::DirectDownloadFailed { reason } => match reason {
            crate::error::DirectDownloadFailureReason::NotFound => {
                SourceAcquisitionFailureReason::NotFound
            }
            crate::error::DirectDownloadFailureReason::AuthenticationRequired => {
                SourceAcquisitionFailureReason::AuthenticationRequired
            }
            crate::error::DirectDownloadFailureReason::Timeout => {
                SourceAcquisitionFailureReason::Timeout
            }
            crate::error::DirectDownloadFailureReason::Network => {
                SourceAcquisitionFailureReason::Network
            }
            crate::error::DirectDownloadFailureReason::DownloadTooLarge
            | crate::error::DirectDownloadFailureReason::ArchiveTooLarge
            | crate::error::DirectDownloadFailureReason::TooManyEntries => {
                SourceAcquisitionFailureReason::LimitExceeded
            }
            crate::error::DirectDownloadFailureReason::UnsafeArchive
            | crate::error::DirectDownloadFailureReason::InvalidContent
            | crate::error::DirectDownloadFailureReason::EmptyContent => {
                SourceAcquisitionFailureReason::InvalidContent
            }
        },
        AppError::WellKnownSourceFailed { reason } => *reason,
        AppError::WellKnownScopeNotFound { .. } => SourceAcquisitionFailureReason::NotFound,
        AppError::InvalidSource { .. } => SourceAcquisitionFailureReason::InvalidContent,
        _ => SourceAcquisitionFailureReason::Unavailable,
    }
}

#[derive(Default)]
pub(crate) struct RetainedSourceOptions {
    pub(crate) incomplete_submodules: environment_engine::git_source::IncompleteSubmodules,
    pub(crate) allow_empty_catalog: bool,
    pub(crate) storage: Option<Arc<dyn PayloadSessionStorage>>,
    pub(crate) trust_metadata: Option<std::collections::HashMap<String, WellKnownTrustMetadata>>,
    pub(crate) redirected_download_host: Option<String>,
    pub(crate) redirected_download_hosts: Vec<String>,
    pub(crate) member_failures: BTreeMap<String, crate::error::SourceAcquisitionFailureReason>,
    pub(crate) full_depth: bool,
    pub(crate) internal_skill_visibility: InternalSkillVisibility,
    pub(crate) cancellation: CancellationSignal,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn retain_discovered_source<O>(
    sessions: Arc<PayloadSessionManager>,
    environment: EnvironmentRef,
    parsed: ParsedSource,
    requested_source: String,
    location: DiscoverySourceLocation,
    native_root: PathBuf,
    owner: O,
    options: RetainedSourceOptions,
) -> Result<FetchResult, AppError>
where
    O: Send + Sync + 'static,
{
    let RetainedSourceOptions {
        incomplete_submodules,
        allow_empty_catalog,
        storage,
        trust_metadata,
        redirected_download_host,
        redirected_download_hosts,
        member_failures,
        full_depth,
        internal_skill_visibility,
        cancellation,
    } = options;
    let scan_root = native_root.clone();
    let scan_subpath = parsed.subpath.clone();
    let managed_source = parsed.source_type != SourceType::Local;
    let cleanup_root = native_root.clone();
    let selection_visibility = internal_skill_visibility.clone();
    let (discovered, catalog, managed_bytes) = tokio::task::spawn_blocking(move || {
        let (discovered, catalog) = build_discovery_catalog(
            &scan_root,
            scan_subpath.as_deref(),
            &internal_skill_visibility,
            full_depth,
            &cancellation,
        )?;
        let bytes = if managed_source {
            environment_engine::directory::size_no_follow(&scan_root)?
        } else {
            0
        };
        Ok::<_, AppError>((discovered, catalog, bytes))
    })
    .await
    .map_err(|error| AppError::ExecutionFailed {
        message: format!("native source discovery task failed: {error}"),
    })??;
    if discovered.is_empty() && !allow_empty_catalog {
        return Err(AppError::NoSkillsFound);
    }
    let descriptor = DiscoverySourceDescriptor {
        source: source_identifier(&parsed, &requested_source),
        source_type: parsed.source_type.to_string(),
        source_url: (!parsed.url.is_empty()).then(|| parsed.url.clone()),
        ref_name: parsed.git_ref.clone(),
        ref_kind: parsed.ref_kind,
        redirected_download_host: redirected_download_host.clone(),
    };
    let source_fingerprint = snapshot_fingerprint(&descriptor, &catalog);
    let mut retained = RetainedDiscoverySource::new(location, descriptor, catalog, owner)
        .with_well_known_metadata(trust_metadata.clone().unwrap_or_default())
        .with_source_outcomes(member_failures, redirected_download_hosts);
    retained.incomplete_submodules = incomplete_submodules;
    if managed_source {
        retained = retained
            .with_managed_storage(managed_bytes, Arc::new(NativeSourceCleanup(cleanup_root)));
    }
    let discovery_session = match storage {
        Some(storage) => {
            sessions
                .discover_with_source(environment, source_fingerprint, storage, retained)
                .await?
        }
        None => {
            sessions
                .discover_with_retained_source(environment, source_fingerprint, retained)
                .await?
        }
    };
    let mut skills = discovered
        .into_iter()
        .map(AvailableSkill::from)
        .collect::<Vec<_>>();
    if let Some(trust_metadata) = trust_metadata {
        apply_trust_metadata(&mut skills, &trust_metadata);
    }
    Ok(FetchResult {
        discovery_session,
        source_type: parsed.source_type.to_string(),
        source_url: parsed.url.clone(),
        redirected_download_host,
        git_ref: parsed.git_ref.clone(),
        ref_kind: parsed.ref_kind,
        skill_filter: parsed.skill_filter.clone(),
        selection_result: selection_visibility.selection_result(
            &skills
                .iter()
                .map(|skill| skill.name.clone())
                .collect::<Vec<_>>(),
        ),
        skills,
    })
}

pub(crate) fn redirected_host(requested: &str, final_url: &str) -> Option<String> {
    let requested = url::Url::parse(requested).ok()?;
    let final_url = url::Url::parse(final_url).ok()?;
    (requested.host_str()? != final_url.host_str()?)
        .then(|| final_url.host_str().unwrap().to_string())
}

fn build_discovery_catalog(
    native_root: &Path,
    subpath: Option<&str>,
    internal_skill_visibility: &InternalSkillVisibility,
    full_depth: bool,
    cancellation: &CancellationSignal,
) -> Result<
    (
        Vec<crate::core::DiscoveredSkill>,
        std::collections::BTreeMap<String, DiscoverySkillSnapshot>,
    ),
    AppError,
> {
    let discovered = if internal_skill_visibility.explicit_names().is_some() {
        let inventory = crate::core::discovery::collect_complete_discovery_inventory(
            native_root,
            subpath,
            cancellation,
        )?;
        internal_skill_visibility.select(&inventory, full_depth)?
    } else {
        crate::core::discover_skills(
            native_root,
            subpath,
            DiscoverOptions {
                include_internal: matches!(internal_skill_visibility, InternalSkillVisibility::All),
                full_depth,
            },
        )?
    };
    let physical_root = fs::canonicalize(native_root)?;
    let mut catalog = std::collections::BTreeMap::new();
    for skill in &discovered {
        let source_root = resolve_skill_root(&physical_root, &skill.relative_path)?;
        catalog.insert(
            skill.relative_path.clone(),
            DiscoverySkillSnapshot {
                skill_name: skill.name.clone(),
                install_dir_name: skill.install_dir_name.clone(),
                relative_path: skill.relative_path.clone(),
                plugin_name: skill.plugin_name.clone(),
                source_metadata_fingerprint: compute_source_metadata_fingerprint(&source_root)?,
            },
        );
    }
    Ok((discovered, catalog))
}

pub(crate) fn source_identifier(parsed: &ParsedSource, requested_source: &str) -> String {
    if parsed.source_type == SourceType::WellKnown {
        return extract_hostname(&parsed.url).unwrap_or_else(|| requested_source.to_string());
    }
    if parsed.url.starts_with("git@") || parsed.url.starts_with("ssh://") {
        return parsed.url.clone();
    }
    get_owner_repo(parsed).unwrap_or_else(|| requested_source.to_string())
}

pub(crate) fn snapshot_fingerprint(
    descriptor: &DiscoverySourceDescriptor,
    catalog: &std::collections::BTreeMap<String, DiscoverySkillSnapshot>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"skill-deck-discovery-source-v1\0");
    for value in [
        descriptor.source.as_str(),
        descriptor.source_type.as_str(),
        descriptor.source_url.as_deref().unwrap_or_default(),
        descriptor.ref_name.as_deref().unwrap_or_default(),
        descriptor
            .redirected_download_host
            .as_deref()
            .unwrap_or_default(),
    ] {
        hasher.update(value.as_bytes());
        hasher.update([0]);
    }
    if let Some(kind) = descriptor.ref_kind {
        hasher.update(serde_json::to_vec(&kind).expect("reference kind serializes"));
        hasher.update([0]);
    }
    for (path, skill) in catalog {
        for value in [
            path.as_str(),
            skill.skill_name.as_str(),
            skill.install_dir_name.as_str(),
            skill.plugin_name.as_deref().unwrap_or_default(),
            skill.source_metadata_fingerprint.as_str(),
        ] {
            hasher.update(value.as_bytes());
            hasher.update([0]);
        }
    }
    format!("{:x}", hasher.finalize())
}

fn apply_trust_metadata(
    skills: &mut [AvailableSkill],
    metadata: &std::collections::HashMap<String, WellKnownTrustMetadata>,
) {
    for skill in skills {
        if let Some(metadata) = metadata.get(&skill.name) {
            skill.well_known_version = metadata.well_known_version.clone();
            skill.well_known_entry_type = metadata.well_known_entry_type.clone();
            skill.artifact_url_host = metadata.artifact_url_host.clone();
            skill.digest_verified = metadata.digest_verified;
            skill.trust_reason = metadata.trust_reason.clone();
        }
    }
}

pub(crate) fn invalid_source(message: &str) -> AppError {
    AppError::InvalidSource {
        value: message.to_string(),
    }
}

#[derive(Clone)]
pub(crate) struct ManagedDownloadedDirectory {
    _owner: Arc<ManagedDownloadedDirectoryOwner>,
}

impl ManagedDownloadedDirectory {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            _owner: Arc::new(ManagedDownloadedDirectoryOwner(path)),
        }
    }
}

struct ManagedDownloadedDirectoryOwner(PathBuf);

struct NativeSourceCleanup(PathBuf);

impl crate::application::payload_session::RetainedSourceCleanup for NativeSourceCleanup {
    fn remove(
        &self,
    ) -> crate::application::payload_session::PayloadStorageFuture<'_, Result<(), AppError>> {
        let root = self.0.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || match fs::remove_dir_all(root) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            })
            .await
            .map_err(|error| AppError::ExecutionFailed {
                message: error.to_string(),
            })?
        })
    }
}

impl Drop for ManagedDownloadedDirectoryOwner {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct SelectedPayloadAcquisitionService {
    sessions: Arc<PayloadSessionManager>,
}

struct PreparedNativePayload {
    payload: crate::core::skill_payload::SkillPayload,
    metadata: PayloadPlanningMetadata,
}

impl SelectedPayloadAcquisitionService {
    pub async fn resolve_saved_skill_path(
        &self,
        discovery: &DiscoverySessionHandle,
        name: &str,
        path: &str,
        cancellation: CancellationSignal,
    ) -> Result<String, AppError> {
        let selected_path = match self
            .ensure_saved_path(discovery, path, cancellation.clone())
            .await
        {
            Ok(()) => path.to_string(),
            Err(AppError::PathNotFound { .. }) => {
                let catalog = self
                    .update_location_catalog(discovery, cancellation.clone())
                    .await?;
                let candidate =
                    catalog
                        .resolve(name)?
                        .ok_or_else(|| AppError::UpstreamSkillDeleted {
                            skill_name: name.into(),
                        })?;
                self.ensure_saved_path(discovery, &candidate.path, cancellation)
                    .await?;
                candidate.path.clone()
            }
            Err(error) => return Err(error),
        };
        let retained = self.sessions.source_snapshot(discovery)?;
        let folder = normalize_skill_folder_path(&selected_path);
        let candidate = retained
            .skills()
            .find(|candidate| normalize_skill_folder_path(&candidate.relative_path) == folder)
            .ok_or(AppError::StalePayload)?;
        if candidate.skill_name != name {
            return Err(AppError::UpstreamSkillNameChanged {
                expected_name: name.into(),
                actual_name: candidate.skill_name.clone(),
            });
        }
        Ok(candidate.relative_path.clone())
    }

    pub async fn update_location_catalog(
        &self,
        discovery: &DiscoverySessionHandle,
        cancellation: CancellationSignal,
    ) -> Result<crate::core::update_locations::UpdateLocationCatalog, AppError> {
        let source = self.sessions.source_snapshot(discovery)?;
        if let Some(catalog) = source.location_catalog() {
            return Ok(catalog.clone());
        }
        let documents = match source.location() {
            DiscoverySourceLocation::Native { root, .. } => {
                let is_git = matches!(
                    source.descriptor().source_type.as_str(),
                    "github" | "gitlab" | "git"
                );
                let root = root.clone();
                let cancel = cancellation.clone();
                tokio::task::spawn_blocking(move || {
                    use environment_engine::source_inventory::{
                        SourceInventoryRequest, SourceRoot, SourceScanMode,
                    };
                    let inventory = environment_engine::source_candidates::scan_update_candidates(
                        &SourceInventoryRequest {
                            roots: vec![SourceRoot {
                                path: root.clone(),
                                stat_only: false,
                            }],
                            mode: SourceScanMode::UpdateCandidates,
                            per_file_limit: 256 * 1024,
                            aggregate_limit: 8 * 1024 * 1024,
                        },
                        || cancel.is_cancelled(),
                    )
                    .map_err(|error| {
                        if error
                            == environment_engine::source_inventory::SourceInventoryError::Cancelled
                        {
                            AppError::MutationCancelled
                        } else {
                            crate::core::update_locations::incomplete()
                        }
                    })?;
                    let documents = inventory
                        .entries
                        .into_iter()
                        .map(|entry| {
                            let path = entry
                                .relative_path
                                .to_str()
                                .ok_or_else(crate::core::update_locations::incomplete)?
                                .replace('\\', "/");
                            Ok((path, entry.content_bytes))
                        })
                        .collect::<Result<Vec<_>, AppError>>()?;
                    if is_git {
                        crate::core::git::validate_update_candidate_paths(
                            &root,
                            &documents.iter().map(|(path, _)| path.clone()).collect(),
                            &cancel,
                        )?;
                    }
                    Ok::<_, AppError>(documents)
                })
                .await
                .map_err(|_| AppError::StaleEnvironment)??
            }
            DiscoverySourceLocation::WslNative { .. } => {
                self.sessions
                    .storage_for_discovery(discovery)?
                    .read_source_update_candidates(cancellation.clone())
                    .await?
            }
        };
        if cancellation.is_cancelled() {
            return Err(AppError::MutationCancelled);
        }
        let catalog =
            crate::core::update_locations::UpdateLocationCatalog::from_documents(documents)?;
        self.sessions
            .register_location_catalog(discovery, catalog.clone())?;
        Ok(catalog)
    }

    pub fn new(sessions: Arc<PayloadSessionManager>) -> Self {
        Self { sessions }
    }

    pub(crate) async fn ensure_saved_path(
        &self,
        discovery: &DiscoverySessionHandle,
        path: &str,
        cancellation: CancellationSignal,
    ) -> Result<(), AppError> {
        if cancellation.is_cancelled() {
            return Err(AppError::MutationCancelled);
        }
        let source = self.sessions.source_snapshot(discovery)?;
        let folder = normalize_skill_folder_path(path);
        let already_catalogued = source
            .skills()
            .any(|skill| normalize_skill_folder_path(&skill.relative_path) == folder);
        let relative_path = if folder.is_empty() {
            "SKILL.md".to_string()
        } else {
            format!("{folder}/SKILL.md")
        };
        validate_selected_paths(std::slice::from_ref(&relative_path))?;
        let metadata = match source.location() {
            DiscoverySourceLocation::Native { root, .. } => {
                let root = root.clone();
                let path = relative_path.clone();
                tokio::task::spawn_blocking(move || {
                    let root = fs::canonicalize(root)?;
                    let relative = normalize_skill_folder_path(&path);
                    let directory = environment_engine::directory::plain_descendant_directory(
                        &root,
                        Path::new(&relative),
                    )
                    .map_err(|error| match error.kind() {
                        std::io::ErrorKind::Unsupported => AppError::CapabilityUnavailable {
                            capability: "sourceDirectoryLinks".into(),
                            path: Some(root.join(&relative).to_string_lossy().into_owned()),
                        },
                        std::io::ErrorKind::NotFound => AppError::PathNotFound {
                            path: root.join(&relative).to_string_lossy().into_owned(),
                        },
                        _ => error.into(),
                    })?;
                    if already_catalogued {
                        return Ok(None);
                    }
                    let mut exact = root.clone();
                    for part in Path::new(&relative).components() {
                        let present = fs::read_dir(&exact)?
                            .collect::<Result<Vec<_>, _>>()?
                            .iter()
                            .any(|entry| entry.file_name() == part.as_os_str());
                        if !present {
                            return Err(AppError::PathNotFound {
                                path: directory.to_string_lossy().into_owned(),
                            });
                        }
                        exact.push(part.as_os_str());
                    }
                    let mut entries = fs::read_dir(&directory)?.collect::<Result<Vec<_>, _>>()?;
                    entries
                        .sort_by_key(|entry| (entry.file_name() != "SKILL.md", entry.file_name()));
                    let file = entries
                        .into_iter()
                        .find(|entry| {
                            entry
                                .file_name()
                                .to_str()
                                .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
                        })
                        .ok_or_else(|| AppError::PathNotFound {
                            path: directory.join("SKILL.md").to_string_lossy().into_owned(),
                        })?;
                    let physical = fs::canonicalize(file.path())?;
                    if !physical.starts_with(&directory)
                        || fs::metadata(&physical)?.len() > 256 * 1024
                    {
                        return Err(AppError::StalePayload);
                    }
                    Ok::<_, AppError>(Some((
                        fs::read(&physical)?,
                        compute_source_metadata_fingerprint(&directory)?,
                    )))
                })
                .await
                .map_err(|error| AppError::ExecutionFailed {
                    message: error.to_string(),
                })??
            }
            DiscoverySourceLocation::WslNative { linux_root, .. } => {
                let directory = if folder.is_empty() {
                    linux_root.clone()
                } else {
                    format!("{}/{folder}", linux_root.trim_end_matches('/'))
                };
                let storage = self.sessions.storage_for_discovery(discovery)?;
                let content = storage
                    .read_source_skill_md(&directory, cancellation.clone())
                    .await?;
                if already_catalogued {
                    None
                } else {
                    Some((
                        content,
                        storage.source_metadata_fingerprint(&directory).await?,
                    ))
                }
            }
        };
        if cancellation.is_cancelled() {
            return Err(AppError::MutationCancelled);
        }
        let Some((content, fingerprint)) = metadata else {
            return Ok(());
        };
        let content = std::str::from_utf8(&content).map_err(|error| AppError::InvalidSkillMd {
            message: error.to_string(),
        })?;
        let frontmatter = crate::core::skill::parse_skill_md_content(content)?;
        let install_dir_name =
            crate::application::installed_skill_resolver::InstalledSkillResolver::install_dir_name(
                &frontmatter.name,
            )?;
        let plugin_name = source
            .location_catalog()
            .and_then(|catalog| catalog.candidate_at(&relative_path))
            .and_then(|candidate| candidate.plugin_name.clone());
        self.sessions.register_saved_source_skill(
            discovery,
            DiscoverySkillSnapshot {
                skill_name: frontmatter.name,
                install_dir_name,
                relative_path,
                plugin_name,
                source_metadata_fingerprint: fingerprint,
            },
        )
    }

    #[cfg(test)]
    pub async fn acquire(
        &self,
        request: AcquireSelectedPayloadsRequest,
    ) -> Result<Vec<AcquiredPayloadHandle>, AppError> {
        self.acquire_selection(request)
            .await?
            .into_iter()
            .map(|item| match item {
                SelectedPayload::Ready(handle) => Ok(handle),
                SelectedPayload::Blocked { error, .. } => Err(error),
            })
            .collect()
    }

    pub async fn acquire_selection(
        &self,
        request: AcquireSelectedPayloadsRequest,
    ) -> Result<Vec<SelectedPayload>, AppError> {
        let source = self.selected_source(&request.discovery_session)?;
        validate_selected_paths(&request.skill_paths)?;
        let mut items = Vec::with_capacity(request.skill_paths.len());
        for skill_path in request.skill_paths {
            let skill = source
                .skill(&skill_path)
                .ok_or(AppError::StalePayload)?
                .clone();
            let item = match self
                .acquire_one(&request.discovery_session, &source, skill)
                .await
            {
                Ok(handle) => SelectedPayload::Ready(handle),
                Err(error) if SkillBlockReason::IncompleteSubmodules.matches(&error) => {
                    SelectedPayload::Blocked { skill_path, error }
                }
                Err(error) => return Err(error),
            };
            items.push(item);
        }
        Ok(items)
    }

    pub(crate) async fn acquire_path(
        &self,
        discovery: &DiscoverySessionHandle,
        path: &str,
    ) -> Result<AcquiredPayloadHandle, AppError> {
        let source = self.selected_source(discovery)?;
        let skill = source.skill(path).ok_or(AppError::StalePayload)?.clone();
        self.acquire_one(discovery, &source, skill).await
    }

    fn selected_source(
        &self,
        discovery: &DiscoverySessionHandle,
    ) -> Result<RetainedDiscoverySource, AppError> {
        let source = self.sessions.source_snapshot(discovery)?;
        if let DiscoverySourceLocation::WslNative { distro_name, .. } = source.location() {
            let expected_distro = match &discovery.environment {
                crate::environment::types::EnvironmentRef::Wsl { distro_name } => distro_name,
                crate::environment::types::EnvironmentRef::Native => {
                    return Err(AppError::StaleEnvironment)
                }
            };
            if crate::environment::types::EnvironmentKey::wsl(distro_name)
                != crate::environment::types::EnvironmentKey::wsl(expected_distro)
            {
                return Err(AppError::StaleEnvironment);
            }
        }
        Ok(source)
    }

    async fn acquire_one(
        &self,
        discovery: &DiscoverySessionHandle,
        source: &RetainedDiscoverySource,
        skill: DiscoverySkillSnapshot,
    ) -> Result<AcquiredPayloadHandle, AppError> {
        match source.location() {
            DiscoverySourceLocation::Native { root, .. } => {
                let root = root.clone();
                if let Some(existing) = self
                    .sessions
                    .existing_payload_handle(discovery, &skill.relative_path)?
                {
                    let source_owner = source.clone();
                    tokio::task::spawn_blocking(move || {
                        let _source = source_owner;
                        verified_native_skill_root(&root, &skill).map(|_| ())
                    })
                    .await
                    .map_err(|error| AppError::ExecutionFailed {
                        message: format!("native source verification task failed: {error}"),
                    })??;
                    return Ok(existing);
                }
                let source = source.clone();
                self.sessions
                    .prepare_payload(
                        discovery,
                        skill.relative_path.clone(),
                        move |storage, key| async move {
                            let prepared = tokio::task::spawn_blocking(move || {
                                prepare_native_payload(&source, &root, &skill)
                            })
                            .await
                            .map_err(|error| {
                                AppError::ExecutionFailed {
                                    message: format!(
                                        "native selected payload task failed: {error}"
                                    ),
                                }
                            })??;
                            let manifest = prepared.payload.manifest();
                            let total_bytes = storage.store(&key, prepared.payload).await?;
                            Ok(StoredPayload {
                                manifest,
                                total_bytes,
                                planning_metadata: prepared.metadata,
                            })
                        },
                    )
                    .await
            }
            DiscoverySourceLocation::WslNative { linux_root, .. } => {
                let linux_skill_root = format!(
                    "{}/{}",
                    linux_root.trim_end_matches('/'),
                    normalize_skill_folder_path(&skill.relative_path),
                );
                if let Some(existing) = self
                    .sessions
                    .existing_payload_handle(discovery, &skill.relative_path)?
                {
                    let storage = self.sessions.storage_for_discovery(discovery)?;
                    if storage
                        .source_metadata_fingerprint(&linux_skill_root)
                        .await?
                        != skill.source_metadata_fingerprint
                    {
                        return Err(AppError::StalePayload);
                    }
                    return Ok(existing);
                }
                let source = source.clone();
                let linux_root = linux_root.clone();
                self.sessions
                    .prepare_payload(
                        discovery,
                        skill.relative_path.clone(),
                        move |storage, key| async move {
                            if storage
                                .source_metadata_fingerprint(&linux_skill_root)
                                .await?
                                != skill.source_metadata_fingerprint
                            {
                                return Err(AppError::StalePayload);
                            }
                            let upstream_revision =
                                if requires_git_tree_revision(&source.descriptor().source_type) {
                                    storage
                                        .source_upstream_revision(&linux_root, &skill.relative_path)
                                        .await?
                                } else {
                                    None
                                };
                            let acquired = storage
                                .acquire_from_source_path(
                                    &key,
                                    &linux_skill_root,
                                    Some(CancellationSignal::default()),
                                )
                                .await?;
                            if storage
                                .source_metadata_fingerprint(&linux_skill_root)
                                .await?
                                != skill.source_metadata_fingerprint
                            {
                                return Err(AppError::StalePayload);
                            }
                            let metadata = planning_metadata(
                                source.descriptor(),
                                &skill,
                                acquired.computed_hash,
                                acquired.portable_hash,
                                upstream_revision,
                                source.well_known_metadata(&skill.skill_name),
                            );
                            metadata.validate()?;
                            Ok(StoredPayload {
                                manifest: acquired.manifest,
                                total_bytes: acquired.total_bytes,
                                planning_metadata: metadata,
                            })
                        },
                    )
                    .await
            }
        }
    }
}

fn verified_native_skill_root(
    root: &Path,
    skill: &DiscoverySkillSnapshot,
) -> Result<(PathBuf, PathBuf), AppError> {
    let physical_root = fs::canonicalize(root)?;
    let source_root = resolve_skill_root(&physical_root, &skill.relative_path)?;
    verify_source_fingerprint(&source_root, skill)?;
    Ok((physical_root, source_root))
}

fn prepare_native_payload(
    source: &RetainedDiscoverySource,
    root: &Path,
    skill: &DiscoverySkillSnapshot,
) -> Result<PreparedNativePayload, AppError> {
    let (physical_root, source_root) = verified_native_skill_root(root, skill)?;
    if source.incomplete_submodules.affects(&source_root) {
        return Err(SkillBlockReason::IncompleteSubmodules.error());
    }
    let payload = build_skill_payload(&source_root)?;
    let upstream_revision = requires_git_tree_revision(&source.descriptor().source_type)
        .then(|| compute_local_tree_sha(&physical_root, &skill.relative_path))
        .transpose()?
        .flatten();
    let metadata = planning_metadata(
        source.descriptor(),
        skill,
        compute_cli_project_hash(&source_root)?,
        crate::core::skill_payload::compute_profile_hash_from_payload(
            &payload,
            ContentHashProfile::PortableV2,
        )?,
        upstream_revision,
        source.well_known_metadata(&skill.skill_name),
    );
    metadata.validate()?;
    verify_source_fingerprint(&source_root, skill)?;
    Ok(PreparedNativePayload { payload, metadata })
}

fn planning_metadata(
    source: &DiscoverySourceDescriptor,
    skill: &DiscoverySkillSnapshot,
    computed_hash: String,
    portable_hash: String,
    upstream_revision: Option<String>,
    well_known: Option<&WellKnownTrustMetadata>,
) -> PayloadPlanningMetadata {
    let well_known = well_known.and_then(|metadata| {
        Some(
            crate::application::payload_session::WellKnownPlanningMetadata {
                artifact_url: metadata.artifact_url.clone()?,
                digest: metadata.digest.clone()?,
            },
        )
    });
    PayloadPlanningMetadata {
        skill_name: skill.skill_name.clone(),
        install_dir_name: skill.install_dir_name.clone(),
        source: source.source.clone(),
        source_type: source.source_type.clone(),
        source_url: source.source_url.clone(),
        ref_name: source.ref_name.clone(),
        ref_kind: source.ref_kind,
        skill_path: skill.relative_path.clone(),
        plugin_name: skill.plugin_name.clone(),
        computed_hash,
        portable_hash,
        upstream_revision,
        well_known,
    }
}

fn requires_git_tree_revision(source_type: &str) -> bool {
    source_type == "github"
}

fn verify_source_fingerprint(
    source_root: &Path,
    skill: &DiscoverySkillSnapshot,
) -> Result<(), AppError> {
    if compute_source_metadata_fingerprint(source_root)? != skill.source_metadata_fingerprint {
        return Err(AppError::StalePayload);
    }
    Ok(())
}

pub fn compute_source_metadata_fingerprint(root: &Path) -> Result<String, AppError> {
    environment_engine::payload::native_source_metadata_fingerprint(root).map_err(|error| {
        match error {
            environment_engine::payload::PayloadError::Io(error) => error.into(),
            error => AppError::Io {
                message: error.to_string(),
            },
        }
    })
}

fn validate_selected_paths(skill_paths: &[String]) -> Result<(), AppError> {
    let mut unique = BTreeSet::new();
    for skill_path in skill_paths {
        if skill_path.is_empty() || !unique.insert(skill_path) {
            return Err(AppError::Validation {
                field: Some("skillPaths".to_string()),
                message: "selected Skill paths must be non-empty and unique".to_string(),
            });
        }
    }
    Ok(())
}

fn resolve_skill_root(root: &Path, relative_path: &str) -> Result<PathBuf, AppError> {
    if relative_path.is_empty()
        || relative_path.starts_with('/')
        || relative_path.starts_with('\\')
        || relative_path.contains('\\')
        || relative_path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
    {
        return Err(AppError::StalePayload);
    }
    let directory = normalize_skill_folder_path(relative_path);
    let candidate = if directory.is_empty() {
        fs::canonicalize(root)?
    } else {
        fs::canonicalize(root.join(directory))?
    };
    if !candidate.starts_with(root) || !candidate.is_dir() {
        return Err(AppError::StalePayload);
    }
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn proxy_configuration_failure_does_not_attempt_a_download_fallback() {
        let attempted = std::cell::Cell::new(false);
        let result = super::attempt_wellknown_then_download(
            async {
                Err::<(), _>(
                    crate::application::wellknown_access::WellKnownFetchError::unproven(
                        crate::error::AppError::InvalidProxySettings {
                            code: "configurationUnavailable".into(),
                        },
                    ),
                )
            },
            || async {
                attempted.set(true);
                Ok(())
            },
            "Native",
        )
        .await;
        assert!(matches!(
            result,
            Err(crate::error::AppError::InvalidProxySettings { .. })
        ));
        assert!(!attempted.get());
    }

    use std::collections::{BTreeMap, HashMap};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use std::io::Write;
    use tempfile::tempdir;

    use super::*;
    use crate::application::download_source::materialize_download;
    use crate::application::payload_session::{
        BackendAcquiredPayload, DiscoverySkillSnapshot, DiscoverySourceDescriptor,
        DiscoverySourceLocation, InMemoryPayloadSessionStorage, PayloadSessionLimits,
        PayloadSessionManager, PayloadSessionStorage, PayloadStorageFuture, PayloadStorageKey,
        RetainedDiscoverySource,
    };
    use crate::core::mutation::CancellationSignal;
    use crate::core::parse_source;
    use crate::core::skill_payload::{build_skill_payload, SkillPayload};
    use crate::environment::types::EnvironmentRef;
    use crate::environment::types::{SkillLocation, SkillLocationRef};
    use crate::environment::wsl::operations::source_acquisition::WslAcquisitionSource;
    use crate::models::SourceType;
    use crate::runtime::source_acquisition::SourceDiscoveryService;

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn saved_paths_reject_directory_links_even_when_already_catalogued() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("source");
        let outside = temp.path().join("outside");
        for parent in [&root, &outside] {
            fs::create_dir_all(parent.join("real/demo")).unwrap();
            fs::write(
                parent.join("real/demo/SKILL.md"),
                b"---\nname: demo\ndescription: Demo\n---\n",
            )
            .unwrap();
        }
        for (name, destination) in [
            ("alias", root.join("real")),
            ("escape", outside.join("real")),
            ("leaf", root.join("real/demo")),
        ] {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&destination, root.join(name)).unwrap();
            #[cfg(windows)]
            junction::create(&destination, root.join(name)).unwrap();
        }
        let manager = Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000_000,
            },
            || 1_000,
        ));
        let discovery = manager
            .discover_with_retained_source(
                EnvironmentRef::Native,
                "source",
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::Native {
                        root,
                        ref_revision: None,
                    },
                    DiscoverySourceDescriptor {
                        source: "repo".into(),
                        source_type: "git".into(),
                        source_url: None,
                        ref_name: None,
                        ref_kind: None,
                        redirected_download_host: None,
                    },
                    BTreeMap::from([(
                        "alias/demo/SKILL.md".into(),
                        DiscoverySkillSnapshot {
                            skill_name: "demo".into(),
                            install_dir_name: "demo".into(),
                            relative_path: "alias/demo/SKILL.md".into(),
                            plugin_name: None,
                            source_metadata_fingerprint: "observed".into(),
                        },
                    )]),
                    (),
                ),
            )
            .await
            .unwrap();
        let selected = SelectedPayloadAcquisitionService::new(manager);
        for path in ["alias/demo", "escape/demo", "leaf"] {
            let result = selected
                .ensure_saved_path(&discovery, path, CancellationSignal::default())
                .await;
            assert!(
                matches!(result, Err(AppError::CapabilityUnavailable { ref capability, .. }) if capability == "sourceDirectoryLinks"),
                "{path}: {result:?}"
            );
            let resolved = selected
                .resolve_saved_skill_path(&discovery, "demo", path, CancellationSignal::default())
                .await;
            assert!(
                matches!(resolved, Err(AppError::CapabilityUnavailable { ref capability, .. }) if capability == "sourceDirectoryLinks"),
                "{path}: {resolved:?}"
            );
        }
        selected
            .ensure_saved_path(&discovery, "real/demo", CancellationSignal::default())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn saved_path_is_acquired_beyond_default_discovery_depth() {
        let source = tempdir().unwrap();
        let folder = "one/two/three/four/five/six/seven/deep";
        fs::create_dir_all(source.path().join(folder)).unwrap();
        fs::write(
            source.path().join(folder).join("skill.md"),
            b"---\nname: deep\ndescription: Deep Skill\n---\ncontent",
        )
        .unwrap();
        let manager = Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000_000,
            },
            || 1_000,
        ));
        let discovery = manager
            .discover_with_retained_source(
                EnvironmentRef::Native,
                "immutable-source",
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::Native {
                        root: source.path().to_path_buf(),
                        ref_revision: Some("commit".into()),
                    },
                    DiscoverySourceDescriptor {
                        source: "https://example.com/tools.git".into(),
                        source_type: "git".into(),
                        source_url: Some("https://example.com/tools.git".into()),
                        ref_name: None,
                        ref_kind: None,
                        redirected_download_host: None,
                    },
                    BTreeMap::new(),
                    (),
                ),
            )
            .await
            .unwrap();
        let acquisition = SelectedPayloadAcquisitionService::new(manager.clone());
        assert_eq!(
            acquisition
                .resolve_saved_skill_path(&discovery, "deep", folder, CancellationSignal::default())
                .await
                .unwrap(),
            format!("{folder}/SKILL.md")
        );
        assert!(
            matches!(acquisition.resolve_saved_skill_path(&discovery, "previous-name", folder, CancellationSignal::default()).await, Err(AppError::UpstreamSkillNameChanged { actual_name, .. }) if actual_name == "deep")
        );
        let cancelled = CancellationSignal::default();
        cancelled.cancel();
        assert_eq!(
            acquisition
                .resolve_saved_skill_path(&discovery, "deep", folder, cancelled)
                .await,
            Err(AppError::MutationCancelled)
        );
        fs::create_dir_all(source.path().join("unreadable/SKILL.md")).unwrap();
        assert!(matches!(
            acquisition
                .resolve_saved_skill_path(
                    &discovery,
                    "deep",
                    "unreadable",
                    CancellationSignal::default()
                )
                .await,
            Err(AppError::Io { .. })
        ));
        acquisition
            .ensure_saved_path(&discovery, folder, CancellationSignal::default())
            .await
            .unwrap();
        let handles = acquisition
            .acquire(AcquireSelectedPayloadsRequest {
                discovery_session: discovery.clone(),
                skill_paths: vec![format!("{folder}/SKILL.md")],
            })
            .await
            .unwrap();
        assert_eq!(
            manager
                .pin_verified(&handles[0])
                .await
                .unwrap()
                .planning_metadata()
                .skill_name,
            "deep"
        );
        assert!(matches!(
            acquisition
                .ensure_saved_path(&discovery, "absent", CancellationSignal::default())
                .await,
            Err(AppError::PathNotFound { .. })
        ));
        fs::write(source.path().join(folder).join("skill.md"), b"malformed").unwrap();
        assert!(matches!(
            acquisition
                .acquire(AcquireSelectedPayloadsRequest {
                    discovery_session: discovery,
                    skill_paths: vec![format!("{folder}/SKILL.md")]
                })
                .await,
            Err(AppError::StalePayload)
        ));
    }
    use crate::runtime::wsl_source::{build_wsl_discovery_catalog, wsl_acquisition_source};

    fn valid_skill(name: &str) -> Vec<u8> {
        format!("---\nname: {name}\ndescription: Demo\n---\n").into_bytes()
    }

    fn zip_entries(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut bytes);
            for (path, content) in entries {
                writer
                    .start_file(*path, zip::write::SimpleFileOptions::default())
                    .expect("zip entry");
                writer.write_all(content).expect("zip content");
            }
            writer.finish().expect("finish zip");
        }
        bytes.into_inner()
    }

    fn tar_entries(entries: &[(&str, &[u8])], gzip: bool) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for (path, content) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, *path, *content)
                    .expect("tar entry");
            }
            builder.finish().expect("finish tar");
        }
        if !gzip {
            return tar_bytes;
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar_bytes).expect("gzip tar");
        encoder.finish().expect("finish gzip")
    }

    #[test]
    fn direct_download_materializes_skill_markdown_and_supported_archives() {
        let cases = [
            ("skill-md", valid_skill("single")),
            (
                "zip",
                zip_entries(&[
                    ("alpha/SKILL.md", &valid_skill("alpha")),
                    ("beta/SKILL.md", &valid_skill("beta")),
                ]),
            ),
            (
                "tar",
                tar_entries(&[("demo/SKILL.md", &valid_skill("demo"))], false),
            ),
            (
                "tar-gz",
                tar_entries(&[("demo/SKILL.md", &valid_skill("demo"))], true),
            ),
        ];

        for (case, bytes) in cases {
            let materialized =
                materialize_download(&bytes).unwrap_or_else(|error| panic!("{case}: {error}"));
            let discovered =
                crate::core::discover_skills(materialized.path(), None, DiscoverOptions::default())
                    .unwrap_or_else(|error| panic!("{case}: {error}"));
            assert!(!discovered.is_empty(), "{case}");
        }
    }

    #[test]
    fn direct_download_rejects_archive_path_collisions() {
        for bytes in [
            zip_entries(&[
                ("demo/SKILL.md", &valid_skill("demo")),
                ("demo/./SKILL.md", &valid_skill("other")),
            ]),
            zip_entries(&[("demo", b"file"), ("demo/SKILL.md", &valid_skill("demo"))]),
            zip_entries(&[
                ("Demo/SKILL.md", &valid_skill("demo")),
                ("demo/skill.md", &valid_skill("other")),
            ]),
        ] {
            assert!(matches!(
                materialize_download(&bytes),
                Err(AppError::DirectDownloadFailed { .. })
            ));
        }
    }

    #[test]
    fn direct_download_rejects_unsafe_paths_and_archive_links() {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_link_name("../outside").unwrap();
            header.set_cksum();
            builder
                .append_data(&mut header, "demo/SKILL.md", std::io::empty())
                .unwrap();
            builder.finish().unwrap();
        }

        for bytes in [
            zip_entries(&[("../SKILL.md", &valid_skill("demo"))]),
            zip_entries(&[("C:\\SKILL.md", &valid_skill("demo"))]),
            tar_bytes,
        ] {
            assert!(matches!(
                materialize_download(&bytes),
                Err(AppError::DirectDownloadFailed { .. })
            ));
        }

        let mut hard_link = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut hard_link);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Link);
            header.set_size(0);
            header.set_mode(0o644);
            header.set_link_name("other/SKILL.md").unwrap();
            header.set_cksum();
            builder
                .append_data(&mut header, "demo/SKILL.md", std::io::empty())
                .unwrap();
            builder.finish().unwrap();
        }
        assert!(matches!(
            materialize_download(&hard_link),
            Err(AppError::DirectDownloadFailed { .. })
        ));
    }

    #[tokio::test]
    async fn shared_http_attempt_state_machine_covers_wsl_success_cancel_and_double_failure() {
        let download_calls = AtomicUsize::new(0);
        let success = attempt_wellknown_then_download(
            async { Err::<&str, _>(WellKnownFetchError::unproven(AppError::NoSkillsFound)) },
            || {
                download_calls.fetch_add(1, Ordering::SeqCst);
                async { Ok("downloaded") }
            },
            "WSL",
        )
        .await
        .unwrap();
        assert_eq!(success, "downloaded");
        assert_eq!(download_calls.load(Ordering::SeqCst), 1);

        let cancelled_calls = AtomicUsize::new(0);
        let cancelled = attempt_wellknown_then_download(
            async { Err::<(), _>(WellKnownFetchError::unproven(AppError::MutationCancelled)) },
            || {
                cancelled_calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            "WSL",
        )
        .await;
        assert_eq!(cancelled, Err(AppError::MutationCancelled));
        assert_eq!(cancelled_calls.load(Ordering::SeqCst), 0);

        let failure = attempt_wellknown_then_download(
            async {
                Err::<(), _>(WellKnownFetchError::unproven(
                    AppError::DirectDownloadFailed {
                        reason: crate::error::DirectDownloadFailureReason::NotFound,
                    },
                ))
            },
            || async {
                Err::<(), _>(AppError::DirectDownloadFailed {
                    reason: crate::error::DirectDownloadFailureReason::ArchiveTooLarge,
                })
            },
            "WSL",
        )
        .await;
        assert!(matches!(
            failure,
            Err(AppError::SourceAcquisitionFailed {
                well_known_reason: SourceAcquisitionFailureReason::NotFound,
                download_reason: SourceAcquisitionFailureReason::LimitExceeded,
            })
        ));

        let scope_download_calls = AtomicUsize::new(0);
        let scope_error = attempt_wellknown_then_download(
            async {
                Err::<(), _>(WellKnownFetchError::catalog_established(
                    AppError::WellKnownScopeNotFound {
                        scope_path: "/team".to_string(),
                        root_url: "https://example.com".to_string(),
                    },
                ))
            },
            || {
                scope_download_calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            "Native",
        )
        .await;
        assert_eq!(
            scope_error,
            Err(AppError::WellKnownScopeNotFound {
                scope_path: "/team".to_string(),
                root_url: "https://example.com".to_string(),
            })
        );
        assert_eq!(scope_download_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn established_well_known_catalog_failure_does_not_fall_back_to_download() {
        let download_calls = AtomicUsize::new(0);

        let result = attempt_wellknown_then_download(
            async {
                Err::<(), _>(WellKnownFetchError::catalog_established(
                    AppError::NoSkillsFound,
                ))
            },
            || {
                download_calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            "Native",
        )
        .await;

        assert_eq!(result, Err(AppError::NoSkillsFound));
        assert_eq!(download_calls.load(Ordering::SeqCst), 0);
    }

    #[derive(Default)]
    struct SourceAcquiringStorage {
        payloads: Mutex<HashMap<PayloadStorageKey, SkillPayload>>,
        acquisitions: AtomicUsize,
        stores: AtomicUsize,
        upstream_revision: Option<String>,
        acquisition_pause: Option<Arc<crate::payload_storage_test_support::PayloadIoPause>>,
        source_paths: HashMap<String, PathBuf>,
    }

    impl SourceAcquiringStorage {
        fn native_source_path<'a>(&'a self, source_root: &'a str) -> &'a Path {
            self.source_paths
                .get(source_root)
                .map(PathBuf::as_path)
                .unwrap_or_else(|| Path::new(source_root))
        }
    }

    impl PayloadSessionStorage for SourceAcquiringStorage {
        fn acquire_from_source_path<'a>(
            &'a self,
            key: &'a PayloadStorageKey,
            source_root: &'a str,
            _cancellation: Option<CancellationSignal>,
        ) -> PayloadStorageFuture<'a, Result<BackendAcquiredPayload, AppError>> {
            Box::pin(async move {
                self.acquisitions.fetch_add(1, Ordering::SeqCst);
                if let Some(pause) = &self.acquisition_pause {
                    pause.pause().await;
                }
                let payload = build_skill_payload(self.native_source_path(source_root))?;
                let acquired = BackendAcquiredPayload {
                    manifest: payload.manifest(),
                    total_bytes: payload.blobs.values().map(|blob| blob.len() as u64).sum(),
                    computed_hash: compute_cli_project_hash_from_payload(&payload)?,
                    portable_hash: crate::core::skill_payload::compute_profile_hash_from_payload(
                        &payload,
                        ContentHashProfile::PortableV2,
                    )?,
                };
                self.payloads
                    .lock()
                    .expect("payloads")
                    .insert(key.clone(), payload);
                Ok(acquired)
            })
        }

        fn store<'a>(
            &'a self,
            key: &'a PayloadStorageKey,
            payload: SkillPayload,
        ) -> PayloadStorageFuture<'a, Result<u64, AppError>> {
            Box::pin(async move {
                self.stores.fetch_add(1, Ordering::SeqCst);
                let bytes = payload.blobs.values().map(|blob| blob.len() as u64).sum();
                self.payloads
                    .lock()
                    .expect("payloads")
                    .insert(key.clone(), payload);
                Ok(bytes)
            })
        }

        fn source_metadata_fingerprint<'a>(
            &'a self,
            source_root: &'a str,
        ) -> PayloadStorageFuture<'a, Result<String, AppError>> {
            Box::pin(async move {
                compute_source_metadata_fingerprint(self.native_source_path(source_root))
            })
        }

        fn source_upstream_revision<'a>(
            &'a self,
            _repository_root: &'a str,
            _skill_path: &'a str,
        ) -> PayloadStorageFuture<'a, Result<Option<String>, AppError>> {
            Box::pin(async move { Ok(self.upstream_revision.clone()) })
        }

        fn verify<'a>(
            &'a self,
            key: &'a PayloadStorageKey,
        ) -> PayloadStorageFuture<
            'a,
            Result<Option<crate::core::skill_payload::SkillPayloadManifest>, AppError>,
        > {
            Box::pin(async move {
                Ok(self
                    .payloads
                    .lock()
                    .expect("payloads")
                    .get(key)
                    .map(SkillPayload::manifest))
            })
        }

        fn read_blob<'a>(
            &'a self,
            key: &'a PayloadStorageKey,
            blob_id: &'a str,
        ) -> PayloadStorageFuture<'a, Result<Option<Vec<u8>>, AppError>> {
            Box::pin(async move {
                Ok(self
                    .payloads
                    .lock()
                    .expect("payloads")
                    .get(key)
                    .and_then(|payload| payload.blobs.get(blob_id))
                    .cloned())
            })
        }

        fn remove<'a>(
            &'a self,
            key: &'a PayloadStorageKey,
        ) -> PayloadStorageFuture<'a, Result<(), AppError>> {
            Box::pin(async move {
                self.payloads.lock().expect("payloads").remove(key);
                Ok(())
            })
        }

        fn remove_session<'a>(
            &'a self,
            session_id: &'a str,
        ) -> PayloadStorageFuture<'a, Result<(), AppError>> {
            Box::pin(async move {
                self.payloads
                    .lock()
                    .expect("payloads")
                    .retain(|key, _| key.session_id() != session_id);
                Ok(())
            })
        }
    }

    #[test]
    fn source_environment_routing_keeps_well_known_on_native_and_git_local_in_wsl() {
        let git = parse_source("owner/repo#main").expect("git");
        let local = parse_source("/home/alice/code/skills").expect("local");
        let well_known = parse_source("https://skills.example.com").expect("well-known");

        assert_eq!(git.source_type, SourceType::GitHub);
        assert_eq!(
            wsl_acquisition_source(&git).expect("WSL git"),
            WslAcquisitionSource::Git {
                url: git.url.clone(),
                git_ref: Some("main".to_string()),
            }
        );
        assert_eq!(
            wsl_acquisition_source(&local).expect("WSL local"),
            WslAcquisitionSource::Local {
                native_path: "/home/alice/code/skills".to_string(),
            }
        );
        assert!(matches!(
            wsl_acquisition_source(&well_known),
            Err(AppError::InvalidSource { .. })
        ));
    }

    #[test]
    fn planning_metadata_does_not_treat_payload_hash_as_github_revision() {
        let metadata = planning_metadata(
            &DiscoverySourceDescriptor {
                source: "owner/repo".to_string(),
                source_type: "github".to_string(),
                source_url: Some("https://github.com/owner/repo.git".to_string()),
                ref_name: None,
                ref_kind: None,
                redirected_download_host: None,
            },
            &DiscoverySkillSnapshot {
                skill_name: "demo".to_string(),
                install_dir_name: "demo".to_string(),
                relative_path: "skills/demo".to_string(),
                plugin_name: None,
                source_metadata_fingerprint: "fingerprint".to_string(),
            },
            "payload-sha256".to_string(),
            "portable".into(),
            None,
            None,
        );

        assert_eq!(metadata.computed_hash, "payload-sha256");
        assert_eq!(metadata.upstream_revision, None);
    }

    #[test]
    fn planning_metadata_keeps_generic_git_computed_hash_out_of_upstream_revision() {
        let metadata = planning_metadata(
            &DiscoverySourceDescriptor {
                source: "example.com/owner/repo".to_string(),
                source_type: "git".to_string(),
                source_url: Some("https://example.com/owner/repo.git".to_string()),
                ref_name: Some("main".to_string()),
                ref_kind: None,
                redirected_download_host: None,
            },
            &DiscoverySkillSnapshot {
                skill_name: "demo".to_string(),
                install_dir_name: "demo".to_string(),
                relative_path: "skills/demo".to_string(),
                plugin_name: None,
                source_metadata_fingerprint: "fingerprint".to_string(),
            },
            "cli-computed-hash".to_string(),
            "portable".into(),
            None,
            None,
        );

        assert_eq!(metadata.computed_hash, "cli-computed-hash");
        assert_eq!(metadata.upstream_revision, None);
        assert_eq!(metadata.global_skill_folder_hash(), "portable");
    }

    #[test]
    fn wsl_discovery_matches_native_paths_internal_filter_and_plugin_metadata() {
        use crate::environment::wsl::operations::scan::{
            ScanResponse, ScannedEntry, ScannedEntryKind,
        };

        let file = |relative_path: &str, content: &[u8]| ScannedEntry {
            root_index: 0,
            relative_path: relative_path.to_string(),
            kind: ScannedEntryKind::File,
            resolved_target: None,
            size: content.len() as u64,
            mode: 0o644,
            modified_seconds: 10,
            content_bytes: content.to_vec(),
            truncated: false,
            error_code: None,
        };
        let response = ScanResponse {
            entries: vec![
                file(
                    ".claude-plugin/plugin.json",
                    br#"{"name":"toolkit","skills":["./skills/demo"]}"#,
                ),
                file(
                    "skills/demo/SKILL.md",
                    b"---\nname: demo\ndescription: Demo\n---\n",
                ),
                file(
                    "skills/private/SKILL.md",
                    b"---\nname: private\ndescription: Private\nmetadata:\n  internal: true\n---\n",
                ),
                file(
                    "skills/other-private/SKILL.md",
                    b"---\nname: other-private\ndescription: Other private\nmetadata:\n  internal: true\n---\n",
                ),
                file("skills/broken/SKILL.md", b"not frontmatter"),
            ],
            root_count: 1,
            total_content_bytes: 0,
        };

        let (discovered, catalog) = build_wsl_discovery_catalog(
            &response,
            None,
            &InternalSkillVisibility::PublicOnly,
            false,
        )
        .expect("catalog");

        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].relative_path, "skills/demo/SKILL.md");
        assert_eq!(discovered[0].plugin_name.as_deref(), Some("toolkit"));
        assert_eq!(
            catalog
                .get("skills/demo/SKILL.md")
                .and_then(|skill| skill.plugin_name.as_deref()),
            Some("toolkit")
        );

        let exact = InternalSkillVisibility::resolve(
            &SourceSelectionIntent {
                wildcard_requested: false,
                explicit_skill_names: vec!["private".to_string()],
            },
            None,
            false,
        );
        assert!(build_wsl_discovery_catalog(&response, None, &exact, false).is_err());
        let mut response = response;
        response
            .entries
            .retain(|entry| entry.relative_path != "skills/broken/SKILL.md");
        let (discovered, catalog) =
            build_wsl_discovery_catalog(&response, None, &exact, false).expect("exact catalog");
        assert_eq!(
            discovered
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["demo", "private"])
        );
        assert_eq!(
            catalog
                .values()
                .map(|skill| skill.skill_name.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["demo", "private"])
        );
    }

    #[test]
    fn explicit_internal_duplicate_keeps_complete_catalog_priority() {
        use crate::core::discovery::{DiscoveryDocument, DiscoveryInventory};
        let inventory = DiscoveryInventory {
            search_prefix: PathBuf::new(),
            marketplace_document: None,
            plugin_document: None,
            local_lock_document: None,
            skills_sh_document: None,
            skill_documents: vec![
                DiscoveryDocument {
                    relative_path: "SKILL.md".into(),
                    content:
                        b"---\nname: demo\ndescription: root\nmetadata:\n  internal: true\n---\n"
                            .to_vec(),
                },
                DiscoveryDocument {
                    relative_path: "skills/demo/SKILL.md".into(),
                    content: b"---\nname: demo\ndescription: public\n---\n".to_vec(),
                },
            ],
        };
        let public = InternalSkillVisibility::PublicOnly
            .select(&inventory, false)
            .unwrap();
        assert_eq!(public[0].relative_path, "skills/demo/SKILL.md");
        let explicit = InternalSkillVisibility::Explicit(["demo".into()].into())
            .select(&inventory, false)
            .unwrap();
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].relative_path, "SKILL.md");
    }

    #[test]
    fn internal_visibility_policy_keeps_wildcard_public_and_exact_names_narrow() {
        let exact = InternalSkillVisibility::resolve(
            &SourceSelectionIntent {
                wildcard_requested: false,
                explicit_skill_names: vec!["private-one".to_string()],
            },
            Some("private-two"),
            false,
        );
        assert!(exact.allows("public", false));
        assert!(exact.allows("private-one", true));
        assert!(exact.allows("private-two", true));
        assert!(!exact.allows("private-three", true));

        let wildcard = InternalSkillVisibility::resolve(
            &SourceSelectionIntent {
                wildcard_requested: true,
                explicit_skill_names: vec!["private-one".to_string()],
            },
            Some("private-two"),
            false,
        );
        assert!(wildcard.allows("public", false));
        assert!(!wildcard.allows("private-one", true));
        assert!(!wildcard.allows("private-two", true));

        let all = InternalSkillVisibility::resolve(&SourceSelectionIntent::default(), None, true);
        assert!(all.allows("private-three", true));
    }

    #[test]
    fn native_catalog_contains_only_public_and_explicit_internal_skills() {
        let source = tempdir().expect("source");
        for (name, internal) in [
            ("public", false),
            ("private-one", true),
            ("private-two", true),
        ] {
            let directory = source.path().join(name);
            fs::create_dir_all(&directory).expect("skill directory");
            fs::write(
                directory.join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: Demo\n{}---\n",
                    if internal {
                        "metadata:\n  internal: true\n"
                    } else {
                        ""
                    }
                ),
            )
            .expect("skill document");
        }

        let visibility = InternalSkillVisibility::resolve(
            &SourceSelectionIntent {
                wildcard_requested: false,
                explicit_skill_names: vec!["private-one".to_string()],
            },
            None,
            false,
        );
        let (discovered, catalog) = build_discovery_catalog(
            source.path(),
            None,
            &visibility,
            false,
            &CancellationSignal::default(),
        )
        .expect("catalog");

        assert_eq!(
            discovered
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["private-one", "public"])
        );
        assert_eq!(
            catalog
                .values()
                .map(|skill| skill.skill_name.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["private-one", "public"])
        );
    }

    #[test]
    fn wsl_discovery_supports_a_source_root_that_is_itself_a_skill() {
        use crate::environment::wsl::operations::scan::{
            ScanResponse, ScannedEntry, ScannedEntryKind,
        };

        let response = ScanResponse {
            entries: vec![ScannedEntry {
                root_index: 0,
                relative_path: "SKILL.md".to_string(),
                kind: ScannedEntryKind::File,
                resolved_target: None,
                size: 42,
                mode: 0o644,
                modified_seconds: 10,
                content_bytes: b"---\nname: demo\ndescription: Demo\n---\n".to_vec(),
                truncated: false,
                error_code: None,
            }],
            root_count: 1,
            total_content_bytes: 42,
        };

        let (discovered, _) = build_wsl_discovery_catalog(
            &response,
            None,
            &InternalSkillVisibility::PublicOnly,
            false,
        )
        .expect("catalog");

        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].relative_path, "SKILL.md");
    }

    #[test]
    fn wsl_discovery_uses_priority_results_without_unrelated_recursive_matches() {
        use crate::environment::wsl::operations::scan::{
            ScanResponse, ScannedEntry, ScannedEntryKind,
        };

        let file = |relative_path: &str, content: &[u8]| ScannedEntry {
            root_index: 0,
            relative_path: relative_path.to_string(),
            kind: ScannedEntryKind::File,
            resolved_target: None,
            size: content.len() as u64,
            mode: 0o644,
            modified_seconds: 10,
            content_bytes: content.to_vec(),
            truncated: false,
            error_code: None,
        };
        let response = ScanResponse {
            entries: vec![
                file(
                    "skills/demo/SKILL.md",
                    b"---\nname: demo\ndescription: Demo\n---\n",
                ),
                file(
                    "examples/unrelated/SKILL.md",
                    b"---\nname: unrelated\ndescription: Unrelated\n---\n",
                ),
            ],
            root_count: 1,
            total_content_bytes: 0,
        };

        let (discovered, _) = build_wsl_discovery_catalog(
            &response,
            None,
            &InternalSkillVisibility::PublicOnly,
            false,
        )
        .expect("catalog");

        assert_eq!(
            discovered
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["demo"]
        );
    }

    #[test]
    fn wsl_valid_root_skill_shadows_nested_candidates() {
        use crate::environment::wsl::operations::scan::{
            ScanResponse, ScannedEntry, ScannedEntryKind,
        };

        let file = |relative_path: &str, content: &[u8]| ScannedEntry {
            root_index: 0,
            relative_path: relative_path.to_string(),
            kind: ScannedEntryKind::File,
            resolved_target: None,
            size: content.len() as u64,
            mode: 0o644,
            modified_seconds: 10,
            content_bytes: content.to_vec(),
            truncated: false,
            error_code: None,
        };
        let response = ScanResponse {
            entries: vec![
                file("SKILL.md", b"---\nname: root\ndescription: Root\n---\n"),
                file(
                    "skills/nested/SKILL.md",
                    b"---\nname: nested\ndescription: Nested\n---\n",
                ),
            ],
            root_count: 1,
            total_content_bytes: 0,
        };

        let (discovered, _) = build_wsl_discovery_catalog(
            &response,
            None,
            &InternalSkillVisibility::PublicOnly,
            false,
        )
        .expect("catalog");

        assert_eq!(
            discovered
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["root"]
        );
    }

    #[test]
    fn wsl_full_depth_keeps_nested_candidates_beside_root_skill() {
        use crate::environment::wsl::operations::scan::{
            ScanResponse, ScannedEntry, ScannedEntryKind,
        };

        let file = |relative_path: &str, content: &[u8]| ScannedEntry {
            root_index: 0,
            relative_path: relative_path.to_string(),
            kind: ScannedEntryKind::File,
            resolved_target: None,
            size: content.len() as u64,
            mode: 0o644,
            modified_seconds: 10,
            content_bytes: content.to_vec(),
            truncated: false,
            error_code: None,
        };
        let response = ScanResponse {
            entries: vec![
                file("SKILL.md", b"---\nname: root\ndescription: Root\n---\n"),
                file(
                    "plugins/example/skills/deep/SKILL.md",
                    b"---\nname: deep\ndescription: Deep\n---\n",
                ),
            ],
            root_count: 1,
            total_content_bytes: 0,
        };

        let (discovered, _) = build_wsl_discovery_catalog(
            &response,
            None,
            &InternalSkillVisibility::PublicOnly,
            true,
        )
        .expect("catalog");

        assert_eq!(
            discovered
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["root", "deep"]
        );
    }

    #[test]
    fn wsl_locked_root_skill_continues_discovery_inside_the_selected_subpath() {
        use crate::environment::wsl::operations::scan::{
            ScanResponse, ScannedEntry, ScannedEntryKind,
        };

        let file = |root_index: u32, relative_path: &str, content: &[u8]| ScannedEntry {
            root_index,
            relative_path: relative_path.to_string(),
            kind: ScannedEntryKind::File,
            resolved_target: None,
            size: content.len() as u64,
            mode: 0o644,
            modified_seconds: 10,
            content_bytes: content.to_vec(),
            truncated: false,
            error_code: None,
        };
        let response = ScanResponse {
            entries: vec![
                file(
                    0,
                    "SKILL.md",
                    b"---\nname: demo\ndescription: Installed\n---\n",
                ),
                file(
                    0,
                    "nested/SKILL.md",
                    b"---\nname: source\ndescription: Source\n---\n",
                ),
                file(
                    1,
                    "",
                    br#"{"version":1,"skills":{"demo":{"source":"owner/repo"}}}"#,
                ),
            ],
            root_count: 2,
            total_content_bytes: 0,
        };

        let (discovered, _) = build_wsl_discovery_catalog(
            &response,
            Some(".agents/skills/demo"),
            &InternalSkillVisibility::PublicOnly,
            false,
        )
        .expect("catalog");

        assert_eq!(
            discovered
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["source"]
        );
        assert_eq!(
            discovered[0].relative_path,
            ".agents/skills/demo/nested/SKILL.md"
        );
    }

    #[tokio::test]
    async fn native_source_fingerprint_checks_payload_entry_types_at_preparation() {
        let source = tempdir().unwrap();
        let root = source.path().join("demo");
        fs::create_dir_all(root.join("metadata.json")).unwrap();
        fs::write(root.join("SKILL.md"), valid_skill("demo")).unwrap();
        let names = [".git", "__pycache__", "__pypackages__"];
        for name in names {
            fs::write(root.join(name), b"original").unwrap();
        }
        for name in names.into_iter().chain(["metadata.json/ignored"]) {
            let result = acquire_after_source_edit(source.path(), &root.join(name)).await;
            if name == "metadata.json/ignored" {
                assert!(result.is_ok(), "{result:?}");
            } else {
                assert!(
                    matches!(result, Err(AppError::StalePayload)),
                    "{name}: {result:?}"
                );
            }
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn native_source_fingerprint_tracks_directory_link_projection() {
        let source = tempdir().unwrap();
        let root = source.path().join("demo");
        let excluded = root.join("metadata.json");
        fs::create_dir_all(&excluded).unwrap();
        fs::write(root.join("SKILL.md"), valid_skill("demo")).unwrap();
        let guide = excluded.join("guide.md");
        fs::write(&guide, b"original").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&excluded, root.join("docs")).unwrap();
        #[cfg(windows)]
        junction::create(&excluded, root.join("docs")).unwrap();
        let result = acquire_after_source_edit(source.path(), &guide).await;
        assert!(matches!(result, Err(AppError::StalePayload)), "{result:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_source_fingerprint_tracks_file_link_projection() {
        let source = tempdir().unwrap();
        let root = source.path().join("demo");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("SKILL.md"), valid_skill("demo")).unwrap();
        let excluded = root.join("metadata.json");
        fs::write(&excluded, b"original").unwrap();
        std::os::unix::fs::symlink(&excluded, root.join("guide.md")).unwrap();
        let result = acquire_after_source_edit(source.path(), &excluded).await;
        assert!(matches!(result, Err(AppError::StalePayload)), "{result:?}");
    }

    #[cfg(unix)]
    #[test]
    fn native_source_fingerprint_defers_unsafe_links_to_payload_preparation() {
        let source = tempdir().unwrap();
        let root = source.path().join("demo");
        fs::create_dir(&root).unwrap();
        let outside = source.path().join("outside");
        fs::write(&outside, b"original").unwrap();
        for target in [&root, &outside] {
            let link = root.join("linked");
            std::os::unix::fs::symlink(target, &link).unwrap();
            let observed = compute_source_metadata_fingerprint(&root).unwrap();
            fs::write(&outside, b"outside change").unwrap();
            assert_eq!(
                observed,
                compute_source_metadata_fingerprint(&root).unwrap()
            );
            assert!(matches!(
                build_skill_payload(&root),
                Err(AppError::UnsafeSourceLink { .. })
            ));
            fs::remove_file(link).unwrap();
            fs::write(&outside, b"original").unwrap();
        }
    }

    async fn acquire_after_source_edit(
        source: &Path,
        edited: &Path,
    ) -> Result<Vec<AcquiredPayloadHandle>, AppError> {
        let manager = Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 8,
                max_bytes: 1024 * 1024,
            },
            || 1_000,
        ));
        let observed = SourceDiscoveryService::with_git_transport(
            manager.clone(),
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport),
        )
        .discover_with_selection(
            EnvironmentRef::Native,
            source.to_string_lossy().into_owned(),
            SourceSelectionIntent::default(),
            |_| {},
        )
        .await
        .unwrap();
        fs::write(edited, b"changed after discovery").unwrap();
        SelectedPayloadAcquisitionService::new(manager)
            .acquire(AcquireSelectedPayloadsRequest {
                discovery_session: observed.discovery_session,
                skill_paths: vec!["demo/SKILL.md".into()],
            })
            .await
    }

    #[tokio::test]
    async fn native_selected_acquisition_returns_immutable_handles_with_complete_metadata() {
        let source = tempdir().expect("source");
        let skill_root = source.path().join("skills/demo");
        fs::create_dir_all(skill_root.join("scripts")).expect("scripts");
        fs::write(skill_root.join("SKILL.md"), b"---\nname: demo\n---\n").expect("skill");
        fs::write(skill_root.join("scripts/run.sh"), b"#!/bin/sh\n").expect("script");
        let fingerprint = compute_source_metadata_fingerprint(&skill_root).expect("fingerprint");
        let mut skills = BTreeMap::new();
        skills.insert(
            "skills/demo".to_string(),
            DiscoverySkillSnapshot {
                skill_name: "demo".to_string(),
                install_dir_name: "demo".to_string(),
                relative_path: "skills/demo".to_string(),
                plugin_name: Some("examples".to_string()),
                source_metadata_fingerprint: fingerprint,
            },
        );
        let manager = Arc::new(PayloadSessionManager::new(
            Arc::new(InMemoryPayloadSessionStorage::default()),
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            || 1_000,
        ));
        let discovery = manager
            .discover_with_source(
                EnvironmentRef::Native,
                "source-fingerprint",
                Arc::new(InMemoryPayloadSessionStorage::default()),
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::Native {
                        root: source.path().to_path_buf(),
                        ref_revision: None,
                    },
                    DiscoverySourceDescriptor {
                        source: "owner/repo".to_string(),
                        source_type: "github".to_string(),
                        source_url: Some("https://github.com/owner/repo.git".to_string()),
                        ref_name: Some("main".to_string()),
                        ref_kind: None,
                        redirected_download_host: None,
                    },
                    skills,
                    source,
                ),
            )
            .await
            .expect("discovery");
        let service = SelectedPayloadAcquisitionService::new(manager.clone());
        let request = AcquireSelectedPayloadsRequest {
            discovery_session: discovery,
            skill_paths: vec!["skills/demo".to_string()],
        };

        let first = service.acquire(request.clone()).await.expect("acquire");
        let second = service.acquire(request).await.expect("reacquire");

        assert_eq!(first[0].session_id, second[0].session_id);
        assert_eq!(first[0].payload_id, second[0].payload_id);
        assert_eq!(first.len(), 1);
        let lease = manager.pin_verified(&first[0]).await.expect("pin");
        let metadata = lease.planning_metadata();
        assert_eq!(metadata.skill_name, "demo");
        assert_eq!(metadata.install_dir_name, "demo");
        assert_eq!(metadata.source, "owner/repo");
        assert_eq!(metadata.source_type, "github");
        assert_eq!(
            metadata.source_url.as_deref(),
            Some("https://github.com/owner/repo.git")
        );
        assert_eq!(metadata.ref_name.as_deref(), Some("main"));
        assert_eq!(metadata.skill_path, "skills/demo");
        assert_eq!(metadata.plugin_name.as_deref(), Some("examples"));
        assert_eq!(metadata.upstream_revision, None);
        assert_eq!(metadata.computed_hash.len(), 64);
        assert_eq!(lease.manifest().entries.len(), 3);
    }

    #[tokio::test]
    async fn wsl_selected_acquisition_stays_in_the_source_backend() {
        let source = tempdir().expect("source");
        let skill_root = source.path().join("skills/demo");
        fs::create_dir_all(skill_root.join("assets")).expect("assets");
        fs::write(skill_root.join("SKILL.md"), b"skill").expect("skill");
        fs::write(skill_root.join("assets/data.bin"), [0, 159, 146, 150]).expect("asset");
        let fingerprint = compute_source_metadata_fingerprint(&skill_root).expect("fingerprint");
        let mut skills = BTreeMap::new();
        skills.insert(
            "skills/demo".to_string(),
            DiscoverySkillSnapshot {
                skill_name: "demo".to_string(),
                install_dir_name: "demo".to_string(),
                relative_path: "skills/demo".to_string(),
                plugin_name: None,
                source_metadata_fingerprint: fingerprint,
            },
        );
        let default_storage = Arc::new(InMemoryPayloadSessionStorage::default());
        let wsl_storage = Arc::new(SourceAcquiringStorage {
            upstream_revision: Some("a".repeat(40)),
            ..SourceAcquiringStorage::default()
        });
        let manager = Arc::new(PayloadSessionManager::new(
            default_storage,
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            || 2_000,
        ));
        let linux_root = source.path().to_string_lossy().to_string();
        let discovery = manager
            .discover_with_source(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu-24.04".to_string(),
                },
                "wsl-source-fingerprint",
                wsl_storage.clone(),
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::WslNative {
                        distro_name: "Ubuntu-24.04".to_string(),
                        linux_root,
                        ref_revision: None,
                    },
                    DiscoverySourceDescriptor {
                        source: "owner/repo".to_string(),
                        source_type: "github".to_string(),
                        source_url: Some("git@github.com:owner/repo.git".to_string()),
                        ref_name: None,
                        ref_kind: None,
                        redirected_download_host: None,
                    },
                    skills,
                    source,
                ),
            )
            .await
            .expect("discovery");
        let service = SelectedPayloadAcquisitionService::new(manager.clone());

        let request = AcquireSelectedPayloadsRequest {
            discovery_session: discovery,
            skill_paths: vec!["skills/demo".to_string()],
        };
        let handles = service.acquire(request.clone()).await.expect("acquire");
        let repeated = service.acquire(request.clone()).await.expect("reacquire");

        assert_eq!(wsl_storage.acquisitions.load(Ordering::SeqCst), 1);
        assert_eq!(handles[0].payload_id, repeated[0].payload_id);
        let lease = manager.pin_verified(&handles[0]).await.expect("pin");
        assert_eq!(lease.planning_metadata().computed_hash.len(), 64);
        assert_eq!(
            lease.planning_metadata().upstream_revision.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert!(lease
            .manifest()
            .entries
            .iter()
            .any(|entry| entry.relative_path == "assets/data.bin"));

        fs::write(skill_root.join("assets/data.bin"), b"changed").expect("mutate Source");
        assert!(matches!(
            service.acquire(request).await,
            Err(AppError::StalePayload)
        ));
    }

    #[tokio::test]
    async fn wsl_selected_preparation_is_shared_and_survives_an_abandoned_caller() {
        use crate::payload_storage_test_support::PayloadIoPause;
        use std::sync::atomic::AtomicU64;

        let source = tempdir().unwrap();
        let skill_root = source.path().join("skills").join("demo");
        fs::create_dir_all(&skill_root).unwrap();
        fs::write(skill_root.join("SKILL.md"), b"skill").unwrap();
        let fingerprint = compute_source_metadata_fingerprint(&skill_root).unwrap();
        let pause = Arc::new(PayloadIoPause::default());
        let storage = Arc::new(SourceAcquiringStorage {
            acquisition_pause: Some(pause.clone()),
            source_paths: HashMap::from([("/source/skills/demo".to_string(), skill_root.clone())]),
            ..Default::default()
        });
        let now = Arc::new(AtomicU64::new(1_000));
        let manager = Arc::new(PayloadSessionManager::new(
            Arc::new(InMemoryPayloadSessionStorage::default()),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 1,
                max_bytes: 1024 * 1024,
            },
            {
                let now = now.clone();
                move || now.load(Ordering::SeqCst)
            },
        ));
        let discovery = manager
            .discover_with_source(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                },
                "source-v1",
                storage.clone(),
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::WslNative {
                        distro_name: "Ubuntu".to_string(),
                        linux_root: "/source".to_string(),
                        ref_revision: None,
                    },
                    DiscoverySourceDescriptor {
                        source: "owner/repo".to_string(),
                        source_type: "git".to_string(),
                        source_url: None,
                        ref_name: None,
                        ref_kind: None,
                        redirected_download_host: None,
                    },
                    BTreeMap::from([(
                        "skills/demo".to_string(),
                        DiscoverySkillSnapshot {
                            skill_name: "demo".to_string(),
                            install_dir_name: "demo".to_string(),
                            relative_path: "skills/demo".to_string(),
                            plugin_name: None,
                            source_metadata_fingerprint: fingerprint,
                        },
                    )]),
                    source,
                ),
            )
            .await
            .unwrap();
        let request = AcquireSelectedPayloadsRequest {
            discovery_session: discovery,
            skill_paths: vec!["skills/demo".to_string()],
        };
        let first = tokio::spawn({
            let service = SelectedPayloadAcquisitionService::new(manager.clone());
            let request = request.clone();
            async move { service.acquire(request).await }
        });
        pause.wait_until_started().await;
        let service = SelectedPayloadAcquisitionService::new(manager.clone());
        let second = service.acquire(request);
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        assert_eq!(storage.acquisitions.load(Ordering::SeqCst), 1);
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        pause.resume();

        let handles = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .unwrap()
            .unwrap();
        let lease = manager.pin_verified(&handles[0]).await.unwrap();
        assert!(lease
            .load_payload()
            .await
            .unwrap()
            .blobs
            .values()
            .any(|bytes| bytes == b"skill"));
        drop(lease);
        now.store(1_101, Ordering::SeqCst);
        assert_eq!(manager.cleanup().await.unwrap(), 1);
        assert!(
            !skill_root.exists(),
            "source owner is released after completed I/O"
        );
    }

    #[tokio::test]
    async fn wsl_direct_download_bridges_the_materialized_payload_into_wsl_storage() {
        let source = tempdir().expect("download source");
        fs::write(
            source.path().join("SKILL.md"),
            b"---\nname: demo\ndescription: Demo\n---\n",
        )
        .expect("skill");
        let fingerprint = compute_source_metadata_fingerprint(source.path()).expect("fingerprint");
        let storage = Arc::new(SourceAcquiringStorage::default());
        let manager = Arc::new(PayloadSessionManager::new(
            Arc::new(InMemoryPayloadSessionStorage::default()),
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            || 2_500,
        ));
        let discovery = manager
            .discover_with_source(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu-24.04".to_string(),
                },
                "wsl-download-fingerprint",
                storage.clone(),
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::Native {
                        root: source.path().to_path_buf(),
                        ref_revision: None,
                    },
                    DiscoverySourceDescriptor {
                        source: "https://example.com/SKILL.md".to_string(),
                        source_type: "download".to_string(),
                        source_url: Some("https://example.com/SKILL.md".to_string()),
                        ref_name: None,
                        ref_kind: None,
                        redirected_download_host: None,
                    },
                    BTreeMap::from([(
                        "SKILL.md".to_string(),
                        DiscoverySkillSnapshot {
                            skill_name: "demo".to_string(),
                            install_dir_name: "demo".to_string(),
                            relative_path: "SKILL.md".to_string(),
                            plugin_name: None,
                            source_metadata_fingerprint: fingerprint,
                        },
                    )]),
                    source,
                ),
            )
            .await
            .expect("discovery");

        let handles = SelectedPayloadAcquisitionService::new(manager.clone())
            .acquire(AcquireSelectedPayloadsRequest {
                discovery_session: discovery,
                skill_paths: vec!["SKILL.md".to_string()],
            })
            .await
            .expect("bridge payload");

        assert_eq!(storage.acquisitions.load(Ordering::SeqCst), 0);
        assert_eq!(storage.stores.load(Ordering::SeqCst), 1);
        let lease = manager.pin_verified(&handles[0]).await.expect("pin");
        assert_eq!(lease.planning_metadata().source_type, "download");
        assert_eq!(lease.planning_metadata().upstream_revision, None);
    }

    #[tokio::test]
    async fn native_root_skill_discovery_acquires_complete_directory_payload() {
        let source = tempdir().expect("source");
        let skill_root = source.path();
        fs::create_dir_all(skill_root.join("scripts")).expect("scripts");
        fs::create_dir_all(skill_root.join("assets")).expect("assets");
        fs::write(
            skill_root.join("SKILL.md"),
            b"---\nname: demo\ndescription: Demo skill\n---\n",
        )
        .expect("skill");
        fs::write(skill_root.join("scripts/run.sh"), b"#!/bin/sh\necho demo\n").expect("script");
        fs::write(skill_root.join("assets/data.bin"), [0, 159, 146, 150]).expect("asset");
        let manager = Arc::new(PayloadSessionManager::new(
            Arc::new(InMemoryPayloadSessionStorage::default()),
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            || 3_000,
        ));
        let discovery_service = SourceDiscoveryService::with_git_transport(
            manager.clone(),
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport),
        );

        let fetched = discovery_service
            .discover(
                EnvironmentRef::Native,
                source.path().to_string_lossy().to_string(),
                |_| {},
            )
            .await
            .expect("discover");

        assert_eq!(fetched.skills.len(), 1);
        assert_eq!(fetched.skills[0].relative_path, "SKILL.md");
        assert_eq!(
            fetched.discovery_session.environment,
            EnvironmentRef::Native
        );
        let selected_path = fetched.skills[0].relative_path.clone();
        let handles = SelectedPayloadAcquisitionService::new(manager.clone())
            .acquire(AcquireSelectedPayloadsRequest {
                discovery_session: fetched.discovery_session,
                skill_paths: vec![selected_path],
            })
            .await
            .expect("selected payload");
        assert_eq!(handles.len(), 1);
        let lease = manager.pin_verified(&handles[0]).await.expect("pin");
        assert_eq!(lease.planning_metadata().upstream_revision, None);
        assert!(lease
            .manifest()
            .entries
            .iter()
            .any(|entry| entry.relative_path == "scripts/run.sh"));
        assert!(lease
            .manifest()
            .entries
            .iter()
            .any(|entry| entry.relative_path == "assets/data.bin"));
    }

    #[tokio::test]
    async fn explicit_source_selection_searches_complete_scope_before_normalizing() {
        let source = tempdir().unwrap();
        for (folder, name) in [
            ("", "Code Review"),
            ("a/b/c/d/e/f", "code_review"),
            ("unrelated/deep", "private-other"),
        ] {
            let dir = source.path().join(folder);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: test\nmetadata:\n  internal: {}\n---\nbody",
                    !folder.is_empty()
                ),
            )
            .unwrap();
        }
        let manager = Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            || 1_000,
        ));
        let service = SourceDiscoveryService::with_git_transport(
            manager.clone(),
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport),
        );
        let result = service
            .discover_with_selection(
                EnvironmentRef::Native,
                source.path().to_string_lossy().to_string(),
                SourceSelectionIntent {
                    wildcard_requested: false,
                    explicit_skill_names: vec!["code_review".into()],
                },
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            result
                .skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Code Review", "code_review"]
        );
        assert_eq!(
            result.selection_result.as_ref().unwrap().matched_names,
            ["code_review"]
        );
        let payloads = SelectedPayloadAcquisitionService::new(manager)
            .acquire(AcquireSelectedPayloadsRequest {
                discovery_session: result.discovery_session,
                skill_paths: vec!["a/b/c/d/e/f/SKILL.md".into()],
            })
            .await
            .unwrap();
        assert_eq!(payloads.len(), 1);
        let ambiguous = service
            .discover_with_selection(
                EnvironmentRef::Native,
                source.path().to_string_lossy().to_string(),
                SourceSelectionIntent {
                    wildcard_requested: false,
                    explicit_skill_names: vec!["code-review".into(), "missing".into()],
                },
                |_| {},
            )
            .await
            .unwrap();
        let selection = ambiguous.selection_result.unwrap();
        assert!(selection.matched_names.is_empty());
        assert_eq!(selection.unmatched_inputs, ["missing"]);
        assert_eq!(
            selection.ambiguous_inputs[0].candidate_names,
            ["Code Review", "code_review"]
        );
        let wildcard = service
            .discover_with_selection(
                EnvironmentRef::Native,
                source.path().to_string_lossy().to_string(),
                SourceSelectionIntent {
                    wildcard_requested: true,
                    explicit_skill_names: vec!["code_review".into()],
                },
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(wildcard.skills.len(), 1);
        fs::write(
            source.path().join("unrelated/deep/SKILL.md"),
            vec![b'x'; 256 * 1024 + 1],
        )
        .unwrap();
        assert!(service
            .discover_with_selection(
                EnvironmentRef::Native,
                source.path().to_string_lossy().to_string(),
                SourceSelectionIntent {
                    wildcard_requested: false,
                    explicit_skill_names: vec!["code_review".into()],
                },
                |_| {}
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn hidden_internal_skill_cannot_be_acquired_from_a_public_discovery_session() {
        let source = tempdir().expect("source");
        for (name, internal) in [("public", false), ("private", true)] {
            let directory = source.path().join(name);
            fs::create_dir_all(&directory).expect("skill directory");
            fs::write(
                directory.join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: Demo\n{}---\n",
                    if internal {
                        "metadata:\n  internal: true\n"
                    } else {
                        ""
                    }
                ),
            )
            .expect("skill document");
        }
        let manager = Arc::new(PayloadSessionManager::new(
            Arc::new(InMemoryPayloadSessionStorage::default()),
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            || 4_000,
        ));
        let discovery_service = SourceDiscoveryService::with_git_transport(
            manager.clone(),
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport),
        );
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Global,
        };

        let public = discovery_service
            .discover_with_selection(
                context.environment.clone(),
                source.path().to_string_lossy().to_string(),
                SourceSelectionIntent::default(),
                |_| {},
            )
            .await
            .expect("public discovery");
        assert_eq!(
            public
                .skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            vec!["public"]
        );
        let hidden = SelectedPayloadAcquisitionService::new(manager.clone())
            .acquire(AcquireSelectedPayloadsRequest {
                discovery_session: public.discovery_session,
                skill_paths: vec!["private/SKILL.md".to_string()],
            })
            .await;
        assert!(matches!(hidden, Err(AppError::StalePayload)));

        let exact = discovery_service
            .discover_with_selection(
                context.environment,
                source.path().to_string_lossy().to_string(),
                SourceSelectionIntent {
                    wildcard_requested: false,
                    explicit_skill_names: vec!["private".to_string()],
                },
                |_| {},
            )
            .await
            .expect("exact discovery");
        assert_eq!(
            exact
                .skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["private", "public"])
        );
    }
}
