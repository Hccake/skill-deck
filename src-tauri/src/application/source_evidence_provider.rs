use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::application::git_transport::GitSourceTransport;
use crate::application::github_access::GithubTreeAccess;
use crate::application::payload_session::{DiscoverySourceLocation, PayloadSessionManager};
use crate::application::source_acquisition::{
    AcquireSelectedPayloadsRequest, GitSourceDiscovery, InternalSkillVisibility,
    SelectedPayloadAcquisitionService, SourceDiscoveryPolicy,
};
use crate::application::source_evidence::{
    EvidenceDetectionFailure, EvidenceDetectionOutcome, EvidenceDetectionRequest,
    EvidenceFailureReason, EvidenceFuture, EvidenceMember, RemoteEvidenceEntry,
    RemoteEvidenceObservation, RemoteSnapshotId, SkillRevision, SourceEvidenceDetector,
};
use crate::application::source_snapshot_reuse::{PayloadAcquisitionKey, SourceSnapshotReuseIndex};
use crate::application::wellknown_access::WellKnownAccess;
#[cfg(test)]
use crate::application::wsl_source_access::UnavailableWslSourceAccess;
use crate::application::wsl_source_access::WslSourceAccess;
use crate::core::mutation::CancellationSignal;
use crate::core::skill_paths::normalize_skill_folder_path;
use crate::core::source_identity::{NormalizedRef, SourceProvider};
use crate::core::{GithubTreeFailure, GithubTreeFetchOutcome};
use crate::environment::types::EnvironmentRef;
use crate::error::AppError;
#[cfg(test)]
use crate::models::{ParsedSource, SourceType};
use crate::runtime::download::RuntimeDownloadAccess;

pub struct RuntimeSourceEvidenceDetector {
    payloads: Arc<PayloadSessionManager>,
    snapshots: Arc<SourceSnapshotReuseIndex>,
    github: Arc<dyn GithubTreeAccess>,
    git_transport: Arc<dyn GitSourceTransport>,
    wsl_source: Arc<dyn WslSourceAccess>,
    wellknown: Arc<dyn WellKnownAccess>,
    download: RuntimeDownloadAccess,
}

impl RuntimeSourceEvidenceDetector {
    pub fn new(
        payloads: Arc<PayloadSessionManager>,
        snapshots: Arc<SourceSnapshotReuseIndex>,
        github: Arc<dyn GithubTreeAccess>,
        git_transport: Arc<dyn GitSourceTransport>,
        wsl_source: Arc<dyn WslSourceAccess>,
        wellknown: Arc<dyn WellKnownAccess>,
        download: RuntimeDownloadAccess,
    ) -> Self {
        Self {
            payloads,
            snapshots,
            github,
            git_transport,
            wsl_source,
            wellknown,
            download,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_git_transport(
        payloads: Arc<PayloadSessionManager>,
        snapshots: Arc<SourceSnapshotReuseIndex>,
        git_transport: Arc<dyn GitSourceTransport>,
    ) -> Self {
        Self {
            payloads,
            snapshots,
            github: Arc::new(UnavailableGithubAccess),
            git_transport,
            wsl_source: Arc::new(UnavailableWslSourceAccess),
            wellknown: Arc::new(crate::application::wellknown_access::UnavailableWellKnownAccess),
            download: RuntimeDownloadAccess::for_test(),
        }
    }

    #[cfg(test)]
    fn with_github_access(
        payloads: Arc<PayloadSessionManager>,
        snapshots: Arc<SourceSnapshotReuseIndex>,
        github: Arc<dyn GithubTreeAccess>,
    ) -> Self {
        Self {
            payloads,
            snapshots,
            github,
            git_transport: Arc::new(
                crate::application::git_transport::UnavailableGitSourceTransport,
            ),
            wsl_source: Arc::new(UnavailableWslSourceAccess),
            wellknown: Arc::new(crate::application::wellknown_access::UnavailableWellKnownAccess),
            download: RuntimeDownloadAccess::for_test(),
        }
    }

    #[cfg(test)]
    fn with_github_and_git_access(
        payloads: Arc<PayloadSessionManager>,
        snapshots: Arc<SourceSnapshotReuseIndex>,
        github: Arc<dyn GithubTreeAccess>,
        git_transport: Arc<dyn GitSourceTransport>,
    ) -> Self {
        Self {
            payloads,
            snapshots,
            github,
            git_transport,
            wsl_source: Arc::new(UnavailableWslSourceAccess),
            wellknown: Arc::new(crate::application::wellknown_access::UnavailableWellKnownAccess),
            download: RuntimeDownloadAccess::for_test(),
        }
    }

    async fn detect_github(
        &self,
        request: EvidenceDetectionRequest,
        previous: Option<RemoteEvidenceEntry>,
        cancellation: CancellationSignal,
    ) -> Result<EvidenceDetectionOutcome, AppError> {
        let saved_ref = resolved_ref(&request.key.normalized_ref);
        // 未分类的十六进制名称必须由 Git 先区分真实分支与提交。
        if environment_engine::git_ref::is_full_commit(&saved_ref) {
            return self
                .detect_github_by_clone(request, previous, cancellation)
                .await;
        }
        let pinned = environment_engine::git_ref::pinned_commit(&saved_ref);
        let requested_ref = match (&request.key.normalized_ref, pinned) {
            (_, Some(commit)) => commit.to_string(),
            (NormalizedRef::Named(name), None) if !name.starts_with("refs/") => {
                format!("refs/heads/{name}")
            }
            _ => saved_ref.clone(),
        };
        let validation = previous
            .as_ref()
            .filter(|entry| evidence_covers_requested_paths(entry, &request.requested_skill_paths))
            .and_then(|entry| entry.provider_validation.as_deref());
        let mut outcome = self
            .github
            .fetch_tree(request.key.remote.repository(), &requested_ref, validation)
            .await;
        if matches!(outcome, GithubTreeFetchOutcome::NotModified) && previous.is_none() {
            outcome = self
                .github
                .fetch_tree(request.key.remote.repository(), &requested_ref, None)
                .await;
        }
        match outcome {
            GithubTreeFetchOutcome::Modified(snapshot) => {
                if pinned.is_some_and(|commit| !commit.eq_ignore_ascii_case(&snapshot.ref_revision))
                {
                    return self
                        .detect_github_by_clone(request, previous, cancellation)
                        .await;
                }
                let catalog = snapshot
                    .entries
                    .iter()
                    .filter(|entry| {
                        entry.entry_type == "blob"
                            && entry
                                .path
                                .rsplit('/')
                                .next()
                                .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
                    })
                    .map(|entry| normalize_skill_folder_path(&entry.path))
                    .collect::<BTreeSet<_>>();
                if request
                    .requested_skill_paths
                    .iter()
                    .any(|member| !catalog.contains(&member.path))
                {
                    return self
                        .detect_github_by_clone(request, previous, cancellation)
                        .await;
                }
                let requested = request
                    .requested_skill_paths
                    .into_iter()
                    .map(|member| member.path);
                let tree_revisions = snapshot
                    .entries
                    .iter()
                    .filter(|entry| entry.entry_type == "tree")
                    .map(|entry| {
                        (
                            normalize_skill_folder_path(&entry.path),
                            entry.revision.clone(),
                        )
                    })
                    .collect::<BTreeMap<_, _>>();
                let skill_revisions = requested
                    .filter_map(|path| {
                        (if path.is_empty() {
                            Some(snapshot.root_tree_revision.clone())
                        } else {
                            tree_revisions.get(&path).cloned()
                        })
                        .map(|revision| (path, SkillRevision::GitTreeOid(revision)))
                    })
                    .collect();
                Ok(EvidenceDetectionOutcome::Modified(
                    RemoteEvidenceObservation {
                        location_catalog: None,
                        snapshot_id: RemoteSnapshotId::new(
                            request.key.normalized_ref,
                            requested_ref,
                            snapshot.ref_revision,
                        ),
                        provider_validation: snapshot.validation,
                        catalog_complete: true,
                        member_failures: BTreeMap::new(),
                        complete_skill_path_catalog: catalog,
                        skill_revisions,
                    },
                ))
            }
            GithubTreeFetchOutcome::NotModified => match previous {
                Some(_) => Ok(EvidenceDetectionOutcome::NotModified),
                None => {
                    self.detect_github_by_clone(request, None, cancellation)
                        .await
                }
            },
            GithubTreeFetchOutcome::Incomplete => {
                self.detect_github_by_clone(request, previous, cancellation)
                    .await
            }
            GithubTreeFetchOutcome::RateLimited { retry_at_epoch_ms } => Ok(failure(
                EvidenceFailureReason::RateLimited,
                "GitHub rate limit reached",
                retry_at_epoch_ms,
                true,
            )),
            GithubTreeFetchOutcome::Failed(GithubTreeFailure::Network) => Ok(failure(
                EvidenceFailureReason::Network,
                "GitHub tree request failed",
                None,
                false,
            )),
            GithubTreeFetchOutcome::Failed(GithubTreeFailure::ProxyConfiguration) => {
                Err(AppError::InvalidProxySettings {
                    code: "configurationUnavailable".into(),
                })
            }
            GithubTreeFetchOutcome::Failed(
                GithubTreeFailure::AuthenticationRequired
                | GithubTreeFailure::NotFoundOrUnauthorized
                | GithubTreeFailure::SourceUnavailable,
            ) => {
                self.detect_github_by_clone(request, previous, cancellation)
                    .await
            }
        }
    }

    async fn detect_github_by_clone(
        &self,
        request: EvidenceDetectionRequest,
        previous: Option<RemoteEvidenceEntry>,
        cancellation: CancellationSignal,
    ) -> Result<EvidenceDetectionOutcome, AppError> {
        if cancellation.is_cancelled() {
            return Err(AppError::MutationCancelled);
        }
        self.detect_from_source(request, previous, cancellation)
            .await
    }

    async fn detect_from_source(
        &self,
        request: EvidenceDetectionRequest,
        previous: Option<RemoteEvidenceEntry>,
        cancellation: CancellationSignal,
    ) -> Result<EvidenceDetectionOutcome, AppError> {
        let source = request.acquisition.source().to_string();
        let provider = request.key.remote.provider().clone();
        let parsed = request.acquisition.parsed_source(&provider);
        let environment = request.environment.clone();
        let acquisition_key = PayloadAcquisitionKey::new(
            request.acquisition_transport_identity.clone(),
            request.key.normalized_ref.clone(),
            &environment,
        );
        let generation = self.snapshots.begin_acquisition();
        let retained = previous
            .as_ref()
            .filter(|_| provider != SourceProvider::Download)
            .and_then(|_| {
                self.snapshots
                    .candidate(&acquisition_key, self.payloads.as_ref())
            });
        let reusable = if let Some(candidate) = retained {
            let probe_source = source.clone();
            let probe_ref = request.acquisition.git_ref().map(ToString::to_string);
            let probe_cancellation = cancellation.clone();
            let probed = match &environment {
                EnvironmentRef::Native => {
                    let git_transport = Arc::clone(&self.git_transport);
                    tokio::task::spawn_blocking(move || {
                        git_transport.probe_ref_revision(
                            &probe_source,
                            probe_ref.as_deref(),
                            probe_cancellation,
                        )
                    })
                    .await
                    .map_err(|error| AppError::ExecutionFailed {
                        message: format!("Git ref probe task failed: {error}"),
                    })?
                }
                EnvironmentRef::Wsl { distro_name } => {
                    self.wsl_source
                        .probe_ref(
                            distro_name,
                            &probe_source,
                            probe_ref.as_deref(),
                            probe_cancellation,
                        )
                        .await
                }
            };
            match probed {
                Ok(ref_revision) => {
                    if candidate.ref_revision != ref_revision {
                        self.snapshots.invalidate_candidate(
                            &acquisition_key,
                            &candidate,
                            generation,
                        );
                    }
                    self.snapshots
                        .find(&acquisition_key, &ref_revision, self.payloads.as_ref())
                        .map(|discovery| (discovery, ref_revision))
                }
                Err(
                    error @ (AppError::MutationCancelled
                    | AppError::InvalidProxySettings { .. }
                    | AppError::StaleEnvironment
                    | AppError::EnvironmentUnavailable { .. }),
                ) => return Err(error),
                Err(error) => return Ok(git_failure(error)),
            }
        } else {
            None
        };

        let (discovery_session, ref_revision) = match reusable {
            Some(reusable) => reusable,
            None => {
                let policy = SourceDiscoveryPolicy {
                    allow_empty_catalog: true,
                    selected_skill_names: None,
                    full_depth: true,
                    internal_skill_visibility: InternalSkillVisibility::All,
                };
                let discovery = if provider == SourceProvider::Download {
                    self.download
                        .discover(
                            self.payloads.clone(),
                            self.wsl_source.as_ref(),
                            environment.clone(),
                            parsed,
                            policy,
                            cancellation.clone(),
                        )
                        .await
                } else {
                    GitSourceDiscovery::new(
                        self.payloads.clone(),
                        Arc::clone(&self.git_transport),
                        Arc::clone(&self.wsl_source),
                    )
                    .discover(
                        environment.clone(),
                        parsed,
                        source,
                        policy,
                        |_| {},
                        cancellation.clone(),
                    )
                    .await
                };
                let discovery = match discovery {
                    Ok(discovery) => discovery,
                    Err(
                        error @ (AppError::MutationCancelled
                        | AppError::InvalidProxySettings { .. }),
                    ) => return Err(error),
                    Err(error @ AppError::CapabilityUnavailable { .. }) => return Err(error),
                    Err(error) => {
                        return if provider == SourceProvider::Download {
                            Err(error)
                        } else {
                            Ok(git_failure(error))
                        }
                    }
                };
                let snapshot = self
                    .payloads
                    .source_snapshot(&discovery.discovery_session)?;
                let ref_revision =
                    discovery_ref_revision(snapshot.location()).ok_or_else(|| {
                        AppError::GitCloneFailed {
                            message: "cloned source has no resolvable HEAD revision".to_string(),
                        }
                    })?;
                (discovery.discovery_session, ref_revision)
            }
        };

        let result = async {
            let selected = SelectedPayloadAcquisitionService::new(self.payloads.clone());
            let mut member_failures = BTreeMap::new();
            let paths: BTreeSet<_> = request.requested_skill_paths.iter().map(|member| member.path.clone()).collect();
            for path in &paths {
                if let Err(error) = selected
                    .ensure_saved_path(&discovery_session, path, cancellation.clone())
                    .await
                {
                    if matches!(
                        error,
                        AppError::MutationCancelled
                            | AppError::StaleEnvironment
                            | AppError::EnvironmentUnavailable { .. }
                    ) {
                        return Err(error);
                    }
                    member_failures.insert(
                        path.clone(),
                        match error {
                            AppError::CapabilityUnavailable { capability, .. } if capability == "sourceDirectoryLinks" => {
                                crate::error::SourceAcquisitionFailureReason::DirectoryLinksUnsupported
                            }
                            AppError::PathNotFound { .. } => {
                                crate::error::SourceAcquisitionFailureReason::NotFound
                            }
                            AppError::InvalidSkillMd { .. } | AppError::StalePayload => {
                                crate::error::SourceAcquisitionFailureReason::InvalidContent
                            }
                            _ => crate::error::SourceAcquisitionFailureReason::Unavailable,
                        },
                    );
                }
            }
            let location_catalog = if member_failures.values().any(|reason| *reason == crate::error::SourceAcquisitionFailureReason::NotFound) {
                match selected.update_location_catalog(&discovery_session, cancellation.clone()).await {
                    Ok(catalog) => Some(catalog),
                    Err(AppError::MutationCancelled) => return Err(AppError::MutationCancelled),
                    Err(_) => {
                        for failure in member_failures.values_mut() {
                            if *failure == crate::error::SourceAcquisitionFailureReason::NotFound {
                                *failure = crate::error::SourceAcquisitionFailureReason::Unavailable;
                            }
                        }
                        None
                    }
                }
            } else { None };
            let snapshot = self.payloads.source_snapshot(&discovery_session)?;
            let catalog = snapshot
                .skills()
                .map(|skill| normalize_skill_folder_path(&skill.relative_path))
                .collect::<BTreeSet<_>>();
            let selected_paths = paths
                .iter()
                .filter(|path| !member_failures.contains_key(*path))
                .filter_map(|requested_path| {
                    snapshot
                        .skills()
                        .find(|skill| {
                            normalize_skill_folder_path(&skill.relative_path) == *requested_path
                        })
                        .map(|skill| (requested_path.clone(), skill.relative_path.clone()))
                })
                .collect::<Vec<_>>();
            let mut skill_revisions = BTreeMap::new();
            for (skill_path, relative_path) in selected_paths {
                let acquired = async {
                    let handle = selected
                        .acquire(AcquireSelectedPayloadsRequest {
                            discovery_session: discovery_session.clone(),
                            skill_paths: vec![relative_path],
                        })
                        .await?
                        .into_iter()
                        .next()
                        .ok_or(AppError::StalePayload)?;
                    self.payloads.pin_verified(&handle).await
                }
                .await;
                let lease = match acquired {
                    Ok(lease) => lease,
                    Err(AppError::MutationCancelled) => return Err(AppError::MutationCancelled),
                    Err(_) => {
                        member_failures.insert(
                            skill_path,
                            crate::error::SourceAcquisitionFailureReason::InvalidContent,
                        );
                        continue;
                    }
                };
                let metadata = lease.planning_metadata();
                let revision = if request.key.uses_content() {
                    Some(SkillRevision::original_content(&metadata.skill_name, &metadata.computed_hash, &metadata.portable_hash))
                } else {
                    metadata.upstream_revision.clone().map(SkillRevision::GitTreeOid)
                };
                if let Some(revision) = revision { skill_revisions.insert(skill_path, revision); }
            }

            let requested_ref = request.key.normalized_ref;
            drop(snapshot);
            let resolved_ref = resolved_ref(&requested_ref);
            let snapshot_id = RemoteSnapshotId::new(requested_ref, resolved_ref, ref_revision);
            self.snapshots.remember_if_current(
                acquisition_key, generation, snapshot_id.commit_revision.clone(),
                discovery_session.clone(), Some(cancellation.clone()),
            );
            Ok(EvidenceDetectionOutcome::Modified(
                RemoteEvidenceObservation {
                location_catalog,
                    snapshot_id: snapshot_id.clone(),
                    provider_validation: None,
                    catalog_complete: false,
                    member_failures,
                    complete_skill_path_catalog: catalog.clone(),
                    skill_revisions,
                },
            ))
        }
        .await;
        if let Err(error) = self.payloads.make_source_optional(&discovery_session).await {
            log::warn!("Source retention cleanup will be retried: {error}");
        }
        result
    }

    async fn detect_wellknown(
        &self,
        request: EvidenceDetectionRequest,
        cancellation: CancellationSignal,
    ) -> Result<EvidenceDetectionOutcome, AppError> {
        let skill_names = request
            .requested_skill_paths
            .iter()
            .map(|member| member.path.clone())
            .collect::<Vec<_>>();
        let evidence = match self
            .wellknown
            .check(request.acquisition.source(), &skill_names, &cancellation)
            .await
        {
            Ok(evidence) => evidence,
            Err(error @ (AppError::MutationCancelled | AppError::InvalidProxySettings { .. })) => {
                return Err(error)
            }
            Err(error @ AppError::WellKnownScopeNotFound { .. }) => return Err(error),
            Err(_) => {
                return Ok(failure(
                    EvidenceFailureReason::SourceUnavailable,
                    "Well-known index request failed",
                    None,
                    false,
                ));
            }
        };
        let complete_skill_path_catalog = evidence
            .complete_skill_catalog
            .into_iter()
            .collect::<BTreeSet<_>>();
        let skill_revisions = evidence
            .digests
            .into_iter()
            .map(|(name, digest)| (name, SkillRevision::WellKnownDigest(digest)))
            .collect::<BTreeMap<_, _>>();
        let revision_projection = skill_revisions
            .iter()
            .filter_map(|(name, revision)| match revision {
                SkillRevision::WellKnownDigest(value) => Some((name, value)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let revision = crate::application::mutation::plan::stable_digest(&(
            &evidence.index_url,
            &complete_skill_path_catalog,
            revision_projection,
            evidence.catalog_complete,
            &evidence.member_failures,
        ))?;
        Ok(EvidenceDetectionOutcome::Modified(
            RemoteEvidenceObservation {
                location_catalog: None,
                snapshot_id: RemoteSnapshotId::new(
                    NormalizedRef::Default,
                    "well-known-index",
                    revision,
                ),
                provider_validation: None,
                catalog_complete: evidence.catalog_complete,
                member_failures: evidence.member_failures,
                complete_skill_path_catalog,
                skill_revisions,
            },
        ))
    }
}

#[cfg(test)]
pub(crate) struct UnavailableGithubAccess;

#[cfg(test)]
impl GithubTreeAccess for UnavailableGithubAccess {
    fn fetch_tree<'a>(
        &'a self,
        _repository: &'a str,
        _git_ref: &'a str,
        _validation: Option<&'a str>,
    ) -> crate::application::github_access::GithubTreeFuture<'a> {
        Box::pin(async { GithubTreeFetchOutcome::Failed(crate::core::GithubTreeFailure::Network) })
    }
}

fn discovery_ref_revision(location: &DiscoverySourceLocation) -> Option<String> {
    match location {
        DiscoverySourceLocation::Native { ref_revision, .. }
        | DiscoverySourceLocation::WslNative { ref_revision, .. } => ref_revision.clone(),
    }
}

impl SourceEvidenceDetector for RuntimeSourceEvidenceDetector {
    fn check_started(&self, request: &crate::application::source_evidence::EvidenceCheckRequest) {
        if request.key.remote.provider() == &SourceProvider::Download
            && request.mode == crate::application::source_evidence::EvidenceCheckMode::Force
        {
            self.snapshots
                .revoke_for_download_check(&PayloadAcquisitionKey::new(
                    request.acquisition_transport_identity.clone(),
                    request.key.normalized_ref.clone(),
                    &request.environment,
                ));
        }
    }

    fn detect<'a>(
        &'a self,
        request: EvidenceDetectionRequest,
        _previous: Option<RemoteEvidenceEntry>,
        cancellation: CancellationSignal,
    ) -> EvidenceFuture<'a> {
        Box::pin(async move {
            match (&request.environment, request.key.remote.provider()) {
                (EnvironmentRef::Native, SourceProvider::Github) if !request.key.uses_content() => {
                    self.detect_github(request, _previous, cancellation).await
                }
                (_, SourceProvider::Download) => {
                    match self
                        .detect_from_source(request, _previous, cancellation)
                        .await
                    {
                        Ok(result) => Ok(result),
                        Err(
                            error @ (AppError::MutationCancelled
                            | AppError::InvalidProxySettings { .. }
                            | AppError::EnvironmentUnavailable { .. }
                            | AppError::StaleEnvironment),
                        ) => Err(error),
                        Err(error) => Ok(download_failure(error)),
                    }
                }
                (_, SourceProvider::Github | SourceProvider::Gitlab | SourceProvider::Git) => {
                    self.detect_from_source(request, _previous, cancellation)
                        .await
                }
                (_, SourceProvider::WellKnown) => {
                    self.detect_wellknown(request, cancellation).await
                }
            }
        })
    }
}

fn download_failure(error: AppError) -> EvidenceDetectionOutcome {
    use crate::error::DirectDownloadFailureReason;
    let (reason, deadline, cooldown) = match &error {
        AppError::DownloadRateLimited { retry_at_epoch_ms } => {
            (EvidenceFailureReason::RateLimited, *retry_at_epoch_ms, true)
        }
        AppError::DirectDownloadFailed {
            reason: DirectDownloadFailureReason::AuthenticationRequired,
        } => (EvidenceFailureReason::AuthenticationRequired, None, false),
        AppError::DirectDownloadFailed {
            reason: DirectDownloadFailureReason::Network | DirectDownloadFailureReason::Timeout,
        } => (EvidenceFailureReason::Network, None, false),
        _ => (EvidenceFailureReason::SourceUnavailable, None, false),
    };
    failure(reason, &error.to_string(), deadline, cooldown)
}

fn git_failure(error: AppError) -> EvidenceDetectionOutcome {
    let (reason, retry_at_epoch_ms) = match error {
        AppError::GitAuthFailed { .. } => (EvidenceFailureReason::AuthenticationRequired, None),
        AppError::GitRepoNotFound { .. } => (EvidenceFailureReason::RepositoryNotFound, None),
        AppError::GitRefNotFound { .. } => (EvidenceFailureReason::RefNotFound, None),
        AppError::GitTimeout { .. } | AppError::GitNetworkError { .. } => (
            EvidenceFailureReason::Network,
            Some((chrono::Utc::now().timestamp_millis().max(0) as u64).saturating_add(30_000)),
        ),
        _ => (EvidenceFailureReason::SourceUnavailable, None),
    };
    failure(
        reason,
        "Git source evidence request failed",
        retry_at_epoch_ms,
        false,
    )
}

fn failure(
    reason: EvidenceFailureReason,
    message: &str,
    retry_at_epoch_ms: Option<u64>,
    provider_cooldown: bool,
) -> EvidenceDetectionOutcome {
    EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
        reason,
        message: message.to_string(),
        retry_at_epoch_ms,
        provider_cooldown,
    })
}

fn resolved_ref(normalized_ref: &NormalizedRef) -> String {
    match normalized_ref {
        NormalizedRef::Default => "HEAD".to_string(),
        NormalizedRef::Named(value) => value.clone(),
    }
}

fn evidence_covers_requested_paths(
    evidence: &RemoteEvidenceEntry,
    requested_skill_paths: &BTreeSet<EvidenceMember>,
) -> bool {
    requested_skill_paths.iter().all(|path| {
        !evidence.complete_skill_path_catalog.contains(&path.path)
            || evidence.skill_revisions.contains_key(&path.path)
    })
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn download_auto_check_never_fetches_and_rate_limit_also_blocks_preparation() {
        use crate::application::skill_source::{SavedSkillSource, SkillSourceModule};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/SKILL.md", server.server_addr());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let worker =
            thread::spawn(move || {
                while let Some(request) = server
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap()
                {
                    count.fetch_add(1, Ordering::SeqCst);
                    request
                        .respond(tiny_http::Response::empty(429).with_header(
                            tiny_http::Header::from_bytes("Retry-After", "60").unwrap(),
                        ))
                        .unwrap();
                }
            });
        let payloads = payloads();
        let snapshots = Arc::new(SourceSnapshotReuseIndex::default());
        let transport: Arc<dyn GitSourceTransport> =
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport);
        let coordinator = SourceEvidenceCoordinator::with_clock(
            Arc::new(RuntimeSourceEvidenceDetector::with_git_transport(
                payloads.clone(),
                snapshots.clone(),
                transport.clone(),
            )),
            || 1_000,
        );
        let metadata = crate::core::NormalizedUpdateMetadata {
            record_context: crate::core::InstallationRecordContext::new(
                crate::core::ContentBaselineFormat::LibraryLegacy,
            ),
            source: url.clone(),
            source_url: Some(url),
            source_type: "download".into(),
            skill_path: Some("SKILL.md".into()),
            computed_hash: Some("a".repeat(64)),
            remote_hash: None,
            ref_name: None,
            ref_kind: None,
            well_known_digest: None,
        };
        let identity = SourceIdentity::from_metadata(&metadata).unwrap();
        let mut request = EvidenceCheckRequest {
            environment: EnvironmentRef::Native,
            key: RemoteEvidenceKey::from_identity(&identity),
            throttle_key: ProviderThrottleKey::from_identity(&identity),
            mode: EvidenceCheckMode::Automatic,
            requested_skill_paths: BTreeSet::from([EvidenceMember {
                path: String::new(),
                content: Some((
                    "demo".into(),
                    crate::application::source_evidence::ContentAlgorithm::LegacyV1EnUs,
                )),
            }]),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        };
        assert!(coordinator
            .check(request.clone(), CancellationSignal::default())
            .await
            .unwrap()
            .evidence
            .is_none());
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        request.mode = EvidenceCheckMode::Force;
        let first = coordinator
            .check(request.clone(), CancellationSignal::default())
            .await
            .unwrap();
        let failure = first.last_attempt.unwrap().failure.unwrap();
        assert_eq!(failure.reason, EvidenceFailureReason::RateLimited);
        assert!(failure.provider_cooldown && failure.retry_at_epoch_ms.is_some());
        coordinator
            .check(request, CancellationSignal::default())
            .await
            .unwrap();
        let source = crate::runtime::update_service::RuntimeSkillSourceModule::with_git_transport(
            payloads,
            snapshots,
            coordinator,
            transport,
        );
        let result = source
            .acquire_saved_skills(
                &EnvironmentRef::Native,
                vec![SavedSkillSource {
                    name: "demo".into(),
                    metadata,
                }],
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert!(matches!(
            result[0].result,
            Err(AppError::DownloadRateLimited { .. })
        ));
        worker.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn download_check_reuses_response_but_failed_recheck_revokes_candidate() {
        use crate::application::skill_source::{SavedSkillSource, SkillSourceModule};
        use sha2::{Digest, Sha256};
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/SKILL.md", server.server_addr());
        let body = "---\nname: demo\ndescription: Download fixture\n---\n# Demo\n";
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let server_task =
            thread::spawn(move || {
                while let Some(request) = server
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap()
                {
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    request
                        .respond(
                            tiny_http::Response::from_string(body)
                                .with_status_code(if attempt == 0 { 200 } else { 403 }),
                        )
                        .unwrap();
                }
            });
        let payloads = payloads();
        let snapshots = Arc::new(SourceSnapshotReuseIndex::default());
        let transport: Arc<dyn GitSourceTransport> =
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport);
        let detector = Arc::new(RuntimeSourceEvidenceDetector::with_git_transport(
            payloads.clone(),
            snapshots.clone(),
            transport.clone(),
        ));
        let coordinator = SourceEvidenceCoordinator::new(detector);
        let metadata = crate::core::NormalizedUpdateMetadata {
            record_context: crate::core::InstallationRecordContext::new(
                crate::core::ContentBaselineFormat::LibraryLegacy,
            ),
            source: url.clone(),
            source_type: "download".into(),
            source_url: Some(url),
            ref_name: None,
            ref_kind: None,
            skill_path: Some("SKILL.md".into()),
            computed_hash: Some("a".repeat(64)),
            remote_hash: None,
            well_known_digest: None,
        };
        let identity = SourceIdentity::from_metadata(&metadata).unwrap();
        let request = EvidenceCheckRequest {
            environment: EnvironmentRef::Native,
            key: RemoteEvidenceKey::from_identity(&identity),
            throttle_key: ProviderThrottleKey::from_identity(&identity),
            mode: EvidenceCheckMode::Force,
            requested_skill_paths: BTreeSet::from([EvidenceMember {
                path: String::new(),
                content: Some((
                    "demo".into(),
                    crate::application::source_evidence::ContentAlgorithm::LegacyV1EnUs,
                )),
            }]),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        };
        let evidence = coordinator
            .check(request.clone(), CancellationSignal::default())
            .await
            .unwrap();
        let expected = format!("{:x}", Sha256::digest(format!("SKILL.md{body}").as_bytes()));
        assert_eq!(
            evidence
                .evidence
                .unwrap()
                .skill_revisions
                .get("")
                .and_then(|r| r.content_hash(
                    "demo",
                    crate::application::source_evidence::ContentAlgorithm::LegacyV1EnUs
                )),
            Some(expected.as_str())
        );
        let source = crate::runtime::update_service::RuntimeSkillSourceModule::with_git_transport(
            payloads.clone(),
            snapshots.clone(),
            coordinator.clone(),
            transport,
        );
        let acquired = source
            .acquire_saved_skills(
                &EnvironmentRef::Native,
                vec![SavedSkillSource {
                    name: "demo".into(),
                    metadata: metadata.clone(),
                }],
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let result = acquired[0].result.as_ref().unwrap();
        let member = result
            .validate_member(payloads.as_ref(), &EnvironmentRef::Native, "demo")
            .await
            .unwrap();
        assert_eq!(
            member.source().update.computed_hash.as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let failed = coordinator
            .check(request, CancellationSignal::default())
            .await
            .unwrap();
        assert!(failed.last_attempt.unwrap().failure.is_some());
        assert!(snapshots
            .candidate(
                &PayloadAcquisitionKey::from_identity(&identity, &EnvironmentRef::Native),
                &payloads
            )
            .is_none());
        let retry = source
            .acquire_saved_skills(
                &EnvironmentRef::Native,
                vec![SavedSkillSource {
                    name: "demo".into(),
                    metadata,
                }],
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert!(retry[0].result.is_err());
        assert!(payloads.pin_verified(&result.payloads[0].1).await.is_ok());
        server_task.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }

    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use super::*;
    use crate::application::payload_session::{PayloadSessionLimits, PayloadSessionManager};
    use crate::application::source_evidence::{
        EvidenceCheckMode, EvidenceCheckRequest, EvidenceDetectionOutcome,
        EvidenceDetectionRequest, EvidenceFreshness, ProviderThrottleKey, RemoteEvidenceKey,
        SkillRevision, SourceEvidenceCoordinator, SourceEvidenceDetector,
    };
    use crate::application::source_snapshot_reuse::SourceSnapshotReuseIndex;
    use crate::core::mutation::CancellationSignal;
    use crate::core::parse_source;
    use crate::core::source_identity::SourceIdentity;
    use crate::environment::types::EnvironmentRef;
    use crate::git_fixture::{
        BareSkillRepo, CountingGitTransport, DeterministicGitTransport, SkillTreeFixture,
    };
    use crate::runtime::github_client::GithubApiClient;

    fn payloads() -> Arc<PayloadSessionManager> {
        Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 30 * 60 * 1_000,
                max_sessions: 8,
                max_bytes: 64 * 1024 * 1024,
            },
            || 1_000,
        ))
    }

    #[test]
    fn git_failure_only_schedules_network_retry_for_network_and_timeout_errors() {
        let cases = [
            (
                AppError::GitAuthFailed {
                    message: "credentials rejected".to_string(),
                },
                EvidenceFailureReason::AuthenticationRequired,
                false,
            ),
            (
                AppError::GitRepoNotFound {
                    repo: "acme/missing".to_string(),
                },
                EvidenceFailureReason::RepositoryNotFound,
                false,
            ),
            (
                AppError::GitRefNotFound {
                    ref_name: "missing".to_string(),
                },
                EvidenceFailureReason::RefNotFound,
                false,
            ),
            (
                AppError::GitNetworkError {
                    message: "offline".to_string(),
                },
                EvidenceFailureReason::Network,
                true,
            ),
            (
                AppError::GitTimeout { timeout_secs: 120 },
                EvidenceFailureReason::Network,
                true,
            ),
            (
                AppError::GitCloneFailed {
                    message: "git exited with status 128".to_string(),
                },
                EvidenceFailureReason::SourceUnavailable,
                false,
            ),
        ];

        for (error, expected_reason, expects_retry) in cases {
            let EvidenceDetectionOutcome::Failed(failure) = git_failure(error) else {
                panic!("Git failure must produce failed evidence");
            };
            assert_eq!(failure.reason, expected_reason);
            assert_eq!(failure.retry_at_epoch_ms.is_some(), expects_retry);
        }
    }

    struct HttpResponse {
        status: &'static str,
        headers: Vec<(&'static str, &'static str)>,
        body: &'static str,
    }

    struct HttpFixture {
        addr: SocketAddr,
        requests: Arc<Mutex<Vec<String>>>,
        stopped: Arc<AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl HttpFixture {
        fn new(responses: Vec<HttpResponse>) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let addr = server.server_addr().to_ip().expect("HTTP fixture address");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stopped = Arc::new(AtomicBool::new(false));
            let worker = {
                let requests = requests.clone();
                let stopped = stopped.clone();
                thread::spawn(move || {
                    let mut responses = VecDeque::from(responses);
                    while !stopped.load(Ordering::SeqCst) {
                        let Some(request) = server
                            .recv_timeout(std::time::Duration::from_millis(10))
                            .expect("receive fixture request")
                        else {
                            continue;
                        };
                        let request_text = format!(
                            "{} {} HTTP/1.1\r\n{}\r\n",
                            request.method(),
                            request.url(),
                            request
                                .headers()
                                .iter()
                                .map(|header| format!("{header}\r\n"))
                                .collect::<String>()
                        );
                        requests.lock().unwrap().push(request_text);
                        let response = responses.pop_front().expect("fixture response");
                        let status = response
                            .status
                            .split_whitespace()
                            .next()
                            .and_then(|value| value.parse::<u16>().ok())
                            .expect("fixture status code");
                        let mut reply = tiny_http::Response::from_string(response.body)
                            .with_status_code(status);
                        for (name, value) in response.headers {
                            reply.add_header(
                                tiny_http::Header::from_bytes(name, value)
                                    .expect("fixture response header"),
                            );
                        }
                        request.respond(reply).expect("send fixture response");
                    }
                })
            };
            Self {
                addr,
                requests,
                stopped,
                worker: Some(worker),
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    impl Drop for HttpFixture {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::SeqCst);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn github_request(skill_path: &str) -> EvidenceDetectionRequest {
        let identity = SourceIdentity::from_parsed(
            &parse_source("https://github.com/acme/tools#main").unwrap(),
        )
        .unwrap();
        EvidenceDetectionRequest {
            environment: EnvironmentRef::Native,
            key: RemoteEvidenceKey::from_identity(&identity),
            requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                skill_path.to_string(),
            )]),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        }
    }

    fn github_detector(fixture: &HttpFixture) -> RuntimeSourceEvidenceDetector {
        RuntimeSourceEvidenceDetector::with_github_access(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            Arc::new(GithubApiClient::with_base_url(fixture.base_url())),
        )
    }

    struct CountingDetector {
        inner: RuntimeSourceEvidenceDetector,
        calls: AtomicUsize,
    }

    impl CountingDetector {
        fn new(inner: RuntimeSourceEvidenceDetector) -> Self {
            Self {
                inner,
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl SourceEvidenceDetector for CountingDetector {
        fn detect<'a>(
            &'a self,
            request: EvidenceDetectionRequest,
            previous: Option<RemoteEvidenceEntry>,
            cancellation: CancellationSignal,
        ) -> EvidenceFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.detect(request, previous, cancellation)
        }
    }

    fn github_check_request(mode: EvidenceCheckMode) -> EvidenceCheckRequest {
        github_check_request_for_ref(mode, "main")
    }

    fn github_check_request_for_ref(
        mode: EvidenceCheckMode,
        git_ref: &str,
    ) -> EvidenceCheckRequest {
        let identity = SourceIdentity::from_parsed(
            &parse_source(&format!("https://github.com/acme/tools#{git_ref}")).unwrap(),
        )
        .unwrap();
        EvidenceCheckRequest {
            environment: EnvironmentRef::Native,
            key: RemoteEvidenceKey::from_identity(&identity),
            throttle_key: ProviderThrottleKey::from_identity(&identity),
            mode,
            requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                "skills/alpha".to_string(),
            )]),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        }
    }

    fn successful_github_response() -> HttpResponse {
        HttpResponse {
            status: "200 OK",
            headers: vec![("Content-Type", "application/json"), ("ETag", "tree-v1")],
            body: r#"{"sha":"root-tree-v1","truncated":false,"tree":[{"path":"skills/alpha","type":"tree","sha":"tree-alpha"},{"path":"skills/alpha/SKILL.md","type":"blob","sha":"blob-alpha"}]}"#,
        }
    }

    #[derive(Clone)]
    struct FixedGithubAccess {
        outcome: GithubTreeFetchOutcome,
        cancel_after_fetch: Option<CancellationSignal>,
    }

    #[derive(Default)]
    struct CancelledGitTransport {
        clone_calls: AtomicUsize,
    }

    impl GitSourceTransport for CancelledGitTransport {
        fn clone_source(
            &self,
            _url: &str,
            _git_ref: Option<&str>,
            _on_progress: &(dyn Fn(crate::core::CloneProgress) + Send + Sync),
            _cancellation: CancellationSignal,
        ) -> Result<crate::core::CloneResult, AppError> {
            self.clone_calls.fetch_add(1, Ordering::SeqCst);
            Err(AppError::MutationCancelled)
        }

        fn probe_ref_revision(
            &self,
            _url: &str,
            _git_ref: Option<&str>,
            _cancellation: CancellationSignal,
        ) -> Result<String, AppError> {
            Err(AppError::MutationCancelled)
        }
    }

    impl GithubTreeAccess for FixedGithubAccess {
        fn fetch_tree<'a>(
            &'a self,
            _repository: &'a str,
            _git_ref: &'a str,
            _validation: Option<&'a str>,
        ) -> crate::application::github_access::GithubTreeFuture<'a> {
            Box::pin(async move {
                if let Some(cancellation) = &self.cancel_after_fetch {
                    cancellation.cancel();
                }
                self.outcome.clone()
            })
        }
    }

    struct PinnedGithubAccess {
        commit: String,
    }

    impl GithubTreeAccess for PinnedGithubAccess {
        fn fetch_tree<'a>(
            &'a self,
            _repository: &'a str,
            git_ref: &'a str,
            _validation: Option<&'a str>,
        ) -> crate::application::github_access::GithubTreeFuture<'a> {
            Box::pin(async move {
                assert_eq!(
                    git_ref, self.commit,
                    "GitHub must receive the actual commit ID"
                );
                GithubTreeFetchOutcome::Modified(crate::core::GithubTreeSnapshot {
                    ref_revision: self.commit.clone(),
                    root_tree_revision: "root-tree".into(),
                    validation: None,
                    entries: vec![crate::core::github_api::GithubTreeSnapshotEntry {
                        path: "skills/alpha".into(),
                        entry_type: "tree".into(),
                        revision: "tree-alpha".into(),
                    }],
                })
            })
        }
    }

    #[tokio::test]
    async fn github_pinned_evidence_queries_the_exact_commit() {
        let commit = "a".repeat(40);
        let mut parsed = parse_source(&format!("https://github.com/acme/tools#{commit}")).unwrap();
        parsed.ref_kind = Some(crate::models::GitRefKind::Commit);
        let identity = SourceIdentity::from_parsed(&parsed).unwrap();
        let request = EvidenceDetectionRequest {
            environment: EnvironmentRef::Native,
            key: RemoteEvidenceKey::from_identity(&identity),
            requested_skill_paths: BTreeSet::new(),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        };
        let detector = RuntimeSourceEvidenceDetector::with_github_and_git_access(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            Arc::new(PinnedGithubAccess {
                commit: commit.clone(),
            }),
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport),
        );
        let EvidenceDetectionOutcome::Modified(evidence) = detector
            .detect(request, None, CancellationSignal::default())
            .await
            .unwrap()
        else {
            panic!("expected evidence")
        };
        assert_eq!(evidence.snapshot_id.commit_revision, commit);
    }

    fn github_detector_with_git_fallback(
        outcome: GithubTreeFetchOutcome,
        cancellation: Option<CancellationSignal>,
    ) -> (
        RuntimeSourceEvidenceDetector,
        Arc<CountingGitTransport>,
        BareSkillRepo,
    ) {
        let request = github_request("skills/alpha");
        let remote = BareSkillRepo::new(&["skills/alpha"]);
        let git_transport = Arc::new(CountingGitTransport::for_repo_with_public_source(
            &remote,
            request.acquisition.source(),
        ));
        let detector = RuntimeSourceEvidenceDetector::with_github_and_git_access(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            Arc::new(FixedGithubAccess {
                outcome,
                cancel_after_fetch: cancellation,
            }),
            git_transport.clone(),
        );
        (detector, git_transport, remote)
    }

    struct ScopeNotFoundWellKnownAccess;

    impl WellKnownAccess for ScopeNotFoundWellKnownAccess {
        fn fetch<'a>(
            &'a self,
            _url: &'a str,
            _cancellation: &'a CancellationSignal,
        ) -> crate::application::wellknown_access::WellKnownFetchFuture<'a> {
            Box::pin(async {
                Err(
                    crate::application::wellknown_access::WellKnownFetchError::unproven(
                        AppError::ExecutionFailed {
                            message: "fetch is unused".to_string(),
                        },
                    ),
                )
            })
        }

        fn check<'a>(
            &'a self,
            _url: &'a str,
            _skill_names: &'a [String],
            _cancellation: &'a CancellationSignal,
        ) -> crate::application::wellknown_access::WellKnownCheckFuture<'a> {
            Box::pin(async {
                Err(AppError::WellKnownScopeNotFound {
                    scope_path: "/team".to_string(),
                    root_url: "https://example.com".to_string(),
                })
            })
        }
    }

    #[tokio::test]
    async fn wellknown_scope_not_found_remains_typed_for_update_checks() {
        let identity = SourceIdentity::from_parsed(
            &parse_source("https://example.com/team").expect("well-known source"),
        )
        .expect("source identity");
        let detector = RuntimeSourceEvidenceDetector::new(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            Arc::new(UnavailableGithubAccess),
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport),
            Arc::new(UnavailableWslSourceAccess),
            Arc::new(ScopeNotFoundWellKnownAccess),
            RuntimeDownloadAccess::for_test(),
        );
        let result = detector
            .detect(
                EvidenceDetectionRequest {
                    environment: EnvironmentRef::Native,
                    key: RemoteEvidenceKey::from_identity(&identity),
                    requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                        "alpha".to_string(),
                    )]),
                    acquisition: Arc::new(identity.acquisition().clone()),
                    acquisition_transport_identity: identity.acquisition_transport().clone(),
                },
                None,
                CancellationSignal::default(),
            )
            .await;

        assert!(matches!(
            result,
            Err(AppError::WellKnownScopeNotFound { scope_path, root_url })
                if scope_path == "/team" && root_url == "https://example.com"
        ));
    }

    #[tokio::test]
    async fn github_missing_saved_path_uses_a_complete_single_git_snapshot() {
        let api = GithubTreeFetchOutcome::Modified(crate::core::GithubTreeSnapshot {
            ref_revision: "api-earlier-commit".into(),
            root_tree_revision: "api-earlier-tree".into(),
            validation: Some("api-etag".into()),
            entries: vec![],
        });
        let (detector, transport, remote) = github_detector_with_git_fallback(api, None);
        std::fs::create_dir_all(remote.work.join("tools")).unwrap();
        std::fs::rename(
            remote.work.join("skills/alpha"),
            remote.work.join("tools/alpha"),
        )
        .unwrap();
        remote.publish_worktree("move alpha after the API snapshot");
        let result = detector
            .detect(
                github_request("skills/alpha"),
                None,
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Modified(evidence) = result else {
            panic!("expected complete Git evidence");
        };
        assert_eq!(transport.clone_count(), 1);
        assert_eq!(
            evidence.snapshot_id.commit_revision,
            crate::core::compute_local_ref_revision(&remote.work).unwrap()
        );
        assert_eq!(
            evidence
                .location_catalog
                .unwrap()
                .resolve("alpha")
                .unwrap()
                .unwrap()
                .path,
            "tools/alpha/SKILL.md"
        );
        assert!(evidence.provider_validation.is_none());
        assert!(!evidence.skill_revisions.contains_key("skills/alpha"));
    }

    #[tokio::test]
    async fn github_private_source_falls_back_to_git_for_non_authoritative_api_failures() {
        for api_outcome in [
            GithubTreeFetchOutcome::Failed(GithubTreeFailure::AuthenticationRequired),
            GithubTreeFetchOutcome::Failed(GithubTreeFailure::NotFoundOrUnauthorized),
            GithubTreeFetchOutcome::Failed(GithubTreeFailure::SourceUnavailable),
            GithubTreeFetchOutcome::Incomplete,
        ] {
            let (detector, git_transport, _remote) =
                github_detector_with_git_fallback(api_outcome, None);

            let outcome = detector
                .detect(
                    github_request("skills/alpha"),
                    None,
                    CancellationSignal::default(),
                )
                .await
                .unwrap();

            let EvidenceDetectionOutcome::Modified(evidence) = outcome else {
                panic!("Git fallback should produce evidence, got {outcome:?}");
            };
            assert!(matches!(
                evidence.skill_revisions.get("skills/alpha"),
                Some(SkillRevision::GitTreeOid(revision)) if !revision.is_empty()
            ));
            assert_eq!(git_transport.clone_count(), 1);
        }
    }

    #[tokio::test]
    async fn github_rate_limit_and_network_failure_do_not_fall_back_to_git() {
        for (api_outcome, expected_reason) in [
            (
                GithubTreeFetchOutcome::RateLimited {
                    retry_at_epoch_ms: Some(42_000),
                },
                EvidenceFailureReason::RateLimited,
            ),
            (
                GithubTreeFetchOutcome::Failed(GithubTreeFailure::Network),
                EvidenceFailureReason::Network,
            ),
        ] {
            let (detector, git_transport, _remote) =
                github_detector_with_git_fallback(api_outcome, None);

            let outcome = detector
                .detect(
                    github_request("skills/alpha"),
                    None,
                    CancellationSignal::default(),
                )
                .await
                .unwrap();

            let EvidenceDetectionOutcome::Failed(failure) = outcome else {
                panic!("API failure should remain authoritative, got {outcome:?}");
            };
            assert_eq!(failure.reason, expected_reason);
            assert_eq!(git_transport.clone_count(), 0);
        }
    }

    #[tokio::test]
    async fn github_cancellation_after_api_response_does_not_start_git_fallback() {
        let cancellation = CancellationSignal::default();
        let (detector, git_transport, _remote) = github_detector_with_git_fallback(
            GithubTreeFetchOutcome::Failed(GithubTreeFailure::AuthenticationRequired),
            Some(cancellation.clone()),
        );

        let result = detector
            .detect(github_request("skills/alpha"), None, cancellation)
            .await;

        assert!(matches!(result, Err(AppError::MutationCancelled)));
        assert_eq!(git_transport.clone_count(), 0);
    }

    #[tokio::test]
    async fn github_cancellation_returned_by_git_fallback_remains_cancelled() {
        let git_transport = Arc::new(CancelledGitTransport::default());
        let detector = RuntimeSourceEvidenceDetector::with_github_and_git_access(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            Arc::new(FixedGithubAccess {
                outcome: GithubTreeFetchOutcome::Failed(GithubTreeFailure::AuthenticationRequired),
                cancel_after_fetch: None,
            }),
            git_transport.clone(),
        );

        let result = detector
            .detect(
                github_request("skills/alpha"),
                None,
                CancellationSignal::default(),
            )
            .await;

        assert!(matches!(result, Err(AppError::MutationCancelled)));
        assert_eq!(git_transport.clone_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn github_tree_uses_one_request_and_tree_sha_as_source_revision() {
        let fixture = HttpFixture::new(vec![HttpResponse {
            status: "200 OK",
            headers: vec![("Content-Type", "application/json"), ("ETag", "tree-v1")],
            body: r#"{"sha":"root-tree-v1","truncated":false,"tree":[{"path":"skills/alpha","type":"tree","sha":"tree-alpha"},{"path":"skills/alpha/SKILL.md","type":"blob","sha":"blob-alpha"},{"path":"skills/beta","type":"tree","sha":"tree-beta"},{"path":"skills/beta/SKILL.md","type":"blob","sha":"blob-beta"}]}"#,
        }]);

        let outcome = github_detector(&fixture)
            .detect(
                github_request("skills/alpha"),
                None,
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Modified(facts) = outcome else {
            panic!("expected modified facts, got {outcome:?}");
        };

        assert_eq!(
            facts.snapshot_id.requested_ref,
            NormalizedRef::Named("main".into())
        );
        assert_eq!(facts.snapshot_id.commit_revision, "root-tree-v1");
        assert_eq!(facts.complete_skill_path_catalog.len(), 2);
        assert_eq!(
            facts.skill_revisions.get("skills/alpha"),
            Some(&SkillRevision::GitTreeOid("tree-alpha".into()))
        );
        assert!(!facts.skill_revisions.contains_key("skills/beta"));
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("/repos/acme/tools/git/trees/refs%2Fheads%2Fmain?recursive=1"));
        assert!(!requests[0].to_ascii_lowercase().contains("if-none-match"));
    }

    #[tokio::test]
    async fn github_repo_root_skill_uses_root_tree_revision() {
        let fixture = HttpFixture::new(vec![HttpResponse {
            status: "200 OK",
            headers: vec![("Content-Type", "application/json")],
            body: r#"{"sha":"root-tree-v1","truncated":false,"tree":[{"path":"SKILL.md","type":"blob","sha":"blob-root"}]}"#,
        }]);

        let outcome = github_detector(&fixture)
            .detect(github_request(""), None, CancellationSignal::default())
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Modified(facts) = outcome else {
            panic!("expected modified facts, got {outcome:?}");
        };

        assert_eq!(
            facts.complete_skill_path_catalog,
            BTreeSet::from(["".into()])
        );
        assert_eq!(
            facts.skill_revisions.get(""),
            Some(&SkillRevision::GitTreeOid("root-tree-v1".into()))
        );
    }

    #[tokio::test]
    async fn github_wsl_refresh_does_not_use_the_native_api_client() {
        let fixture = HttpFixture::new(vec![HttpResponse {
            status: "200 OK",
            headers: vec![("Content-Type", "application/json")],
            body: r#"{"sha":"root-tree-v1","truncated":false,"tree":[]}"#,
        }]);
        let mut request = github_request("skills/alpha");
        request.environment = EnvironmentRef::Wsl {
            distro_name: "Ubuntu".to_string(),
        };

        let _ = github_detector(&fixture)
            .detect(request, None, CancellationSignal::default())
            .await
            .unwrap();

        assert!(fixture.requests.lock().unwrap().is_empty());
    }

    fn previous_github_evidence() -> RemoteEvidenceEntry {
        RemoteEvidenceEntry {
            location_catalog: None,
            checked_at_epoch_ms: 1,
            expires_at_epoch_ms: 2,
            snapshot_id: RemoteSnapshotId::new(
                NormalizedRef::Named("main".into()),
                "main",
                "commit-v1",
            ),
            provider_validation: Some("tree-v1".into()),
            catalog_complete: true,
            member_failures: BTreeMap::new(),
            complete_skill_path_catalog: BTreeSet::from(["skills/alpha".into()]),
            skill_revisions: BTreeMap::from([(
                "skills/alpha".into(),
                SkillRevision::GitTreeOid("tree-alpha".into()),
            )]),
        }
    }

    #[tokio::test]
    async fn github_304_with_unchanged_commit_reuses_previous_facts() {
        let fixture = HttpFixture::new(vec![HttpResponse {
            status: "304 Not Modified",
            headers: vec![],
            body: "",
        }]);

        let outcome = github_detector(&fixture)
            .detect(
                github_request("skills/alpha"),
                Some(previous_github_evidence()),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(outcome, EvidenceDetectionOutcome::NotModified);
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0]
            .to_ascii_lowercase()
            .contains("if-none-match: tree-v1"));
    }

    #[tokio::test]
    async fn github_skips_conditional_validation_when_cached_evidence_lacks_path_coverage() {
        let fixture = HttpFixture::new(vec![HttpResponse {
            status: "200 OK",
            headers: vec![("Content-Type", "application/json"), ("ETag", "tree-v1")],
            body: r#"{"sha":"root-tree-v1","truncated":false,"tree":[{"path":"skills/alpha","type":"tree","sha":"tree-alpha"},{"path":"skills/alpha/SKILL.md","type":"blob","sha":"blob-alpha"},{"path":"skills/beta","type":"tree","sha":"tree-beta"},{"path":"skills/beta/SKILL.md","type":"blob","sha":"blob-beta"}]}"#,
        }]);
        let mut previous = previous_github_evidence();
        previous
            .complete_skill_path_catalog
            .insert("skills/beta".to_string());

        let outcome = github_detector(&fixture)
            .detect(
                github_request("skills/beta"),
                Some(previous),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Modified(facts) = outcome else {
            panic!("expected enriched evidence, got {outcome:?}");
        };

        assert_eq!(
            facts.skill_revisions.get("skills/beta"),
            Some(&SkillRevision::GitTreeOid("tree-beta".into()))
        );
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].to_ascii_lowercase().contains("if-none-match"));
    }

    #[tokio::test]
    async fn github_304_reuses_the_previous_tree_revision() {
        let fixture = HttpFixture::new(vec![HttpResponse {
            status: "304 Not Modified",
            headers: vec![],
            body: "",
        }]);

        let outcome = github_detector(&fixture)
            .detect(
                github_request("skills/alpha"),
                Some(previous_github_evidence()),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(outcome, EvidenceDetectionOutcome::NotModified);
    }

    #[tokio::test]
    async fn github_evidence_cache_keeps_refs_from_the_same_repository_independent() {
        let fixture = HttpFixture::new(vec![
            HttpResponse {
                status: "200 OK",
                headers: vec![("Content-Type", "application/json")],
                body: r#"{"sha":"main-root-tree","truncated":false,"tree":[{"path":"skills/alpha","type":"tree","sha":"main-skill-tree"},{"path":"skills/alpha/SKILL.md","type":"blob","sha":"blob-alpha"}]}"#,
            },
            HttpResponse {
                status: "200 OK",
                headers: vec![("Content-Type", "application/json")],
                body: r#"{"sha":"release-root-tree","truncated":false,"tree":[{"path":"skills/alpha","type":"tree","sha":"release-skill-tree"},{"path":"skills/alpha/SKILL.md","type":"blob","sha":"blob-alpha"}]}"#,
            },
        ]);
        let detector = Arc::new(CountingDetector::new(github_detector(&fixture)));
        let coordinator = SourceEvidenceCoordinator::new(detector.clone());

        let main = coordinator
            .check(
                github_check_request_for_ref(EvidenceCheckMode::Automatic, "main"),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .expect("main evidence");
        let release = coordinator
            .check(
                github_check_request_for_ref(EvidenceCheckMode::Automatic, "release"),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .expect("release evidence");
        let cached_main = coordinator
            .check(
                github_check_request_for_ref(EvidenceCheckMode::Automatic, "main"),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .expect("cached main evidence");

        assert_eq!(main.snapshot_id.commit_revision, "main-root-tree");
        assert_eq!(release.snapshot_id.commit_revision, "release-root-tree");
        assert_eq!(cached_main.snapshot_id, main.snapshot_id);
        assert_eq!(detector.calls(), 2);
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("/git/trees/refs%2Fheads%2Fmain?recursive=1"));
        assert!(requests[1].contains("/git/trees/refs%2Fheads%2Frelease?recursive=1"));
    }

    #[tokio::test]
    async fn github_fallback_failures_use_git_result_while_rate_limit_remains_typed() {
        let cases = [
            (
                vec![HttpResponse {
                    status: "200 OK",
                    headers: vec![("Content-Type", "application/json")],
                    body: r#"{"sha":"root-tree-v1","truncated":true,"tree":[]}"#,
                }],
                EvidenceFailureReason::SourceUnavailable,
            ),
            (
                vec![HttpResponse {
                    status: "403 Forbidden",
                    headers: vec![("X-RateLimit-Remaining", "0"), ("Retry-After", "30")],
                    body: "",
                }],
                EvidenceFailureReason::RateLimited,
            ),
            (
                vec![HttpResponse {
                    status: "404 Not Found",
                    headers: vec![],
                    body: "",
                }],
                EvidenceFailureReason::SourceUnavailable,
            ),
        ];

        for (responses, expected_reason) in cases {
            let fixture = HttpFixture::new(responses);
            let outcome = github_detector(&fixture)
                .detect(
                    github_request("skills/alpha"),
                    None,
                    CancellationSignal::default(),
                )
                .await
                .unwrap();
            let EvidenceDetectionOutcome::Failed(failure) = outcome else {
                panic!("expected failure, got {outcome:?}");
            };
            assert_eq!(failure.reason, expected_reason);
        }
    }

    #[tokio::test]
    async fn coordinator_reuses_fresh_github_evidence_without_detector_or_http_requests() {
        let fixture = HttpFixture::new(vec![
            successful_github_response(),
            successful_github_response(),
        ]);
        let detector = Arc::new(CountingDetector::new(github_detector(&fixture)));
        let now = Arc::new(AtomicU64::new(1_000));
        let coordinator = SourceEvidenceCoordinator::with_clock(detector.clone(), {
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        });
        let request = github_check_request(EvidenceCheckMode::Automatic);

        let first = coordinator
            .check(request.clone(), CancellationSignal::default())
            .await
            .unwrap();
        let cached = coordinator
            .check(request, CancellationSignal::default())
            .await
            .unwrap();

        assert_eq!(first.freshness, EvidenceFreshness::Fresh);
        assert_eq!(cached.freshness, EvidenceFreshness::Cached);
        assert_eq!(detector.calls(), 1);
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn coordinator_backoff_blocks_http_until_one_concurrent_batch_after_deadline() {
        let fixture = HttpFixture::new(vec![
            HttpResponse {
                status: "500 Internal Server Error",
                headers: vec![],
                body: "",
            },
            successful_github_response(),
            successful_github_response(),
        ]);
        let detector = Arc::new(CountingDetector::new(github_detector(&fixture)));
        let now = Arc::new(AtomicU64::new(1_000));
        let coordinator = SourceEvidenceCoordinator::with_clock(detector.clone(), {
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        });
        let request = github_check_request(EvidenceCheckMode::Automatic);

        let failed = coordinator
            .check(request.clone(), CancellationSignal::default())
            .await
            .unwrap();
        let failure = failed.last_attempt.unwrap().failure.unwrap();
        assert_eq!(failure.reason, EvidenceFailureReason::SourceUnavailable);
        let retry_at = failure.retry_at_epoch_ms.expect("transient retry deadline");

        now.store(retry_at - 1, Ordering::SeqCst);
        let backed_off = coordinator
            .check(request.clone(), CancellationSignal::default())
            .await
            .unwrap();
        assert_eq!(backed_off.freshness, EvidenceFreshness::BackingOff);
        assert_eq!(detector.calls(), 1);
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);

        now.store(retry_at, Ordering::SeqCst);
        let (left, right) = tokio::join!(
            coordinator.check(request.clone(), CancellationSignal::default()),
            coordinator.check(request, CancellationSignal::default()),
        );

        assert!(left.unwrap().evidence.is_some());
        assert!(right.unwrap().evidence.is_some());
        assert_eq!(detector.calls(), 2);
        assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn coordinator_cooldown_blocks_automatic_and_force_until_one_batch_after_deadline() {
        let fixture = HttpFixture::new(vec![
            HttpResponse {
                status: "429 Too Many Requests",
                headers: vec![("Retry-After", "30")],
                body: "",
            },
            successful_github_response(),
            successful_github_response(),
        ]);
        let detector = Arc::new(CountingDetector::new(github_detector(&fixture)));
        let now = Arc::new(AtomicU64::new(1_000));
        let coordinator = SourceEvidenceCoordinator::with_clock(detector.clone(), {
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        });
        let automatic = github_check_request(EvidenceCheckMode::Automatic);

        let limited = coordinator
            .check(automatic.clone(), CancellationSignal::default())
            .await
            .unwrap();
        let failure = limited.last_attempt.unwrap().failure.unwrap();
        assert_eq!(failure.reason, EvidenceFailureReason::RateLimited);
        assert!(failure.provider_cooldown);
        let retry_at = failure.retry_at_epoch_ms.expect("provider retry deadline");

        let before_automatic = coordinator
            .check(automatic.clone(), CancellationSignal::default())
            .await
            .unwrap();
        let before_force = coordinator
            .check(
                github_check_request(EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(before_automatic.freshness, EvidenceFreshness::CoolingDown);
        assert_eq!(before_force.freshness, EvidenceFreshness::CoolingDown);
        assert_eq!(detector.calls(), 1);
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);

        now.store(retry_at, Ordering::SeqCst);
        let (left, right) = tokio::join!(
            coordinator.check(automatic.clone(), CancellationSignal::default()),
            coordinator.check(automatic, CancellationSignal::default()),
        );

        assert!(left.unwrap().evidence.is_some());
        assert!(right.unwrap().evidence.is_some());
        assert_eq!(detector.calls(), 2);
        assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn clone_detector_discovers_all_paths_but_hashes_only_requested_skills() {
        let remote = SkillTreeFixture::new(&["skills/alpha", "skills/beta"]);
        let parsed = ParsedSource {
            source_type: SourceType::Git,
            url: remote.source(),
            subpath: None,
            local_path: None,
            git_ref: Some("main".to_string()),
            ref_kind: None,
            skill_filter: None,
        };
        let identity = SourceIdentity::from_parsed(&parsed).unwrap();
        let payloads = payloads();
        let git_transport = Arc::new(DeterministicGitTransport::for_fixture(&remote));
        let detector = RuntimeSourceEvidenceDetector::with_git_transport(
            payloads.clone(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            git_transport.clone(),
        );

        let outcome = detector
            .detect(
                EvidenceDetectionRequest {
                    environment: EnvironmentRef::Native,
                    key: RemoteEvidenceKey::from_identity(&identity),
                    requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                        "skills/alpha".to_string(),
                    )]),
                    acquisition: Arc::new(identity.acquisition().clone()),
                    acquisition_transport_identity: identity.acquisition_transport().clone(),
                },
                None,
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        let EvidenceDetectionOutcome::Modified(evidence) = outcome else {
            panic!("expected modified evidence, got {outcome:?}");
        };
        assert_eq!(
            evidence.snapshot_id.requested_ref,
            NormalizedRef::Named("main".into())
        );
        assert_eq!(evidence.snapshot_id.resolved_ref, "main");
        assert_eq!(evidence.snapshot_id.commit_revision, "fixture-revision-1");
        assert_eq!(evidence.complete_skill_path_catalog.len(), 2);
        assert!(matches!(
            evidence.skill_revisions.get("skills/alpha"),
            Some(SkillRevision::Content(_))
        ));
        assert!(!evidence.skill_revisions.contains_key("skills/beta"));
        assert_eq!(
            payloads
                .protected_session_ids(&EnvironmentRef::Native)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(git_transport.clone_count(), 1);
    }

    #[tokio::test]
    async fn clone_detector_finds_locked_nested_skill_beside_root_skill() {
        let locked_path = "plugins/example/skills/deep-skill";
        let remote = SkillTreeFixture::new(&[locked_path]);
        remote.add_root_skill("root-skill");
        let parsed = ParsedSource {
            source_type: SourceType::Git,
            url: remote.source(),
            subpath: None,
            local_path: None,
            git_ref: Some("main".to_string()),
            ref_kind: None,
            skill_filter: None,
        };
        let identity = SourceIdentity::from_parsed(&parsed).unwrap();
        let detector = RuntimeSourceEvidenceDetector::with_git_transport(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            Arc::new(DeterministicGitTransport::for_fixture(&remote)),
        );

        let outcome = detector
            .detect(
                EvidenceDetectionRequest {
                    environment: EnvironmentRef::Native,
                    key: RemoteEvidenceKey::from_identity(&identity),
                    requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                        locked_path.to_string(),
                    )]),
                    acquisition: Arc::new(identity.acquisition().clone()),
                    acquisition_transport_identity: identity.acquisition_transport().clone(),
                },
                None,
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        let EvidenceDetectionOutcome::Modified(evidence) = outcome else {
            panic!("expected modified evidence, got {outcome:?}");
        };
        assert!(evidence.complete_skill_path_catalog.contains(locked_path));
        assert!(matches!(
            evidence.skill_revisions.get(locked_path),
            Some(SkillRevision::Content(_))
        ));
    }

    #[tokio::test]
    async fn clone_detector_routes_wsl_refresh_away_from_native_git_transport() {
        let remote = SkillTreeFixture::new(&["skills/alpha"]);
        let parsed = ParsedSource {
            source_type: SourceType::Git,
            url: remote.source(),
            subpath: None,
            local_path: None,
            git_ref: Some("main".to_string()),
            ref_kind: None,
            skill_filter: None,
        };
        let identity = SourceIdentity::from_parsed(&parsed).unwrap();
        let git_transport = Arc::new(DeterministicGitTransport::for_fixture(&remote));
        let detector = RuntimeSourceEvidenceDetector::with_git_transport(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            git_transport.clone(),
        );

        let _ = detector
            .detect(
                EvidenceDetectionRequest {
                    environment: EnvironmentRef::Wsl {
                        distro_name: "Ubuntu".to_string(),
                    },
                    key: RemoteEvidenceKey::from_identity(&identity),
                    requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                        "skills/alpha".to_string(),
                    )]),
                    acquisition: Arc::new(identity.acquisition().clone()),
                    acquisition_transport_identity: identity.acquisition_transport().clone(),
                },
                None,
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(git_transport.clone_count(), 0);
    }

    #[test]
    fn wsl_native_snapshot_exposes_its_git_revision() {
        let location = DiscoverySourceLocation::WslNative {
            distro_name: "Ubuntu".to_string(),
            linux_root: "/tmp/skill-deck-source".to_string(),
            ref_revision: Some("wsl-revision-1".to_string()),
        };

        assert_eq!(
            discovery_ref_revision(&location).as_deref(),
            Some("wsl-revision-1")
        );
    }

    #[tokio::test]
    async fn wsl_checks_reuse_a_retained_git_snapshot_after_probing_its_ref() {
        use crate::application::payload_session::{
            DiscoverySourceDescriptor, RetainedDiscoverySource,
        };
        use crate::application::source_acquisition::FetchResult;
        use crate::application::wsl_source_access::WslSourceFuture;
        struct Worker {
            fetch: FetchResult,
            clones: AtomicUsize,
            probes: AtomicUsize,
        }
        impl WslSourceAccess for Worker {
            fn probe_ref<'a>(
                &'a self,
                distro: &'a str,
                _: &'a str,
                _: Option<&'a str>,
                _: CancellationSignal,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<String, AppError>> + Send + 'a>,
            > {
                assert_eq!(distro, "Ubuntu");
                self.probes.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok("commit-A".into()) })
            }
            fn discover<'a>(
                &'a self,
                _: &'a str,
                _: ParsedSource,
                _: String,
                _: SourceDiscoveryPolicy,
                _: CancellationSignal,
            ) -> WslSourceFuture<'a> {
                self.clones.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(self.fetch.clone()) })
            }
        }
        let sessions = payloads();
        let env = EnvironmentRef::Wsl {
            distro_name: "Ubuntu".into(),
        };
        let mut request = github_request("skills/alpha");
        request.environment = env.clone();
        request.key = request.key.for_content();
        request.requested_skill_paths.clear();
        let source = request.acquisition.source().to_owned();
        let snapshot = RetainedDiscoverySource::new(
            DiscoverySourceLocation::WslNative {
                distro_name: "Ubuntu".into(),
                linux_root: "/source".into(),
                ref_revision: Some("commit-A".into()),
            },
            DiscoverySourceDescriptor {
                source: source.clone(),
                source_type: "github".into(),
                source_url: Some(source.clone()),
                ref_name: None,
                ref_kind: None,
                redirected_download_host: None,
            },
            BTreeMap::new(),
            (),
        );
        let handle = sessions
            .discover_with_retained_source(env, "snapshot", snapshot)
            .await
            .unwrap();
        let worker = Arc::new(Worker {
            fetch: FetchResult {
                discovery_session: handle,
                source_type: "github".into(),
                source_url: source,
                redirected_download_host: None,
                git_ref: None,
                ref_kind: None,
                skill_filter: None,
                skills: Vec::new(),
                selection_result: None,
            },
            clones: AtomicUsize::new(0),
            probes: AtomicUsize::new(0),
        });
        let mut detector = RuntimeSourceEvidenceDetector::with_git_transport(
            sessions,
            Arc::default(),
            Arc::new(crate::application::git_transport::UnavailableGitSourceTransport),
        );
        detector.wsl_source = worker.clone();
        let first = detector
            .detect(request.clone(), None, CancellationSignal::default())
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Modified(facts) = first else {
            panic!("expected snapshot")
        };
        let second = detector
            .detect(request, Some(entry(facts)), CancellationSignal::default())
            .await
            .unwrap();
        assert!(matches!(second, EvidenceDetectionOutcome::Modified(_)));
        assert_eq!(worker.clones.load(Ordering::SeqCst), 1);
        assert_eq!(worker.probes.load(Ordering::SeqCst), 1);
    }

    fn retained_git_fixture(
        remote: &SkillTreeFixture,
    ) -> (
        SourceEvidenceCoordinator,
        Arc<DeterministicGitTransport>,
        SourceIdentity,
    ) {
        let parsed = ParsedSource {
            source_type: SourceType::Git,
            url: remote.source(),
            subpath: None,
            local_path: None,
            git_ref: Some("main".to_string()),
            ref_kind: None,
            skill_filter: None,
        };
        let identity = SourceIdentity::from_parsed(&parsed).unwrap();
        let payloads = payloads();
        let snapshots = Arc::new(SourceSnapshotReuseIndex::default());
        let git_transport = Arc::new(DeterministicGitTransport::for_fixture(remote));
        let detector = Arc::new(RuntimeSourceEvidenceDetector::with_git_transport(
            payloads,
            snapshots.clone(),
            git_transport.clone(),
        ));
        let coordinator = SourceEvidenceCoordinator::new(detector);
        (coordinator, git_transport, identity)
    }

    fn content_check(identity: &SourceIdentity, path: &str) -> EvidenceCheckRequest {
        EvidenceCheckRequest {
            environment: EnvironmentRef::Native,
            key: RemoteEvidenceKey::from_identity(identity),
            throttle_key: ProviderThrottleKey::from_identity(identity),
            mode: EvidenceCheckMode::Force,
            requested_skill_paths: BTreeSet::from([EvidenceMember {
                path: path.into(),
                content: Some((
                    path.rsplit('/').next().unwrap().into(),
                    crate::application::source_evidence::ContentAlgorithm::LegacyV1EnUs,
                )),
            }]),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        }
    }

    #[tokio::test]
    async fn a_mismatched_name_does_not_hide_the_verified_member_at_the_same_path() {
        let remote = SkillTreeFixture::new(&["skills/alpha"]);
        let (coordinator, _, identity) = retained_git_fixture(&remote);
        let mut mixed = content_check(&identity, "skills/alpha");
        let mut wrong = mixed.requested_skill_paths.first().unwrap().clone();
        wrong.content.as_mut().unwrap().0 = "old-name".into();
        mixed.requested_skill_paths.insert(wrong.clone());
        let result = coordinator
            .check(mixed.clone(), CancellationSignal::default())
            .await
            .unwrap()
            .evidence
            .unwrap();
        assert!(result.member_failures.is_empty());
        assert!(matches!(
            result.skill_revisions.get("skills/alpha"),
            Some(SkillRevision::Content(_))
        ));
        mixed.mode = EvidenceCheckMode::Automatic;
        for member in mixed.requested_skill_paths.clone() {
            let mut single = mixed.clone();
            single.requested_skill_paths = BTreeSet::from([member]);
            let result = coordinator
                .check(single, CancellationSignal::default())
                .await
                .unwrap();
            assert_eq!(
                result.freshness,
                crate::application::source_evidence::EvidenceFreshness::Cached
            );
        }
    }

    #[tokio::test]
    async fn clone_detector_enriches_a_retained_snapshot_without_recloning() {
        let remote = SkillTreeFixture::new(&["skills/alpha", "skills/beta"]);
        let (coordinator, git_transport, identity) = retained_git_fixture(&remote);
        let first = coordinator
            .check(
                content_check(&identity, "skills/alpha"),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert!(first.evidence.is_some());

        let second = coordinator
            .check(
                content_check(&identity, "skills/beta"),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let second = second.evidence.expect("enriched evidence");

        assert!(matches!(
            second.skill_revisions.get("skills/beta"),
            Some(SkillRevision::Content(_))
        ));
        assert_eq!(git_transport.clone_count(), 1);
    }

    #[tokio::test]
    async fn clone_detector_reacquires_when_the_remote_ref_changes() {
        let remote = SkillTreeFixture::new(&["skills/alpha"]);
        let parsed = ParsedSource {
            source_type: SourceType::Git,
            url: remote.source(),
            subpath: None,
            local_path: None,
            git_ref: Some("main".to_string()),
            ref_kind: None,
            skill_filter: None,
        };
        let identity = SourceIdentity::from_parsed(&parsed).unwrap();
        let git_transport = Arc::new(DeterministicGitTransport::for_fixture(&remote));
        let detector = RuntimeSourceEvidenceDetector::with_git_transport(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            git_transport.clone(),
        );
        let request = || EvidenceDetectionRequest {
            environment: EnvironmentRef::Native,
            key: RemoteEvidenceKey::from_identity(&identity),
            requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                "skills/alpha".to_string(),
            )]),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        };
        let first_outcome = detector
            .detect(request(), None, CancellationSignal::default())
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Modified(first) = first_outcome else {
            panic!("expected first snapshot, got {first_outcome:?}");
        };
        let first_revision = first.snapshot_id.commit_revision.clone();
        let previous = entry(first);
        remote.commit_change("skills/alpha");

        let outcome = detector
            .detect(request(), Some(previous), CancellationSignal::default())
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Modified(second) = outcome else {
            panic!("expected changed snapshot, got {outcome:?}");
        };

        assert_ne!(second.snapshot_id.commit_revision, first_revision);
        assert_eq!(git_transport.clone_count(), 2);
    }

    #[tokio::test]
    async fn clone_detector_does_not_reuse_after_remote_probe_failure() {
        let remote = SkillTreeFixture::new(&["skills/alpha"]);
        let parsed = ParsedSource {
            source_type: SourceType::Git,
            url: remote.source(),
            subpath: None,
            local_path: None,
            git_ref: Some("main".to_string()),
            ref_kind: None,
            skill_filter: None,
        };
        let identity = SourceIdentity::from_parsed(&parsed).unwrap();
        let git_transport = Arc::new(DeterministicGitTransport::for_fixture(&remote));
        let detector = RuntimeSourceEvidenceDetector::with_git_transport(
            payloads(),
            Arc::new(SourceSnapshotReuseIndex::default()),
            git_transport.clone(),
        );
        let request = || EvidenceDetectionRequest {
            environment: EnvironmentRef::Native,
            key: RemoteEvidenceKey::from_identity(&identity),
            requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                "skills/alpha".to_string(),
            )]),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        };
        let first_outcome = detector
            .detect(request(), None, CancellationSignal::default())
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Modified(first) = first_outcome else {
            panic!("expected first snapshot, got {first_outcome:?}");
        };
        git_transport.reject_probes();

        let outcome = detector
            .detect(request(), Some(entry(first)), CancellationSignal::default())
            .await
            .unwrap();
        let EvidenceDetectionOutcome::Failed(failure) = outcome else {
            panic!("expected probe failure, got {outcome:?}");
        };

        assert_eq!(failure.reason, EvidenceFailureReason::SourceUnavailable);
        assert_eq!(failure.message, "Git source evidence request failed");
        assert_eq!(git_transport.clone_count(), 1);
    }

    fn entry(facts: RemoteEvidenceObservation) -> RemoteEvidenceEntry {
        RemoteEvidenceEntry {
            location_catalog: None,
            checked_at_epoch_ms: 1,
            expires_at_epoch_ms: 2,
            snapshot_id: facts.snapshot_id,
            provider_validation: facts.provider_validation,
            catalog_complete: facts.catalog_complete,
            member_failures: facts.member_failures,
            complete_skill_path_catalog: facts.complete_skill_path_catalog,
            skill_revisions: facts.skill_revisions,
        }
    }
}
