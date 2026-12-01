use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::sync::{watch, Semaphore};

use crate::application::source_evidence_state::SourceEvidenceStateFile;
use crate::core::mutation::CancellationSignal;
use crate::core::source_identity::{
    AcquisitionDescriptor, AcquisitionTransportIdentity, NormalizedRef, RemoteSourceIdentity,
    SourceIdentity, SourceProvider,
};
use crate::environment::types::{EnvironmentKey, EnvironmentRef};
use crate::error::AppError;

pub const EVIDENCE_TTL_MS: u64 = 60 * 60 * 1_000;
pub const DETECTOR_CONCURRENCY_LIMIT: usize = 4;
const TRANSIENT_BACKOFF_DELAYS_MS: [u64; 6] = [
    30_000,
    60_000,
    2 * 60_000,
    5 * 60_000,
    10 * 60_000,
    30 * 60_000,
];
const PROVIDER_COOLDOWN_FALLBACK_MS: u64 = 5 * 60_000;
const DIAGNOSTIC_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const SOURCE_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const PERSISTED_STATE_SCHEMA_VERSION: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum SourceSuppressionWarningCode {
    SuppressionCleanupFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteEvidenceKey {
    pub remote: RemoteSourceIdentity,
    pub normalized_ref: NormalizedRef,
    github_content: bool,
    content_environment: Option<EnvironmentKey>,
}

impl RemoteEvidenceKey {
    #[cfg(test)]
    pub fn new(remote: RemoteSourceIdentity, normalized_ref: NormalizedRef) -> Self {
        Self {
            remote,
            normalized_ref,
            github_content: false,
            content_environment: None,
        }
    }

    pub fn from_identity(identity: &SourceIdentity) -> Self {
        Self {
            remote: identity.remote().clone(),
            normalized_ref: identity.normalized_ref().clone(),
            github_content: false,
            content_environment: None,
        }
    }

    pub fn for_content(mut self) -> Self {
        self.github_content = self.remote.provider() == &SourceProvider::Github;
        self
    }

    pub fn uses_content(&self) -> bool {
        self.github_content
            || matches!(
                self.remote.provider(),
                SourceProvider::Git | SourceProvider::Gitlab | SourceProvider::Download
            )
    }

    fn in_environment(&self, environment: &EnvironmentKey) -> Self {
        let mut key = self.clone();
        key.content_environment = match self.remote.provider() {
            SourceProvider::Git | SourceProvider::Gitlab | SourceProvider::Download => {
                Some(environment.clone())
            }
            SourceProvider::Github if self.uses_content() => Some(environment.clone()),
            SourceProvider::Github | SourceProvider::WellKnown => None,
        };
        key
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderThrottleKey {
    pub provider: SourceProvider,
    pub remote_authority: String,
}

impl ProviderThrottleKey {
    #[cfg(test)]
    pub fn new(provider: SourceProvider, remote_authority: impl Into<String>) -> Self {
        Self {
            provider,
            remote_authority: remote_authority.into(),
        }
    }

    pub fn from_identity(identity: &SourceIdentity) -> Self {
        Self {
            provider: identity.remote().provider().clone(),
            remote_authority: identity.remote().authority().to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContentAlgorithm {
    LegacyV1EnUs,
    PortableV2,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EvidenceMember {
    pub path: String,
    pub content: Option<(String, ContentAlgorithm)>,
}

impl EvidenceMember {
    pub fn protocol(path: String) -> Self {
        Self {
            path,
            content: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentRevision {
    pub source_name: String,
    pub hashes: BTreeMap<ContentAlgorithm, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum SkillRevision {
    GitTreeOid(String),
    Content(ContentRevision),
    WellKnownDigest(String),
}

impl SkillRevision {
    pub fn original_content(name: &str, legacy: &str, portable: &str) -> Self {
        Self::Content(ContentRevision {
            source_name: name.into(),
            hashes: BTreeMap::from([
                (ContentAlgorithm::LegacyV1EnUs, legacy.into()),
                (ContentAlgorithm::PortableV2, portable.into()),
            ]),
        })
    }

    pub fn content_hash(&self, source_name: &str, algorithm: ContentAlgorithm) -> Option<&str> {
        let Self::Content(content) = self else {
            return None;
        };
        if content.source_name != source_name {
            return None;
        }
        content.hashes.get(&algorithm).map(String::as_str)
    }

    fn merge(&mut self, latest: Self) {
        match (self, latest) {
            (Self::Content(existing), Self::Content(incoming))
                if existing.source_name == incoming.source_name =>
            {
                existing.hashes.extend(incoming.hashes);
            }
            (previous, latest) => *previous = latest,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSnapshotId {
    pub requested_ref: NormalizedRef,
    pub resolved_ref: String,
    pub commit_revision: String,
}

impl RemoteSnapshotId {
    pub fn new(
        requested_ref: NormalizedRef,
        resolved_ref: impl Into<String>,
        commit_revision: impl Into<String>,
    ) -> Self {
        Self {
            requested_ref,
            resolved_ref: resolved_ref.into(),
            commit_revision: commit_revision.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEvidenceObservation {
    pub location_catalog: Option<crate::core::update_locations::UpdateLocationCatalog>,
    pub snapshot_id: RemoteSnapshotId,
    pub provider_validation: Option<String>,
    pub complete_skill_path_catalog: BTreeSet<String>,
    pub catalog_complete: bool,
    pub member_failures: BTreeMap<String, crate::error::SourceAcquisitionFailureReason>,
    pub skill_revisions: BTreeMap<String, SkillRevision>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEvidenceEntry {
    pub location_catalog: Option<crate::core::update_locations::UpdateLocationCatalog>,
    pub checked_at_epoch_ms: u64,
    pub expires_at_epoch_ms: u64,
    pub snapshot_id: RemoteSnapshotId,
    pub provider_validation: Option<String>,
    pub complete_skill_path_catalog: BTreeSet<String>,
    pub catalog_complete: bool,
    pub member_failures: BTreeMap<String, crate::error::SourceAcquisitionFailureReason>,
    pub skill_revisions: BTreeMap<String, SkillRevision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum EvidenceFailureReason {
    RateLimited,
    AuthenticationRequired,
    RefNotFound,
    RepositoryNotFound,
    NotFoundOrUnauthorized,
    Network,
    IncompleteEvidence,
    SourceUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct EvidenceDetectionFailure {
    pub reason: EvidenceFailureReason,
    pub message: String,
    pub retry_at_epoch_ms: Option<u64>,
    pub provider_cooldown: bool,
}

impl EvidenceDetectionFailure {
    #[cfg(test)]
    pub fn network(message: impl Into<String>) -> Self {
        Self {
            reason: EvidenceFailureReason::Network,
            message: message.into(),
            retry_at_epoch_ms: None,
            provider_cooldown: false,
        }
    }

    fn incomplete(message: impl Into<String>) -> Self {
        Self {
            reason: EvidenceFailureReason::IncompleteEvidence,
            message: message.into(),
            retry_at_epoch_ms: None,
            provider_cooldown: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceDetectionOutcome {
    Modified(RemoteEvidenceObservation),
    NotModified,
    Failed(EvidenceDetectionFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceCheckMode {
    Automatic,
    Force,
}

#[derive(Clone)]
pub struct EvidenceCheckRequest {
    pub environment: EnvironmentRef,
    pub key: RemoteEvidenceKey,
    pub throttle_key: ProviderThrottleKey,
    pub mode: EvidenceCheckMode,
    pub requested_skill_paths: BTreeSet<EvidenceMember>,
    pub acquisition: Arc<AcquisitionDescriptor>,
    pub acquisition_transport_identity: AcquisitionTransportIdentity,
}

#[derive(Clone)]
pub struct EvidenceDetectionRequest {
    pub environment: EnvironmentRef,
    pub key: RemoteEvidenceKey,
    pub requested_skill_paths: BTreeSet<EvidenceMember>,
    pub acquisition: Arc<AcquisitionDescriptor>,
    pub acquisition_transport_identity: AcquisitionTransportIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct EvidenceAttempt {
    pub checked_at_epoch_ms: u64,
    pub failure: Option<EvidenceDetectionFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum EvidenceFreshness {
    Fresh,
    Cached,
    Stale,
    CoolingDown,
    BackingOff,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceCheckResult {
    pub evidence: Option<RemoteEvidenceEntry>,
    pub evidence_is_fresh: bool,
    pub freshness: EvidenceFreshness,
    pub last_attempt: Option<EvidenceAttempt>,
}

pub type EvidenceFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EvidenceDetectionOutcome, AppError>> + Send + 'a>>;

pub trait SourceEvidenceDetector: Send + Sync {
    fn check_started(&self, _request: &EvidenceCheckRequest) {}
    fn detect<'a>(
        &'a self,
        request: EvidenceDetectionRequest,
        previous: Option<RemoteEvidenceEntry>,
        cancellation: CancellationSignal,
    ) -> EvidenceFuture<'a>;
}

#[derive(Clone)]
pub struct SourceEvidenceCoordinator {
    inner: Arc<SourceEvidenceCoordinatorInner>,
}

struct SourceEvidenceCoordinatorInner {
    detector: Arc<dyn SourceEvidenceDetector>,
    detector_permits: Arc<Semaphore>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    state: Mutex<CoordinatorState>,
    state_file: Option<SourceEvidenceStateFile>,
    persistence_lock: Mutex<()>,
}

type DetectionCompletion = Result<(), AppError>;
type SealedDetectionBatch = (BTreeSet<EvidenceMember>, Option<RemoteEvidenceEntry>);

#[derive(Clone, Default)]
struct CoordinatorState {
    evidence: HashMap<RemoteEvidenceKey, RemoteEvidenceEntry>,
    last_referenced: HashMap<RemoteEvidenceKey, u64>,
    attempts: HashMap<EnvironmentEvidenceKey, EvidenceAttempt>,
    in_flight: HashMap<EnvironmentEvidenceKey, InFlightDetection>,
    network_backoff: HashMap<EnvironmentEvidenceKey, u64>,
    network_failure_counts: HashMap<EnvironmentEvidenceKey, u32>,
    provider_cooldowns: HashMap<EnvironmentThrottleKey, u64>,
    next_batch_id: u64,
    published_order: HashMap<RemoteEvidenceKey, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct EnvironmentEvidenceKey {
    environment: EnvironmentKey,
    evidence: RemoteEvidenceKey,
}

impl EnvironmentEvidenceKey {
    fn new(environment: &EnvironmentRef, evidence: &RemoteEvidenceKey) -> Self {
        Self::from_environment_key(EnvironmentKey::from_ref(environment), evidence.clone())
    }

    fn source(&self) -> Self {
        let mut source = self.clone();
        if source.evidence.remote.provider() == &SourceProvider::Github {
            source.evidence.github_content = false;
            source.evidence.content_environment = None;
        }
        source
    }

    fn from_environment_key(environment: EnvironmentKey, evidence: RemoteEvidenceKey) -> Self {
        Self {
            evidence: evidence.in_environment(&environment),
            environment,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct EnvironmentThrottleKey {
    environment: EnvironmentKey,
    throttle: ProviderThrottleKey,
}

impl EnvironmentThrottleKey {
    fn new(environment: &EnvironmentRef, throttle: &ProviderThrottleKey) -> Self {
        Self {
            environment: EnvironmentKey::from_ref(environment),
            throttle: throttle.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedMapEntry<K, V> {
    key: K,
    value: V,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum PersistedSourceProvider {
    Github,
    Gitlab,
    Git,
    WellKnown,
    Download,
}

impl From<&SourceProvider> for PersistedSourceProvider {
    fn from(value: &SourceProvider) -> Self {
        match value {
            SourceProvider::Github => Self::Github,
            SourceProvider::Gitlab => Self::Gitlab,
            SourceProvider::Git => Self::Git,
            SourceProvider::WellKnown => Self::WellKnown,
            SourceProvider::Download => Self::Download,
        }
    }
}

impl From<PersistedSourceProvider> for SourceProvider {
    fn from(value: PersistedSourceProvider) -> Self {
        match value {
            PersistedSourceProvider::Github => Self::Github,
            PersistedSourceProvider::Gitlab => Self::Gitlab,
            PersistedSourceProvider::Git => Self::Git,
            PersistedSourceProvider::WellKnown => Self::WellKnown,
            PersistedSourceProvider::Download => Self::Download,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
enum PersistedNormalizedRef {
    Default,
    Named(String),
}

impl From<&NormalizedRef> for PersistedNormalizedRef {
    fn from(value: &NormalizedRef) -> Self {
        match value {
            NormalizedRef::Default => Self::Default,
            NormalizedRef::Named(value) => Self::Named(value.clone()),
        }
    }
}

impl From<PersistedNormalizedRef> for NormalizedRef {
    fn from(value: PersistedNormalizedRef) -> Self {
        match value {
            PersistedNormalizedRef::Default => Self::Default,
            PersistedNormalizedRef::Named(value) => Self::Named(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
enum PersistedEnvironmentKey {
    #[serde(alias = "host")]
    Native,
    Wsl(String),
}

impl From<&EnvironmentKey> for PersistedEnvironmentKey {
    fn from(value: &EnvironmentKey) -> Self {
        match value {
            EnvironmentKey::Native => Self::Native,
            EnvironmentKey::Wsl(value) => Self::Wsl(value.clone()),
        }
    }
}

impl From<PersistedEnvironmentKey> for EnvironmentKey {
    fn from(value: PersistedEnvironmentKey) -> Self {
        match value {
            PersistedEnvironmentKey::Native => Self::Native,
            PersistedEnvironmentKey::Wsl(value) => Self::wsl(&value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedRemoteEvidenceKey {
    provider: PersistedSourceProvider,
    authority: String,
    repository: String,
    normalized_ref: PersistedNormalizedRef,
    #[serde(default)]
    content_environment: Option<PersistedEnvironmentKey>,
}

impl From<&RemoteEvidenceKey> for PersistedRemoteEvidenceKey {
    fn from(value: &RemoteEvidenceKey) -> Self {
        Self {
            provider: value.remote.provider().into(),
            authority: value.remote.authority().to_string(),
            repository: value.remote.repository().to_string(),
            normalized_ref: (&value.normalized_ref).into(),
            content_environment: value.content_environment.as_ref().map(Into::into),
        }
    }
}

impl PersistedRemoteEvidenceKey {
    fn into_runtime(self) -> Result<RemoteEvidenceKey, AppError> {
        Ok(RemoteEvidenceKey {
            github_content: self.provider == PersistedSourceProvider::Github
                && self.content_environment.is_some(),
            remote: RemoteSourceIdentity::from_parts(
                self.provider.into(),
                self.authority,
                self.repository,
            )?,
            normalized_ref: self.normalized_ref.into(),
            content_environment: self.content_environment.map(Into::into),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedProviderThrottleKey {
    provider: PersistedSourceProvider,
    remote_authority: String,
}

impl From<&ProviderThrottleKey> for PersistedProviderThrottleKey {
    fn from(value: &ProviderThrottleKey) -> Self {
        Self {
            provider: (&value.provider).into(),
            remote_authority: value.remote_authority.clone(),
        }
    }
}

impl PersistedProviderThrottleKey {
    fn into_runtime(self) -> Result<ProviderThrottleKey, AppError> {
        let remote_authority = self.remote_authority.trim().to_ascii_lowercase();
        if remote_authority.is_empty() {
            return Err(invalid_persisted_state("provider authority is empty"));
        }
        Ok(ProviderThrottleKey {
            provider: self.provider.into(),
            remote_authority,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedEnvironmentEvidenceKey {
    environment: PersistedEnvironmentKey,
    evidence: PersistedRemoteEvidenceKey,
}

impl From<&EnvironmentEvidenceKey> for PersistedEnvironmentEvidenceKey {
    fn from(value: &EnvironmentEvidenceKey) -> Self {
        Self {
            environment: (&value.environment).into(),
            evidence: (&value.evidence).into(),
        }
    }
}

impl PersistedEnvironmentEvidenceKey {
    fn into_runtime(self) -> Result<EnvironmentEvidenceKey, AppError> {
        Ok(EnvironmentEvidenceKey::from_environment_key(
            self.environment.into(),
            self.evidence.into_runtime()?,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedEnvironmentThrottleKey {
    environment: PersistedEnvironmentKey,
    throttle: PersistedProviderThrottleKey,
}

impl From<&EnvironmentThrottleKey> for PersistedEnvironmentThrottleKey {
    fn from(value: &EnvironmentThrottleKey) -> Self {
        Self {
            environment: (&value.environment).into(),
            throttle: (&value.throttle).into(),
        }
    }
}

impl PersistedEnvironmentThrottleKey {
    fn into_runtime(self) -> Result<EnvironmentThrottleKey, AppError> {
        Ok(EnvironmentThrottleKey {
            environment: self.environment.into(),
            throttle: self.throttle.into_runtime()?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum PersistedContentRevision {
    Current(ContentRevision),
    Legacy(Vec<LegacyContentRevision>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyContentRevision {
    projection: LegacyContentProjection,
    hashes: BTreeMap<ContentAlgorithm, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyContentProjection {
    source_name: String,
    rename_v1: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
enum PersistedSkillRevision {
    GitTreeOid(String),
    CliContentHash(String),
    Content(PersistedContentRevision),
    WellKnownDigest(String),
}

impl From<&SkillRevision> for PersistedSkillRevision {
    fn from(value: &SkillRevision) -> Self {
        match value {
            SkillRevision::GitTreeOid(value) => Self::GitTreeOid(value.clone()),
            SkillRevision::Content(value) => {
                Self::Content(PersistedContentRevision::Current(value.clone()))
            }
            SkillRevision::WellKnownDigest(value) => Self::WellKnownDigest(value.clone()),
        }
    }
}

impl PersistedSkillRevision {
    fn into_current(self) -> Option<SkillRevision> {
        match self {
            Self::GitTreeOid(value) => Some(SkillRevision::GitTreeOid(value)),
            Self::CliContentHash(_) => None,
            Self::Content(PersistedContentRevision::Current(value)) => {
                Some(SkillRevision::Content(value))
            }
            Self::Content(PersistedContentRevision::Legacy(values)) => {
                let mut originals = values
                    .into_iter()
                    .filter(|value| value.projection.rename_v1.is_none());
                let first = originals.next()?;
                if originals.next().is_some() {
                    return None;
                }
                Some(SkillRevision::Content(ContentRevision {
                    source_name: first.projection.source_name,
                    hashes: first.hashes,
                }))
            }
            Self::WellKnownDigest(value) => Some(SkillRevision::WellKnownDigest(value)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedRemoteSnapshotId {
    requested_ref: PersistedNormalizedRef,
    resolved_ref: String,
    commit_revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedRemoteEvidenceEntry {
    #[serde(default)]
    location_catalog: Option<crate::core::update_locations::UpdateLocationCatalog>,
    checked_at_epoch_ms: u64,
    expires_at_epoch_ms: u64,
    snapshot_id: PersistedRemoteSnapshotId,
    provider_validation: Option<String>,
    complete_skill_path_catalog: BTreeSet<String>,
    catalog_complete: bool,
    member_failures: BTreeMap<String, crate::error::SourceAcquisitionFailureReason>,
    skill_revisions: BTreeMap<String, PersistedSkillRevision>,
}

impl From<&RemoteEvidenceEntry> for PersistedRemoteEvidenceEntry {
    fn from(value: &RemoteEvidenceEntry) -> Self {
        Self {
            location_catalog: value.location_catalog.clone(),
            checked_at_epoch_ms: value.checked_at_epoch_ms,
            expires_at_epoch_ms: value.expires_at_epoch_ms,
            snapshot_id: PersistedRemoteSnapshotId {
                requested_ref: (&value.snapshot_id.requested_ref).into(),
                resolved_ref: value.snapshot_id.resolved_ref.clone(),
                commit_revision: value.snapshot_id.commit_revision.clone(),
            },
            provider_validation: value.provider_validation.clone(),
            catalog_complete: value.catalog_complete,
            member_failures: value.member_failures.clone(),
            complete_skill_path_catalog: value.complete_skill_path_catalog.clone(),
            skill_revisions: value
                .skill_revisions
                .iter()
                .map(|(path, revision)| (path.clone(), revision.into()))
                .collect(),
        }
    }
}

impl From<PersistedRemoteEvidenceEntry> for RemoteEvidenceEntry {
    fn from(value: PersistedRemoteEvidenceEntry) -> Self {
        Self {
            location_catalog: value.location_catalog,
            checked_at_epoch_ms: value.checked_at_epoch_ms,
            expires_at_epoch_ms: value.expires_at_epoch_ms,
            snapshot_id: RemoteSnapshotId {
                requested_ref: value.snapshot_id.requested_ref.into(),
                resolved_ref: value.snapshot_id.resolved_ref,
                commit_revision: value.snapshot_id.commit_revision,
            },
            provider_validation: value.provider_validation,
            catalog_complete: value.catalog_complete,
            member_failures: value.member_failures,
            complete_skill_path_catalog: value.complete_skill_path_catalog,
            skill_revisions: value
                .skill_revisions
                .into_iter()
                .filter_map(|(path, revision)| Some((path, revision.into_current()?)))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedEvidenceAttempt {
    checked_at_epoch_ms: u64,
    failure: Option<PersistedEvidenceFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedEvidenceFailure {
    reason: EvidenceFailureReason,
    retry_at_epoch_ms: Option<u64>,
    provider_cooldown: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedCoordinatorState {
    schema_version: u32,
    updated_at_epoch_ms: u64,
    evidence: Vec<PersistedMapEntry<PersistedRemoteEvidenceKey, PersistedRemoteEvidenceEntry>>,
    last_referenced: Vec<PersistedMapEntry<PersistedRemoteEvidenceKey, u64>>,
    attempts: Vec<PersistedMapEntry<PersistedEnvironmentEvidenceKey, PersistedEvidenceAttempt>>,
    network_backoff: Vec<PersistedMapEntry<PersistedEnvironmentEvidenceKey, u64>>,
    network_failure_counts: Vec<PersistedMapEntry<PersistedEnvironmentEvidenceKey, u32>>,
    provider_cooldowns: Vec<PersistedMapEntry<PersistedEnvironmentThrottleKey, u64>>,
}

impl PersistedCoordinatorState {
    fn from_coordinator(state: &CoordinatorState, updated_at_epoch_ms: u64) -> Self {
        Self {
            schema_version: PERSISTED_STATE_SCHEMA_VERSION,
            updated_at_epoch_ms,
            evidence: sorted_persisted_entries(state.evidence.iter().map(|(key, value)| {
                PersistedMapEntry {
                    key: key.into(),
                    value: value.into(),
                }
            })),
            last_referenced: sorted_persisted_entries(state.last_referenced.iter().map(
                |(key, value)| PersistedMapEntry {
                    key: key.into(),
                    value: *value,
                },
            )),
            attempts: sorted_attempts(&state.attempts),
            network_backoff: sorted_persisted_entries(state.network_backoff.iter().map(
                |(key, value)| PersistedMapEntry {
                    key: key.into(),
                    value: *value,
                },
            )),
            network_failure_counts: sorted_persisted_entries(
                state
                    .network_failure_counts
                    .iter()
                    .map(|(key, value)| PersistedMapEntry {
                        key: key.into(),
                        value: *value,
                    }),
            ),
            provider_cooldowns: sorted_persisted_entries(state.provider_cooldowns.iter().map(
                |(key, value)| PersistedMapEntry {
                    key: key.into(),
                    value: *value,
                },
            )),
        }
    }

    fn into_coordinator(self) -> Result<CoordinatorState, AppError> {
        if !matches!(self.schema_version, 2 | 3 | PERSISTED_STATE_SCHEMA_VERSION) {
            return Err(invalid_persisted_state("unsupported schema version"));
        }
        let mut state = CoordinatorState::default();
        for entry in self.evidence {
            let key = entry.key.into_runtime()?;
            if self.schema_version == 2
                && matches!(
                    key.remote.provider(),
                    SourceProvider::Download | SourceProvider::Git | SourceProvider::Gitlab
                )
            {
                continue;
            }
            let mut value: RemoteEvidenceEntry = entry.value.into();
            // 旧缓存没有迁移候选证明，保留正向版本信息及失败等待，重新核实缺失路径。
            if key.remote.provider() != &crate::core::SourceProvider::WellKnown
                && value.location_catalog.is_none()
            {
                if value.catalog_complete {
                    value
                        .skill_revisions
                        .retain(|path, _| value.complete_skill_path_catalog.contains(path));
                }
                value.catalog_complete = false;
                value.member_failures.retain(|_, reason| {
                    *reason != crate::error::SourceAcquisitionFailureReason::NotFound
                });
            }
            insert_unique(&mut state.evidence, key, value, "evidence")?;
        }
        for entry in self.last_referenced {
            insert_unique(
                &mut state.last_referenced,
                entry.key.into_runtime()?,
                entry.value,
                "lastReferenced",
            )?;
        }
        for entry in self.attempts {
            let failure = entry.value.failure.map(|failure| EvidenceDetectionFailure {
                reason: failure.reason,
                message: persisted_failure_message(failure.reason).to_string(),
                retry_at_epoch_ms: failure.retry_at_epoch_ms,
                provider_cooldown: failure.provider_cooldown,
            });
            insert_unique(
                &mut state.attempts,
                entry.key.into_runtime()?,
                EvidenceAttempt {
                    checked_at_epoch_ms: entry.value.checked_at_epoch_ms,
                    failure,
                },
                "attempts",
            )?;
        }
        for entry in self.network_backoff {
            insert_unique(
                &mut state.network_backoff,
                entry.key.into_runtime()?,
                entry.value,
                "networkBackoff",
            )?;
        }
        for entry in self.network_failure_counts {
            insert_unique(
                &mut state.network_failure_counts,
                entry.key.into_runtime()?,
                entry.value,
                "networkFailureCounts",
            )?;
        }
        for entry in self.provider_cooldowns {
            insert_unique(
                &mut state.provider_cooldowns,
                entry.key.into_runtime()?,
                entry.value,
                "providerCooldowns",
            )?;
        }
        Ok(state)
    }
}

fn sorted_persisted_entries<K, V>(
    entries: impl IntoIterator<Item = PersistedMapEntry<K, V>>,
) -> Vec<PersistedMapEntry<K, V>>
where
    K: Ord,
{
    let mut entries = entries.into_iter().collect::<Vec<_>>();
    entries.sort_by(|left, right| left.key.cmp(&right.key));
    entries
}

fn sorted_attempts(
    values: &HashMap<EnvironmentEvidenceKey, EvidenceAttempt>,
) -> Vec<PersistedMapEntry<PersistedEnvironmentEvidenceKey, PersistedEvidenceAttempt>> {
    sorted_persisted_entries(values.iter().map(|(key, value)| {
        PersistedMapEntry {
            key: key.into(),
            value: PersistedEvidenceAttempt {
                checked_at_epoch_ms: value.checked_at_epoch_ms,
                failure: value
                    .failure
                    .as_ref()
                    .map(|failure| PersistedEvidenceFailure {
                        reason: failure.reason,
                        retry_at_epoch_ms: failure.retry_at_epoch_ms,
                        provider_cooldown: failure.provider_cooldown,
                    }),
            },
        }
    }))
}

fn insert_unique<K, V>(
    values: &mut HashMap<K, V>,
    key: K,
    value: V,
    field: &str,
) -> Result<(), AppError>
where
    K: Eq + std::hash::Hash,
{
    if values.insert(key, value).is_some() {
        return Err(invalid_persisted_state(&format!(
            "duplicate key in {field}"
        )));
    }
    Ok(())
}

fn persisted_failure_message(reason: EvidenceFailureReason) -> &'static str {
    match reason {
        EvidenceFailureReason::RateLimited => "The provider rate limit is still active.",
        EvidenceFailureReason::AuthenticationRequired => {
            "Authentication is required to check this source."
        }
        EvidenceFailureReason::RefNotFound => "The configured ref was not found.",
        EvidenceFailureReason::RepositoryNotFound => "The repository was not found.",
        EvidenceFailureReason::NotFoundOrUnauthorized => {
            "The repository was not found or is not accessible."
        }
        EvidenceFailureReason::Network => "The previous network check did not complete.",
        EvidenceFailureReason::IncompleteEvidence => {
            "The provider returned incomplete source evidence."
        }
        EvidenceFailureReason::SourceUnavailable => {
            "The installation source was unavailable during the previous check."
        }
    }
}

fn invalid_persisted_state(message: &str) -> AppError {
    AppError::Json {
        message: format!("invalid update-check state: {message}"),
    }
}

#[derive(Clone)]
struct InFlightDetection {
    batch_id: u64,
    receiver: watch::Receiver<Option<DetectionCompletion>>,
    waiters: Arc<DetectionWaiters>,
    collecting_skill_paths: BTreeSet<EvidenceMember>,
    running_skill_paths: Option<BTreeSet<EvidenceMember>>,
    pending_skill_paths: BTreeSet<EvidenceMember>,
    acquisition: Arc<AcquisitionDescriptor>,
    acquisition_transport_identity: AcquisitionTransportIdentity,
}

struct DetectionWaiters {
    state: Mutex<DetectionWaiterState>,
    cancellation: CancellationSignal,
}

struct DetectionWaiterState {
    active: usize,
    closed: bool,
    completed: bool,
}

impl DetectionWaiters {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(DetectionWaiterState {
                active: 0,
                closed: false,
                completed: false,
            }),
            cancellation: CancellationSignal::default(),
        })
    }

    fn register(self: &Arc<Self>) -> Option<DetectionWaiter> {
        let mut state = self.state.lock().expect("detection waiter state");
        if state.closed {
            return None;
        }
        state.active += 1;
        Some(DetectionWaiter {
            waiters: self.clone(),
        })
    }

    fn complete(&self) -> bool {
        let mut state = self.state.lock().expect("detection waiter state");
        if state.closed {
            return false;
        }
        state.completed = true;
        true
    }
}

struct DetectionWaiter {
    waiters: Arc<DetectionWaiters>,
}

impl DetectionWaiter {
    fn cancellation(&self) -> CancellationSignal {
        self.waiters.cancellation.clone()
    }
}

impl Drop for DetectionWaiter {
    fn drop(&mut self) {
        let mut state = self.waiters.state.lock().expect("detection waiter state");
        state.active -= 1;
        if state.active == 0 {
            state.closed = true;
            if !state.completed {
                self.waiters.cancellation.cancel();
            }
        }
    }
}

impl SourceEvidenceCoordinator {
    #[cfg(test)]
    pub fn new(detector: Arc<dyn SourceEvidenceDetector>) -> Self {
        Self::build(detector, || {
            chrono::Utc::now().timestamp_millis().max(0) as u64
        })
    }

    pub fn with_state_path(
        detector: Arc<dyn SourceEvidenceDetector>,
        state_path: PathBuf,
    ) -> Result<Self, AppError> {
        Self::build_with_state_path(detector, state_path, || {
            chrono::Utc::now().timestamp_millis().max(0) as u64
        })
    }

    #[cfg(test)]
    pub fn with_clock(
        detector: Arc<dyn SourceEvidenceDetector>,
        now: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        Self::build(detector, now)
    }

    #[cfg(test)]
    fn with_clock_and_state_path(
        detector: Arc<dyn SourceEvidenceDetector>,
        state_path: PathBuf,
        now: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Result<Self, AppError> {
        Self::build_with_state_path(detector, state_path, now)
    }

    #[cfg(test)]
    fn build(
        detector: Arc<dyn SourceEvidenceDetector>,
        now: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(SourceEvidenceCoordinatorInner {
                detector,
                detector_permits: Arc::new(Semaphore::new(DETECTOR_CONCURRENCY_LIMIT)),
                now: Arc::new(now),
                state: Mutex::new(CoordinatorState::default()),
                state_file: None,
                persistence_lock: Mutex::new(()),
            }),
        }
    }

    fn build_with_state_path(
        detector: Arc<dyn SourceEvidenceDetector>,
        state_path: PathBuf,
        now: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Result<Self, AppError> {
        let now: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(now);
        let state_file = SourceEvidenceStateFile::new(state_path);
        let (state, loaded) = load_persisted_state(&state_file, now())?;
        let coordinator = Self {
            inner: Arc::new(SourceEvidenceCoordinatorInner {
                detector,
                detector_permits: Arc::new(Semaphore::new(DETECTOR_CONCURRENCY_LIMIT)),
                now,
                state: Mutex::new(state),
                state_file: Some(state_file),
                persistence_lock: Mutex::new(()),
            }),
        };
        if loaded {
            coordinator.persist_current_state()?;
        }
        Ok(coordinator)
    }

    pub fn record_provider_cooldown(
        &self,
        environment: &EnvironmentRef,
        key: ProviderThrottleKey,
        deadline_epoch_ms: u64,
    ) {
        if let Err(error) = update_persisted_state(&self.inner, |state| {
            state
                .provider_cooldowns
                .entry(EnvironmentThrottleKey::new(environment, &key))
                .and_modify(|deadline| *deadline = (*deadline).max(deadline_epoch_ms))
                .or_insert(deadline_epoch_ms);
        }) {
            log::warn!("Could not persist source cooldown: {error}");
        }
    }

    pub fn provider_cooldown_deadline(
        &self,
        environment: &EnvironmentRef,
        key: &ProviderThrottleKey,
    ) -> Option<u64> {
        self.inner
            .state
            .lock()
            .ok()?
            .provider_cooldowns
            .get(&EnvironmentThrottleKey::new(environment, key))
            .copied()
            .filter(|deadline| *deadline > (self.inner.now)())
    }

    /// 凭据成功变更后，只解除 Native GitHub 的认证类失败和服务商限流冷却期。
    /// 成功的远端证据、其他 Environment 以及非认证失败保持不变。
    pub fn clear_native_github_auth_suppression(&self) -> Result<(), AppError> {
        let native = EnvironmentKey::from_ref(&EnvironmentRef::Native);
        update_persisted_state(&self.inner, |state| {
            state.attempts.retain(|key, attempt| {
                if key.environment != native
                    || key.evidence.remote.provider() != &SourceProvider::Github
                {
                    return true;
                }
                !attempt.failure.as_ref().is_some_and(|failure| {
                    is_user_action_required(failure.reason)
                        && matches!(
                            failure.reason,
                            EvidenceFailureReason::AuthenticationRequired
                                | EvidenceFailureReason::NotFoundOrUnauthorized
                        )
                })
            });
            state.provider_cooldowns.retain(|key, _| {
                key.environment != native || key.throttle.provider != SourceProvider::Github
            });
        })
    }

    /// 来源修复成功后只解除目标来源的失败抑制，不影响其他来源或远端证据。
    pub fn clear_source_suppression(
        &self,
        environment: &EnvironmentRef,
        key: &RemoteEvidenceKey,
    ) -> Result<(), AppError> {
        let operation_key = EnvironmentEvidenceKey::new(environment, key);
        update_persisted_state(&self.inner, |state| {
            state.attempts.remove(&operation_key.source());
            state.network_backoff.remove(&operation_key.source());
            state.network_failure_counts.remove(&operation_key.source());
        })
    }

    pub fn begin_acquisition(&self) -> Result<u64, AppError> {
        Ok(state(&self.inner)?.reserve_order())
    }

    pub fn record_acquisition(
        &self,
        order: u64,
        key: RemoteEvidenceKey,
        environment: EnvironmentKey,
        snapshot_id: RemoteSnapshotId,
        skill_revisions: BTreeMap<String, SkillRevision>,
    ) -> Result<(), AppError> {
        let key = key.in_environment(&environment);
        if key.normalized_ref != snapshot_id.requested_ref {
            return Err(AppError::StalePayload);
        }
        let checked_at = (self.inner.now)();
        let mut state = state(&self.inner)?;
        let operation_key = EnvironmentEvidenceKey::from_environment_key(environment, key.clone());
        if state
            .published_order
            .get(&key)
            .is_some_and(|published| *published > order)
        {
            return Ok(());
        }
        state.published_order.insert(key.clone(), order);
        let skill_revisions = match state.evidence.get(&key) {
            Some(previous) if previous.snapshot_id == snapshot_id => {
                let mut merged = previous.skill_revisions.clone();
                for (path, revision) in skill_revisions {
                    merge_revision(&mut merged, path, revision);
                }
                merged
            }
            _ => skill_revisions,
        };
        let location_catalog = state
            .evidence
            .get(&key)
            .filter(|previous| previous.snapshot_id == snapshot_id)
            .and_then(|previous| previous.location_catalog.clone());
        state.evidence.insert(
            key.clone(),
            RemoteEvidenceEntry {
                location_catalog,
                checked_at_epoch_ms: checked_at,
                expires_at_epoch_ms: checked_at.saturating_add(EVIDENCE_TTL_MS),
                snapshot_id,
                provider_validation: None,
                catalog_complete: false,
                member_failures: BTreeMap::new(),
                complete_skill_path_catalog: skill_revisions.keys().cloned().collect(),
                skill_revisions,
            },
        );
        state.last_referenced.insert(key.clone(), checked_at);
        state.attempts.insert(
            operation_key.source(),
            EvidenceAttempt {
                checked_at_epoch_ms: checked_at,
                failure: None,
            },
        );
        state.network_backoff.remove(&operation_key.source());
        state.network_failure_counts.remove(&operation_key.source());
        drop(state);
        self.persist_current_state()?;
        Ok(())
    }

    fn persist_current_state(&self) -> Result<(), AppError> {
        persist_current_state(self.inner.as_ref())
    }

    pub async fn check(
        &self,
        mut request: EvidenceCheckRequest,
        cancellation: CancellationSignal,
    ) -> Result<EvidenceCheckResult, AppError> {
        if request.key.remote.provider() == &SourceProvider::Download
            && request.mode == EvidenceCheckMode::Automatic
        {
            return Ok(EvidenceCheckResult {
                evidence: None,
                evidence_is_fresh: false,
                freshness: EvidenceFreshness::Unavailable,
                last_attempt: None,
            });
        }
        self.inner.detector.check_started(&request);
        request.key = request
            .key
            .in_environment(&EnvironmentKey::from_ref(&request.environment));
        let evidence_key = request.key.clone();
        let operation_key = EnvironmentEvidenceKey::new(&request.environment, &request.key);
        let throttle_key = EnvironmentThrottleKey::new(&request.environment, &request.throttle_key);
        let requested_skill_paths = request.requested_skill_paths.clone();
        loop {
            let now = (self.inner.now)();
            let mut spawned = None;
            let (mut receiver, _waiter, awaiting_abandoned_batch) = {
                let mut state = state(&self.inner)?;
                state
                    .provider_cooldowns
                    .retain(|_, deadline| *deadline > now);
                state.network_backoff.retain(|_, deadline| *deadline > now);

                if let Some(deadline) = state.provider_cooldowns.get(&throttle_key).copied() {
                    return Ok(result_from_provider_cooldown(
                        &state,
                        &request.key,
                        &operation_key,
                        deadline,
                        now,
                    ));
                }

                if request.mode == EvidenceCheckMode::Automatic {
                    if state
                        .attempts
                        .get(&operation_key.source())
                        .and_then(|attempt| attempt.failure.as_ref())
                        .is_some_and(|failure| is_user_action_required(failure.reason))
                    {
                        return Ok(result_from_state(
                            &state,
                            &request.key,
                            &operation_key,
                            EvidenceFreshness::Unavailable,
                            now,
                        ));
                    }
                    if let Some(evidence) = state.evidence.get(&request.key) {
                        if evidence.expires_at_epoch_ms >= now
                            && evidence_covers_requested_paths(evidence, &requested_skill_paths)
                        {
                            return Ok(result_from_state(
                                &state,
                                &request.key,
                                &operation_key,
                                EvidenceFreshness::Cached,
                                now,
                            ));
                        }
                    }
                }
                if request.mode == EvidenceCheckMode::Automatic
                    && state.network_backoff.contains_key(&operation_key.source())
                {
                    return Ok(result_from_state(
                        &state,
                        &request.key,
                        &operation_key,
                        EvidenceFreshness::BackingOff,
                        now,
                    ));
                }

                let completed = state
                    .in_flight
                    .get(&operation_key)
                    .is_some_and(|batch| batch.receiver.borrow().is_some());
                if completed {
                    let previous = state
                        .in_flight
                        .remove(&operation_key)
                        .expect("completed batch must still be registered");
                    let mut paths = previous.pending_skill_paths;
                    if let Some(evidence) = state.evidence.get(&request.key) {
                        paths.retain(|path| !evidence_covers_path(evidence, path));
                    }
                    paths.extend(requested_skill_paths.clone());
                    let (batch_id, sender, receiver, waiter) =
                        register_detection_batch(&mut state, &operation_key, &request, paths);
                    spawned = Some((batch_id, sender, waiter.cancellation()));
                    (receiver, Some(waiter), false)
                } else if let Some(in_flight) = state.in_flight.get_mut(&operation_key) {
                    match in_flight.waiters.register() {
                        Some(waiter) => {
                            let current_paths = in_flight
                                .running_skill_paths
                                .as_ref()
                                .unwrap_or(&in_flight.collecting_skill_paths);
                            if current_paths.is_superset(&requested_skill_paths) {
                                // The current immutable batch already covers this waiter.
                            } else if in_flight.running_skill_paths.is_none()
                                && in_flight
                                    .acquisition
                                    .acquisition_equivalent(request.acquisition.as_ref())
                                && in_flight.acquisition_transport_identity
                                    == request.acquisition_transport_identity
                            {
                                in_flight
                                    .collecting_skill_paths
                                    .extend(requested_skill_paths.clone());
                            } else {
                                in_flight
                                    .pending_skill_paths
                                    .extend(requested_skill_paths.clone());
                            }
                            (in_flight.receiver.clone(), Some(waiter), false)
                        }
                        None => (in_flight.receiver.clone(), None, true),
                    }
                } else {
                    let (batch_id, sender, receiver, waiter) = register_detection_batch(
                        &mut state,
                        &operation_key,
                        &request,
                        requested_skill_paths.clone(),
                    );
                    spawned = Some((batch_id, sender, waiter.cancellation()));
                    (receiver, Some(waiter), false)
                }
            };

            if let Some((batch_id, sender, detection_cancellation)) = spawned {
                let inner = self.inner.clone();
                let detection_request = request.clone();
                let detection_operation_key = operation_key.clone();
                tokio::spawn(async move {
                    run_detection(
                        inner,
                        detection_request,
                        detection_operation_key,
                        batch_id,
                        sender,
                        detection_cancellation,
                    )
                    .await;
                });
            }

            loop {
                if let Some(completion) = receiver.borrow().clone() {
                    if awaiting_abandoned_batch {
                        break;
                    }
                    completion?;
                    let now = (self.inner.now)();
                    let state = state(&self.inner)?;
                    let freshness =
                        freshness_after_attempt(&state, &evidence_key, &operation_key, now);
                    let result =
                        result_from_state(&state, &evidence_key, &operation_key, freshness, now);
                    if result.evidence.as_ref().is_some_and(|evidence| {
                        evidence_covers_requested_paths(evidence, &requested_skill_paths)
                    }) || result
                        .last_attempt
                        .as_ref()
                        .is_some_and(|attempt| attempt.failure.is_some())
                    {
                        return Ok(result);
                    }
                    break;
                }
                tokio::select! {
                    changed = receiver.changed() => {
                        if changed.is_err() && receiver.borrow().is_none() {
                            return Err(AppError::ExecutionFailed {
                                message: "source evidence detector ended without a result".to_string(),
                            });
                        }
                    }
                    () = cancellation.cancelled() => return Err(AppError::MutationCancelled),
                }
            }
        }
    }
}

fn merge_revision(
    revisions: &mut BTreeMap<String, SkillRevision>,
    path: String,
    revision: SkillRevision,
) {
    match revisions.entry(path) {
        std::collections::btree_map::Entry::Occupied(mut entry) => entry.get_mut().merge(revision),
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(revision);
        }
    }
}

impl CoordinatorState {
    fn reserve_order(&mut self) -> u64 {
        let order = self.next_batch_id;
        self.next_batch_id = order.wrapping_add(1);
        order
    }
}

fn register_detection_batch(
    state: &mut CoordinatorState,
    operation_key: &EnvironmentEvidenceKey,
    request: &EvidenceCheckRequest,
    requested_skill_paths: BTreeSet<EvidenceMember>,
) -> (
    u64,
    watch::Sender<Option<DetectionCompletion>>,
    watch::Receiver<Option<DetectionCompletion>>,
    DetectionWaiter,
) {
    let batch_id = state.reserve_order();
    let (sender, receiver) = watch::channel(None);
    let waiters = DetectionWaiters::new();
    let waiter = waiters
        .register()
        .expect("a new detection batch accepts its first waiter");
    state.in_flight.insert(
        operation_key.clone(),
        InFlightDetection {
            batch_id,
            receiver: receiver.clone(),
            waiters,
            collecting_skill_paths: requested_skill_paths,
            running_skill_paths: None,
            pending_skill_paths: BTreeSet::new(),
            acquisition: request.acquisition.clone(),
            acquisition_transport_identity: request.acquisition_transport_identity.clone(),
        },
    );
    (batch_id, sender, receiver, waiter)
}

fn evidence_covers_requested_paths(
    evidence: &RemoteEvidenceEntry,
    requested_skill_paths: &BTreeSet<EvidenceMember>,
) -> bool {
    requested_skill_paths
        .iter()
        .all(|path| evidence_covers_path(evidence, path))
}

fn evidence_covers_path(evidence: &RemoteEvidenceEntry, member: &EvidenceMember) -> bool {
    let path = &member.path;
    evidence
        .skill_revisions
        .get(path)
        .is_some_and(|revision| match &member.content {
            Some((projection, algorithm)) => {
                // 同一快照的路径只有一个实际来源名。已核实的原名可以排除其他来源名。
                revision.content_hash(projection, *algorithm).is_some()
                    || matches!(revision, SkillRevision::Content(content) if content.source_name != *projection)
            }
            None => matches!(
                revision,
                SkillRevision::GitTreeOid(_) | SkillRevision::WellKnownDigest(_)
            ),
        })
        || evidence.member_failures.contains_key(path)
        || (evidence.catalog_complete && !evidence.complete_skill_path_catalog.contains(path))
}

async fn run_detection(
    inner: Arc<SourceEvidenceCoordinatorInner>,
    request: EvidenceCheckRequest,
    operation_key: EnvironmentEvidenceKey,
    batch_id: u64,
    sender: watch::Sender<Option<DetectionCompletion>>,
    cancellation: CancellationSignal,
) {
    let key = request.key.clone();
    let throttle_key = EnvironmentThrottleKey::new(&request.environment, &request.throttle_key);
    let permit = tokio::select! {
        permit = inner.detector_permits.clone().acquire_owned() => permit,
        () = cancellation.cancelled() => {
            let _ = sender.send(Some(Err(AppError::MutationCancelled)));
            return;
        }
    };
    let completion = match permit {
        Ok(_permit) => match seal_detection_batch(&inner, &key, &operation_key, batch_id) {
            Ok(Some((requested_skill_paths, previous))) => {
                let outcome =
                    if let Some(deadline) = provider_cooldown_deadline(&inner, &throttle_key) {
                        Ok(EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                            reason: EvidenceFailureReason::RateLimited,
                            message: "The provider rate limit is still active.".to_string(),
                            retry_at_epoch_ms: Some(deadline),
                            provider_cooldown: true,
                        }))
                    } else {
                        inner
                            .detector
                            .detect(
                                EvidenceDetectionRequest {
                                    environment: request.environment,
                                    key: key.clone(),
                                    requested_skill_paths,
                                    acquisition: request.acquisition,
                                    acquisition_transport_identity: request
                                        .acquisition_transport_identity,
                                },
                                previous,
                                cancellation.clone(),
                            )
                            .await
                    };
                let accepted = state(&inner)
                    .ok()
                    .and_then(|state| {
                        state
                            .in_flight
                            .get(&operation_key)
                            .filter(|batch| batch.batch_id == batch_id)
                            .map(|batch| batch.waiters.complete())
                    })
                    .unwrap_or(false);
                let outcome = if accepted && !cancellation.is_cancelled() {
                    outcome
                } else {
                    cancellation.cancel();
                    Err(AppError::MutationCancelled)
                };
                finish_detection(
                    &inner,
                    &throttle_key,
                    &key,
                    &operation_key,
                    batch_id,
                    outcome,
                )
            }
            Ok(None) => return,
            Err(error) => Err(error),
        },
        Err(_) => Err(AppError::ExecutionFailed {
            message: "source evidence detector gate closed".to_string(),
        }),
    };
    let _ = sender.send(Some(completion));
}

fn provider_cooldown_deadline(
    inner: &SourceEvidenceCoordinatorInner,
    throttle_key: &EnvironmentThrottleKey,
) -> Option<u64> {
    let now = (inner.now)();
    state(inner).ok().and_then(|mut state| {
        state
            .provider_cooldowns
            .retain(|_, deadline| *deadline > now);
        state.provider_cooldowns.get(throttle_key).copied()
    })
}

fn seal_detection_batch(
    inner: &SourceEvidenceCoordinatorInner,
    evidence_key: &RemoteEvidenceKey,
    operation_key: &EnvironmentEvidenceKey,
    batch_id: u64,
) -> Result<Option<SealedDetectionBatch>, AppError> {
    let mut state = state(inner)?;
    let Some(batch) = state.in_flight.get_mut(operation_key) else {
        return Ok(None);
    };
    if batch.batch_id != batch_id || batch.running_skill_paths.is_some() {
        return Ok(None);
    }
    let paths = std::mem::take(&mut batch.collecting_skill_paths);
    batch.running_skill_paths = Some(paths.clone());
    let previous = state.evidence.get(evidence_key).cloned();
    Ok(Some((paths, previous)))
}

fn finish_detection(
    inner: &SourceEvidenceCoordinatorInner,
    throttle_key: &EnvironmentThrottleKey,
    key: &RemoteEvidenceKey,
    operation_key: &EnvironmentEvidenceKey,
    order: u64,
    outcome: Result<EvidenceDetectionOutcome, AppError>,
) -> DetectionCompletion {
    let checked_at = (inner.now)();
    let result = (|| {
        let mut state = state(inner)?;
        if state
            .published_order
            .get(key)
            .is_some_and(|published| *published > order)
        {
            if let Ok(EvidenceDetectionOutcome::Failed(failure)) = &outcome {
                if failure.provider_cooldown {
                    merge_provider_limit(&mut state, throttle_key, failure, checked_at);
                }
            }
            return Ok(());
        }
        state.last_referenced.insert(key.clone(), checked_at);
        match outcome {
            Ok(EvidenceDetectionOutcome::Modified(observation)) => {
                if observation.snapshot_id.requested_ref != key.normalized_ref {
                    record_failure(
                        &mut state,
                        throttle_key,
                        operation_key,
                        checked_at,
                        EvidenceDetectionFailure::incomplete(
                            "provider evidence does not match the requested ref",
                        ),
                    );
                    discard_pending_paths(&mut state, operation_key);
                    return Ok(());
                }
                let previous = state
                    .evidence
                    .get(key)
                    .filter(|previous| previous.snapshot_id == observation.snapshot_id);
                let location_catalog = observation
                    .location_catalog
                    .clone()
                    .or_else(|| previous.and_then(|previous| previous.location_catalog.clone()));
                let mut skill_revisions = previous
                    .map(|previous| previous.skill_revisions.clone())
                    .unwrap_or_default();
                let mut member_failures = previous
                    .map(|previous| previous.member_failures.clone())
                    .unwrap_or_default();
                if observation.catalog_complete {
                    skill_revisions
                        .retain(|path, _| observation.complete_skill_path_catalog.contains(path));
                    member_failures
                        .retain(|path, _| observation.complete_skill_path_catalog.contains(path));
                }
                for (path, revision) in observation.skill_revisions {
                    member_failures.remove(&path);
                    merge_revision(&mut skill_revisions, path, revision);
                }
                for (path, failure) in observation.member_failures {
                    skill_revisions.remove(&path);
                    member_failures.insert(path, failure);
                }
                state.evidence.insert(
                    key.clone(),
                    RemoteEvidenceEntry {
                        location_catalog,
                        checked_at_epoch_ms: checked_at,
                        expires_at_epoch_ms: checked_at.saturating_add(EVIDENCE_TTL_MS),
                        snapshot_id: observation.snapshot_id,
                        provider_validation: observation.provider_validation,
                        catalog_complete: observation.catalog_complete,
                        member_failures,
                        complete_skill_path_catalog: observation.complete_skill_path_catalog,
                        skill_revisions,
                    },
                );
                state.published_order.insert(key.clone(), order);
                state.network_backoff.remove(&operation_key.source());
                state.network_failure_counts.remove(&operation_key.source());
                state.attempts.insert(
                    operation_key.source(),
                    EvidenceAttempt {
                        checked_at_epoch_ms: checked_at,
                        failure: None,
                    },
                );
            }
            Ok(EvidenceDetectionOutcome::NotModified) => {
                if let Some(evidence) = state.evidence.get_mut(key) {
                    evidence.checked_at_epoch_ms = checked_at;
                    evidence.expires_at_epoch_ms = checked_at.saturating_add(EVIDENCE_TTL_MS);
                    state.published_order.insert(key.clone(), order);
                    state.network_backoff.remove(&operation_key.source());
                    state.network_failure_counts.remove(&operation_key.source());
                    state.attempts.insert(
                        operation_key.source(),
                        EvidenceAttempt {
                            checked_at_epoch_ms: checked_at,
                            failure: None,
                        },
                    );
                } else {
                    record_failure(
                        &mut state,
                        throttle_key,
                        operation_key,
                        checked_at,
                        EvidenceDetectionFailure::incomplete(
                            "provider returned not-modified without cached evidence",
                        ),
                    );
                    discard_pending_paths(&mut state, operation_key);
                }
            }
            Ok(EvidenceDetectionOutcome::Failed(failure)) => {
                record_failure(&mut state, throttle_key, operation_key, checked_at, failure);
                discard_pending_paths(&mut state, operation_key);
            }
            Err(error @ AppError::MutationCancelled)
            | Err(error @ AppError::InvalidProxySettings { .. })
            | Err(error @ AppError::WellKnownScopeNotFound { .. }) => return Err(error),
            Err(error) => {
                record_failure(
                    &mut state,
                    throttle_key,
                    operation_key,
                    checked_at,
                    EvidenceDetectionFailure {
                        reason: EvidenceFailureReason::SourceUnavailable,
                        message: error.to_string(),
                        retry_at_epoch_ms: None,
                        provider_cooldown: false,
                    },
                );
                discard_pending_paths(&mut state, operation_key);
            }
        }
        Ok(())
    })();
    if result.is_ok() {
        persist_current_state(inner)?;
    }
    result
}

fn discard_pending_paths(state: &mut CoordinatorState, key: &EnvironmentEvidenceKey) {
    if let Some(batch) = state.in_flight.get_mut(key) {
        batch.pending_skill_paths.clear();
    }
}

fn merge_provider_limit(
    state: &mut CoordinatorState,
    key: &EnvironmentThrottleKey,
    failure: &EvidenceDetectionFailure,
    checked_at: u64,
) -> u64 {
    let deadline = failure
        .retry_at_epoch_ms
        .unwrap_or_else(|| checked_at.saturating_add(PROVIDER_COOLDOWN_FALLBACK_MS));
    *state
        .provider_cooldowns
        .entry(key.clone())
        .and_modify(|existing| *existing = (*existing).max(deadline))
        .or_insert(deadline)
}

fn record_failure(
    state: &mut CoordinatorState,
    throttle_key: &EnvironmentThrottleKey,
    key: &EnvironmentEvidenceKey,
    checked_at: u64,
    mut failure: EvidenceDetectionFailure,
) {
    let key = &key.source();
    if is_transient_failure(failure.reason) {
        let failures = state
            .network_failure_counts
            .entry(key.clone())
            .and_modify(|failures| *failures = failures.saturating_add(1))
            .or_insert(1);
        let index = (failures.saturating_sub(1) as usize)
            .min(TRANSIENT_BACKOFF_DELAYS_MS.len().saturating_sub(1));
        let delay = TRANSIENT_BACKOFF_DELAYS_MS[index];
        let deadline = checked_at.saturating_add(delay);
        failure.retry_at_epoch_ms = Some(deadline);
        state.network_backoff.insert(key.clone(), deadline);
    } else if failure.provider_cooldown {
        failure.retry_at_epoch_ms = Some(merge_provider_limit(
            state,
            throttle_key,
            &failure,
            checked_at,
        ));
    }
    state.attempts.insert(
        key.clone(),
        EvidenceAttempt {
            checked_at_epoch_ms: checked_at,
            failure: Some(failure),
        },
    );
}

fn result_from_state(
    state: &CoordinatorState,
    evidence_key: &RemoteEvidenceKey,
    operation_key: &EnvironmentEvidenceKey,
    requested_freshness: EvidenceFreshness,
    now: u64,
) -> EvidenceCheckResult {
    let evidence = state.evidence.get(evidence_key).cloned();
    let freshness = match requested_freshness {
        EvidenceFreshness::Fresh | EvidenceFreshness::Unavailable => match &evidence {
            Some(entry) if entry.expires_at_epoch_ms >= now => requested_freshness,
            Some(_) => EvidenceFreshness::Stale,
            None => EvidenceFreshness::Unavailable,
        },
        other => other,
    };
    EvidenceCheckResult {
        evidence_is_fresh: evidence
            .as_ref()
            .is_some_and(|entry| entry.expires_at_epoch_ms >= now),
        evidence,
        freshness,
        last_attempt: state.attempts.get(&operation_key.source()).cloned(),
    }
}

fn result_from_provider_cooldown(
    state: &CoordinatorState,
    evidence_key: &RemoteEvidenceKey,
    operation_key: &EnvironmentEvidenceKey,
    deadline: u64,
    now: u64,
) -> EvidenceCheckResult {
    let mut result = result_from_state(
        state,
        evidence_key,
        operation_key,
        EvidenceFreshness::CoolingDown,
        now,
    );
    let needs_cooldown_attempt = result.last_attempt.as_ref().is_none_or(|attempt| {
        attempt.failure.as_ref().is_none_or(|failure| {
            !failure.provider_cooldown
                || failure
                    .retry_at_epoch_ms
                    .is_none_or(|retry_at| retry_at < deadline)
        })
    });
    if needs_cooldown_attempt {
        result.last_attempt = Some(EvidenceAttempt {
            checked_at_epoch_ms: now,
            failure: Some(EvidenceDetectionFailure {
                reason: EvidenceFailureReason::RateLimited,
                message: "The provider rate limit is still active.".to_string(),
                retry_at_epoch_ms: Some(deadline),
                provider_cooldown: true,
            }),
        });
    }
    result
}

fn freshness_after_attempt(
    state: &CoordinatorState,
    evidence_key: &RemoteEvidenceKey,
    operation_key: &EnvironmentEvidenceKey,
    now: u64,
) -> EvidenceFreshness {
    match state.attempts.get(&operation_key.source()) {
        Some(attempt) if attempt.failure.is_none() => EvidenceFreshness::Fresh,
        _ => match state.evidence.get(evidence_key) {
            Some(evidence) if evidence.expires_at_epoch_ms >= now => EvidenceFreshness::Cached,
            Some(_) => EvidenceFreshness::Stale,
            None => EvidenceFreshness::Unavailable,
        },
    }
}

fn is_user_action_required(reason: EvidenceFailureReason) -> bool {
    matches!(
        reason,
        EvidenceFailureReason::AuthenticationRequired
            | EvidenceFailureReason::RefNotFound
            | EvidenceFailureReason::RepositoryNotFound
            | EvidenceFailureReason::NotFoundOrUnauthorized
    )
}

fn is_transient_failure(reason: EvidenceFailureReason) -> bool {
    matches!(
        reason,
        EvidenceFailureReason::Network
            | EvidenceFailureReason::IncompleteEvidence
            | EvidenceFailureReason::SourceUnavailable
    )
}

fn load_persisted_state(
    state_file: &SourceEvidenceStateFile,
    now: u64,
) -> Result<(CoordinatorState, bool), AppError> {
    let Some(bytes) = state_file.read_optional()? else {
        return Ok((CoordinatorState::default(), false));
    };
    let loaded = serde_json::from_slice::<PersistedCoordinatorState>(&bytes)
        .map_err(|error| invalid_persisted_state(&error.to_string()))
        .and_then(PersistedCoordinatorState::into_coordinator);
    match loaded {
        Ok(mut state) => {
            prune_persisted_state(&mut state, now);
            Ok((state, true))
        }
        Err(error) => {
            state_file.quarantine(now)?;
            log::warn!("update-check state was quarantined: {error}");
            Ok((CoordinatorState::default(), false))
        }
    }
}

fn persist_current_state(inner: &SourceEvidenceCoordinatorInner) -> Result<(), AppError> {
    let Some(state_file) = &inner.state_file else {
        return Ok(());
    };
    let _persistence_guard = inner
        .persistence_lock
        .lock()
        .map_err(|_| coordinator_unavailable())?;
    let now = (inner.now)();
    let persisted = {
        let mut state = state(inner)?;
        prune_persisted_state(&mut state, now);
        PersistedCoordinatorState::from_coordinator(&state, now)
    };
    state_file.write_atomic(&serde_json::to_vec_pretty(&persisted)?)
}

fn update_persisted_state(
    inner: &SourceEvidenceCoordinatorInner,
    mutate: impl FnOnce(&mut CoordinatorState),
) -> Result<(), AppError> {
    let Some(state_file) = &inner.state_file else {
        let mut state = state(inner)?;
        mutate(&mut state);
        return Ok(());
    };
    let _persistence_guard = inner
        .persistence_lock
        .lock()
        .map_err(|_| coordinator_unavailable())?;
    let now = (inner.now)();
    let mut state = state(inner)?;
    let mut next = state.clone();
    mutate(&mut next);
    prune_persisted_state(&mut next, now);
    let persisted = PersistedCoordinatorState::from_coordinator(&next, now);
    state_file.write_atomic(&serde_json::to_vec_pretty(&persisted)?)?;
    *state = next;
    Ok(())
}

fn prune_persisted_state(state: &mut CoordinatorState, now: u64) {
    state.attempts.retain(|_, attempt| {
        attempt
            .failure
            .as_ref()
            .is_some_and(|failure| is_user_action_required(failure.reason))
            || attempt
                .checked_at_epoch_ms
                .saturating_add(DIAGNOSTIC_RETENTION_MS)
                >= now
    });
    state.network_backoff.retain(|_, deadline| *deadline > now);
    state
        .provider_cooldowns
        .retain(|_, deadline| *deadline > now);
    state
        .network_failure_counts
        .retain(|key, _| state.attempts.contains_key(key));

    state.evidence.retain(|key, evidence| {
        state
            .last_referenced
            .get(key)
            .copied()
            .unwrap_or(evidence.checked_at_epoch_ms)
            .saturating_add(SOURCE_RETENTION_MS)
            >= now
    });
    state
        .last_referenced
        .retain(|key, _| state.evidence.contains_key(key));
    state
        .published_order
        .retain(|key, _| state.evidence.contains_key(key));
}

fn state(
    inner: &SourceEvidenceCoordinatorInner,
) -> Result<MutexGuard<'_, CoordinatorState>, AppError> {
    inner.state.lock().map_err(|_| coordinator_unavailable())
}

fn coordinator_unavailable() -> AppError {
    AppError::ExecutionFailed {
        message: "source evidence coordinator state is unavailable".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::future::{poll_fn, Future};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::Poll;
    use std::time::Duration;

    use super::*;
    use crate::core::mutation::CancellationSignal;
    use crate::core::parse_source;
    use crate::core::source_identity::{
        NormalizedRef, RemoteSourceIdentity, SourceIdentity, SourceProvider,
    };
    use crate::environment::types::EnvironmentRef;
    use tempfile::tempdir;

    struct ScriptedDetector {
        calls: AtomicUsize,
        active: AtomicUsize,
        peak: AtomicUsize,
        delay: Duration,
        outcomes: Mutex<VecDeque<Result<EvidenceDetectionOutcome, crate::error::AppError>>>,
    }

    impl ScriptedDetector {
        fn new(outcomes: impl IntoIterator<Item = EvidenceDetectionOutcome>) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                delay: Duration::ZERO,
                outcomes: Mutex::new(outcomes.into_iter().map(Ok).collect()),
            }
        }

        fn delayed(outcome: EvidenceDetectionOutcome, delay: Duration) -> Self {
            Self {
                delay,
                ..Self::new([outcome])
            }
        }

        fn failing(error: AppError) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                delay: Duration::ZERO,
                outcomes: Mutex::new(VecDeque::from([Err(error)])),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn peak(&self) -> usize {
            self.peak.load(Ordering::SeqCst)
        }
    }

    impl SourceEvidenceDetector for ScriptedDetector {
        fn detect<'a>(
            &'a self,
            _request: EvidenceDetectionRequest,
            _previous: Option<RemoteEvidenceEntry>,
            _cancellation: CancellationSignal,
        ) -> EvidenceFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(active, Ordering::SeqCst);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| {
                        Ok(modified(
                            "revision-1",
                            [(
                                "skills/alpha",
                                SkillRevision::GitTreeOid("tree-alpha".into()),
                            )],
                        ))
                    })
            })
        }
    }

    fn key(repository: &str) -> RemoteEvidenceKey {
        RemoteEvidenceKey::new(
            RemoteSourceIdentity::new(SourceProvider::Github, "github.com", repository),
            NormalizedRef::Named("main".to_string()),
        )
    }

    fn throttle_key() -> ProviderThrottleKey {
        ProviderThrottleKey::new(SourceProvider::Github, "github.com")
    }

    fn request(repository: &str, mode: EvidenceCheckMode) -> EvidenceCheckRequest {
        request_for_path(repository, mode, "skills/alpha")
    }

    fn request_for_path(
        repository: &str,
        mode: EvidenceCheckMode,
        skill_path: &str,
    ) -> EvidenceCheckRequest {
        request_for_path_in_environment(repository, mode, skill_path, EnvironmentRef::Native)
    }

    fn request_in_environment(
        repository: &str,
        mode: EvidenceCheckMode,
        environment: EnvironmentRef,
    ) -> EvidenceCheckRequest {
        request_for_path_in_environment(repository, mode, "skills/alpha", environment)
    }

    fn request_for_path_in_environment(
        repository: &str,
        mode: EvidenceCheckMode,
        skill_path: &str,
        environment: EnvironmentRef,
    ) -> EvidenceCheckRequest {
        EvidenceCheckRequest {
            environment,
            key: key(repository),
            throttle_key: throttle_key(),
            mode,
            requested_skill_paths: BTreeSet::from([EvidenceMember::protocol(
                skill_path.to_string(),
            )]),
            acquisition: Arc::new(
                SourceIdentity::from_parsed(
                    &parse_source(&format!("https://github.com/{repository}#main")).unwrap(),
                )
                .unwrap()
                .acquisition()
                .clone(),
            ),
            acquisition_transport_identity: SourceIdentity::from_parsed(
                &parse_source(&format!("https://github.com/{repository}#main")).unwrap(),
            )
            .unwrap()
            .acquisition_transport()
            .clone(),
        }
    }

    fn modified<const N: usize>(
        ref_revision: &str,
        revisions: [(&str, SkillRevision); N],
    ) -> EvidenceDetectionOutcome {
        EvidenceDetectionOutcome::Modified(RemoteEvidenceObservation {
            location_catalog: None,
            snapshot_id: RemoteSnapshotId::new(
                NormalizedRef::Named("main".to_string()),
                "refs/heads/main",
                ref_revision,
            ),
            provider_validation: None,
            catalog_complete: true,
            member_failures: BTreeMap::new(),
            complete_skill_path_catalog: BTreeSet::from([
                "skills/alpha".to_string(),
                "skills/beta".to_string(),
            ]),
            skill_revisions: revisions
                .into_iter()
                .map(|(path, revision)| (path.to_string(), revision))
                .collect::<BTreeMap<_, _>>(),
        })
    }

    fn coordinator(
        detector: Arc<dyn SourceEvidenceDetector>,
        now: Arc<AtomicU64>,
    ) -> SourceEvidenceCoordinator {
        SourceEvidenceCoordinator::with_clock(detector, move || now.load(Ordering::SeqCst))
    }

    fn persistent_coordinator(
        detector: Arc<dyn SourceEvidenceDetector>,
        now: Arc<AtomicU64>,
        path: &std::path::Path,
    ) -> SourceEvidenceCoordinator {
        SourceEvidenceCoordinator::with_clock_and_state_path(
            detector,
            path.to_path_buf(),
            move || now.load(Ordering::SeqCst),
        )
        .expect("persistent coordinator")
    }

    #[tokio::test]
    async fn persisted_relocation_catalog_is_reused_but_legacy_missing_paths_are_rechecked() {
        for legacy in [false, true] {
            let temp = tempdir().unwrap();
            let path = temp.path().join("checks.json");
            let EvidenceDetectionOutcome::Modified(mut observation) = modified("revision-1", [])
            else {
                unreachable!()
            };
            observation.complete_skill_path_catalog = BTreeSet::from(["tools/alpha".into()]);
            observation.member_failures.insert(
                "skills/alpha".into(),
                crate::error::SourceAcquisitionFailureReason::NotFound,
            );
            observation.location_catalog = Some(
                crate::core::update_locations::UpdateLocationCatalog::from_documents(vec![(
                    "tools/alpha/SKILL.md".into(),
                    b"---\nname: alpha\ndescription: alpha\n---\nbody".to_vec(),
                )])
                .unwrap(),
            );
            let detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Modified(
                observation,
            )]));
            let first = persistent_coordinator(detector, Arc::new(AtomicU64::new(1000)), &path);
            first
                .check(
                    request("acme/tools", EvidenceCheckMode::Force),
                    CancellationSignal::default(),
                )
                .await
                .unwrap();
            drop(first);
            if legacy {
                let mut saved: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                for entry in saved["evidence"].as_array_mut().unwrap() {
                    entry["value"]
                        .as_object_mut()
                        .unwrap()
                        .remove("locationCatalog");
                }
                std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
            }
            let detector = Arc::new(ScriptedDetector::new([modified(
                "revision-2",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            )]));
            let second =
                persistent_coordinator(detector.clone(), Arc::new(AtomicU64::new(2000)), &path);
            let result = second
                .check(
                    request("acme/tools", EvidenceCheckMode::Automatic),
                    CancellationSignal::default(),
                )
                .await
                .unwrap();
            assert_eq!(detector.calls(), usize::from(legacy));
            if !legacy {
                assert!(result
                    .evidence
                    .unwrap()
                    .location_catalog
                    .unwrap()
                    .resolve("alpha")
                    .unwrap()
                    .is_some());
            }
        }
    }

    #[tokio::test]
    async fn automatic_reuses_successful_evidence_for_one_hour() {
        let detector = Arc::new(ScriptedDetector::new([
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
            modified(
                "revision-2",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-b".into()))],
            ),
        ]));
        let now = Arc::new(AtomicU64::new(1_000));
        let coordinator = coordinator(detector.clone(), now.clone());

        let first = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        now.store(1_000 + 59 * 60 * 1_000, Ordering::SeqCst);
        let cached = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        now.store(1_000 + 60 * 60 * 1_000 + 1, Ordering::SeqCst);
        let refreshed = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(first.freshness, EvidenceFreshness::Fresh);
        assert_eq!(cached.freshness, EvidenceFreshness::Cached);
        assert_eq!(refreshed.freshness, EvidenceFreshness::Fresh);
        assert_eq!(
            refreshed.evidence.unwrap().snapshot_id.commit_revision,
            "revision-2"
        );
        assert_eq!(detector.calls(), 2);
    }

    #[tokio::test]
    async fn earlier_preparation_cannot_replace_or_extend_a_later_publication() {
        let now = Arc::new(AtomicU64::new(1000));
        let coordinator = coordinator(Arc::new(ScriptedDetector::new([])), now.clone());
        let key = key("acme/tools");
        let first = coordinator.begin_acquisition().unwrap();
        let second = coordinator.begin_acquisition().unwrap();
        for (order, time, commit) in [(second, 2000, "B"), (first, 3000, "A")] {
            now.store(time, Ordering::SeqCst);
            coordinator
                .record_acquisition(
                    order,
                    key.clone(),
                    EnvironmentKey::Native,
                    RemoteSnapshotId::new(
                        NormalizedRef::Named("main".into()),
                        "refs/heads/main",
                        commit,
                    ),
                    BTreeMap::from([(
                        "skills/alpha".to_string(),
                        SkillRevision::GitTreeOid(format!("tree-{commit}")),
                    )]),
                )
                .unwrap();
        }
        let result = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .unwrap();
        assert_eq!(result.snapshot_id.commit_revision, "B");
        assert_eq!(result.checked_at_epoch_ms, 2000);
    }

    #[tokio::test]
    async fn superseded_check_keeps_provider_limit_without_replacing_prepared_evidence() {
        struct DelayedLimit {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        impl SourceEvidenceDetector for DelayedLimit {
            fn detect<'a>(
                &'a self,
                _: EvidenceDetectionRequest,
                _: Option<RemoteEvidenceEntry>,
                _: CancellationSignal,
            ) -> EvidenceFuture<'a> {
                Box::pin(async {
                    self.started.notify_one();
                    self.release.notified().await;
                    Ok(EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                        reason: EvidenceFailureReason::RateLimited,
                        message: "429".into(),
                        retry_at_epoch_ms: Some(5000),
                        provider_cooldown: true,
                    }))
                })
            }
        }
        for existing_deadline in [None, Some(6000)] {
            let detector = Arc::new(DelayedLimit {
                started: Default::default(),
                release: Default::default(),
            });
            let now = Arc::new(AtomicU64::new(1000));
            let coordinator = coordinator(detector.clone(), now.clone());
            let check = request("acme/tools", EvidenceCheckMode::Force);
            let pending = tokio::spawn({
                let coordinator = coordinator.clone();
                let check = check.clone();
                async move {
                    coordinator
                        .check(check, CancellationSignal::default())
                        .await
                }
            });
            detector.started.notified().await;
            now.store(2000, Ordering::SeqCst);
            coordinator
                .record_acquisition(
                    coordinator.begin_acquisition().unwrap(),
                    check.key,
                    EnvironmentKey::Native,
                    RemoteSnapshotId::new(
                        NormalizedRef::Named("main".into()),
                        "refs/heads/main",
                        "B",
                    ),
                    BTreeMap::from([(
                        "skills/alpha".into(),
                        SkillRevision::GitTreeOid("tree-B".into()),
                    )]),
                )
                .unwrap();
            if let Some(deadline) = existing_deadline {
                coordinator.record_provider_cooldown(
                    &EnvironmentRef::Native,
                    check.throttle_key.clone(),
                    deadline,
                );
            }
            now.store(3000, Ordering::SeqCst);
            detector.release.notify_one();
            let result = pending.await.unwrap().unwrap();
            let evidence = result.evidence.unwrap();
            assert_eq!(evidence.snapshot_id.commit_revision, "B");
            assert_eq!(evidence.expires_at_epoch_ms, 2000 + EVIDENCE_TTL_MS);
            assert!(result.last_attempt.unwrap().failure.is_none());
            let deadline = existing_deadline.unwrap_or(5000);
            assert_eq!(
                coordinator
                    .provider_cooldown_deadline(&EnvironmentRef::Native, &check.throttle_key),
                Some(deadline)
            );
            let other = coordinator
                .check(
                    request("acme/other", EvidenceCheckMode::Force),
                    CancellationSignal::default(),
                )
                .await
                .unwrap();
            assert_eq!(other.freshness, EvidenceFreshness::CoolingDown);
            assert_eq!(
                other
                    .last_attempt
                    .unwrap()
                    .failure
                    .unwrap()
                    .retry_at_epoch_ms,
                Some(deadline)
            );
        }
    }

    #[tokio::test]
    async fn prepared_snapshot_survives_completion_of_an_earlier_check() {
        let (detector, mut started) = ControlledBatchDetector::new(BTreeSet::new());
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1000)));
        let check = request("acme/tools", EvidenceCheckMode::Force);
        let pending = tokio::spawn({
            let coordinator = coordinator.clone();
            let check = check.clone();
            async move {
                coordinator
                    .check(check, CancellationSignal::default())
                    .await
            }
        });
        started.recv().await.unwrap();
        coordinator
            .record_acquisition(
                coordinator.begin_acquisition().unwrap(),
                check.key,
                EnvironmentKey::Native,
                RemoteSnapshotId::new(
                    NormalizedRef::Named("main".into()),
                    "refs/heads/main",
                    "prepared-B",
                ),
                BTreeMap::from([(
                    "skills/alpha".into(),
                    SkillRevision::GitTreeOid("tree-B".into()),
                )]),
            )
            .unwrap();
        detector.release_one();
        assert_eq!(
            pending
                .await
                .unwrap()
                .unwrap()
                .evidence
                .unwrap()
                .snapshot_id
                .commit_revision,
            "prepared-B"
        );
    }

    #[tokio::test]
    async fn force_requests_join_the_same_inflight_detection() {
        let (detector, mut started) = ControlledBatchDetector::new(BTreeSet::new());
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));

        let left = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request("acme/tools", EvidenceCheckMode::Force),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        started.recv().await.expect("first detection started");
        let mut right = Box::pin(coordinator.check(
            request("acme/tools", EvidenceCheckMode::Force),
            CancellationSignal::default(),
        ));
        assert_pending(right.as_mut()).await;
        detector.release_one();

        assert!(left.await.unwrap().is_ok());
        assert!(right.await.is_ok());
        assert_eq!(detector.calls(), 1);
    }

    #[tokio::test]
    async fn force_respects_provider_cooldown() {
        let detector = Arc::new(ScriptedDetector::new([modified("revision-1", [])]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        coordinator.record_provider_cooldown(&EnvironmentRef::Native, throttle_key(), 2_000);

        let result = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(result.freshness, EvidenceFreshness::CoolingDown);
        assert_eq!(detector.calls(), 0);
    }

    #[tokio::test]
    async fn provider_cooldown_is_the_latest_failure_exposed_to_the_caller() {
        let detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Failed(
            EvidenceDetectionFailure::network("offline"),
        )]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        coordinator.record_provider_cooldown(&EnvironmentRef::Native, throttle_key(), 5_000);

        let result = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let failure = result.last_attempt.unwrap().failure.unwrap();

        assert_eq!(result.freshness, EvidenceFreshness::CoolingDown);
        assert_eq!(failure.reason, EvidenceFailureReason::RateLimited);
        assert_eq!(failure.retry_at_epoch_ms, Some(5_000));
        assert!(failure.provider_cooldown);
        assert_eq!(detector.calls(), 1);
    }

    #[tokio::test]
    async fn provider_cooldown_is_isolated_by_environment() {
        let detector = Arc::new(ScriptedDetector::new([modified(
            "revision-1",
            [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
        )]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        coordinator.record_provider_cooldown(&EnvironmentRef::Native, throttle_key(), 2_000);

        let wsl = coordinator
            .check(
                request_in_environment(
                    "acme/tools",
                    EvidenceCheckMode::Force,
                    EnvironmentRef::Wsl {
                        distro_name: "Ubuntu".to_string(),
                    },
                ),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(wsl.freshness, EvidenceFreshness::Fresh);
        assert_eq!(detector.calls(), 1);
    }

    #[tokio::test]
    async fn provider_cooldown_normalizes_wsl_distro_identity() {
        let detector = Arc::new(ScriptedDetector::new([modified("revision-1", [])]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        coordinator.record_provider_cooldown(
            &EnvironmentRef::Wsl {
                distro_name: "Ubuntu".to_string(),
            },
            throttle_key(),
            2_000,
        );

        let result = coordinator
            .check(
                request_in_environment(
                    "acme/tools",
                    EvidenceCheckMode::Force,
                    EnvironmentRef::Wsl {
                        distro_name: "ubuntu".to_string(),
                    },
                ),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(result.freshness, EvidenceFreshness::CoolingDown);
        assert_eq!(detector.calls(), 0);
    }

    #[tokio::test]
    async fn automatic_respects_network_backoff() {
        let detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Failed(
            EvidenceDetectionFailure {
                reason: EvidenceFailureReason::Network,
                message: "offline".to_string(),
                retry_at_epoch_ms: Some(2_000),
                provider_cooldown: false,
            },
        )]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        let backed_off = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(backed_off.freshness, EvidenceFreshness::BackingOff);
        assert_eq!(detector.calls(), 1);
    }

    #[tokio::test]
    async fn automatic_does_not_repeat_user_action_failures_but_force_can_retry() {
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                reason: EvidenceFailureReason::AuthenticationRequired,
                message: "token required".to_string(),
                retry_at_epoch_ms: None,
                provider_cooldown: false,
            }),
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
        ]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));

        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let automatic = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            automatic.last_attempt.unwrap().failure.unwrap().reason,
            EvidenceFailureReason::AuthenticationRequired
        );
        assert_eq!(detector.calls(), 1);

        let forced = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(forced.freshness, EvidenceFreshness::Fresh);
        assert_eq!(detector.calls(), 2);
    }

    #[tokio::test]
    async fn every_user_action_failure_suppresses_automatic_and_allows_force_retry() {
        for reason in [
            EvidenceFailureReason::AuthenticationRequired,
            EvidenceFailureReason::RefNotFound,
            EvidenceFailureReason::RepositoryNotFound,
            EvidenceFailureReason::NotFoundOrUnauthorized,
        ] {
            let detector = Arc::new(ScriptedDetector::new([
                EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                    reason,
                    message: "user action required".to_string(),
                    retry_at_epoch_ms: None,
                    provider_cooldown: false,
                }),
                modified(
                    "revision-1",
                    [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
                ),
            ]));
            let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));

            coordinator
                .check(
                    request("acme/tools", EvidenceCheckMode::Automatic),
                    CancellationSignal::default(),
                )
                .await
                .unwrap();
            let suppressed = coordinator
                .check(
                    request("acme/tools", EvidenceCheckMode::Automatic),
                    CancellationSignal::default(),
                )
                .await
                .unwrap();

            assert_eq!(
                suppressed.last_attempt.unwrap().failure.unwrap().reason,
                reason
            );
            assert_eq!(detector.calls(), 1);

            let forced = coordinator
                .check(
                    request("acme/tools", EvidenceCheckMode::Force),
                    CancellationSignal::default(),
                )
                .await
                .unwrap();
            assert_eq!(forced.freshness, EvidenceFreshness::Fresh);
            assert_eq!(detector.calls(), 2);
        }
    }

    #[tokio::test]
    async fn credential_change_clears_only_native_github_auth_suppression_and_cooldown() {
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                reason: EvidenceFailureReason::AuthenticationRequired,
                message: "token required".to_string(),
                retry_at_epoch_ms: None,
                provider_cooldown: false,
            }),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("offline")),
        ]));
        let coordinator = coordinator(detector, Arc::new(AtomicU64::new(1_000)));
        coordinator
            .check(
                request("acme/private", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        coordinator
            .check(
                request("acme/network", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        coordinator.record_provider_cooldown(&EnvironmentRef::Native, throttle_key(), 60_000);

        coordinator.clear_native_github_auth_suppression().unwrap();

        let auth_key = EnvironmentEvidenceKey::new(&EnvironmentRef::Native, &key("acme/private"));
        let network_key =
            EnvironmentEvidenceKey::new(&EnvironmentRef::Native, &key("acme/network"));
        let throttle = EnvironmentThrottleKey::new(&EnvironmentRef::Native, &throttle_key());
        let state = state(&coordinator.inner).unwrap();
        assert!(!state.attempts.contains_key(&auth_key));
        assert!(state.attempts.contains_key(&network_key));
        assert!(state.network_backoff.contains_key(&network_key));
        assert!(state.network_failure_counts.contains_key(&network_key));
        assert!(!state.provider_cooldowns.contains_key(&throttle));
    }

    #[tokio::test]
    async fn credential_cleanup_write_failure_keeps_memory_and_disk_suppression() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let now = Arc::new(AtomicU64::new(1_000));
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                reason: EvidenceFailureReason::AuthenticationRequired,
                message: "token required".to_string(),
                retry_at_epoch_ms: None,
                provider_cooldown: false,
            }),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                reason: EvidenceFailureReason::RateLimited,
                message: "rate limited".to_string(),
                retry_at_epoch_ms: Some(60_000),
                provider_cooldown: true,
            }),
            modified(
                "unexpected-revision",
                [(
                    "skills/alpha",
                    SkillRevision::GitTreeOid("unexpected-tree".into()),
                )],
            ),
        ]));
        let coordinator = persistent_coordinator(detector.clone(), now.clone(), &path);
        coordinator
            .check(
                request("acme/private", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        coordinator
            .check(
                request("acme/limited", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let persisted_before = std::fs::read(&path).expect("persisted state before cleanup");
        coordinator
            .inner
            .state_file
            .as_ref()
            .expect("state file")
            .set_write_failure(true);

        assert!(coordinator.clear_native_github_auth_suppression().is_err());
        coordinator
            .inner
            .state_file
            .as_ref()
            .expect("state file")
            .set_write_failure(false);
        assert_eq!(
            std::fs::read(&path).expect("persisted state after cleanup"),
            persisted_before
        );

        let cooling_down = coordinator
            .check(
                request("acme/private", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(cooling_down.freshness, EvidenceFreshness::CoolingDown);
        assert_eq!(detector.calls(), 2);

        let restarted_now = Arc::new(AtomicU64::new(1_000));
        let restarted_detector = Arc::new(ScriptedDetector::new([modified(
            "unexpected-restart-revision",
            [(
                "skills/alpha",
                SkillRevision::GitTreeOid("unexpected-restart-tree".into()),
            )],
        )]));
        let restarted =
            persistent_coordinator(restarted_detector.clone(), restarted_now.clone(), &path);
        let restarted_cooldown = restarted
            .check(
                request("acme/private", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(restarted_cooldown.freshness, EvidenceFreshness::CoolingDown);
        assert_eq!(restarted_detector.calls(), 0);
        restarted_now.store(60_001, Ordering::SeqCst);
        let restarted_suppression = restarted
            .check(
                request("acme/private", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            restarted_suppression.freshness,
            EvidenceFreshness::Unavailable
        );
        assert_eq!(restarted_detector.calls(), 0);

        now.store(60_001, Ordering::SeqCst);
        let still_suppressed = coordinator
            .check(
                request("acme/private", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(still_suppressed.freshness, EvidenceFreshness::Unavailable);
        assert_eq!(detector.calls(), 2);
    }

    #[tokio::test]
    async fn credential_cleanup_converges_after_an_unconfirmed_publish() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let now = Arc::new(AtomicU64::new(1_000));
        let detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Failed(
            EvidenceDetectionFailure {
                reason: EvidenceFailureReason::AuthenticationRequired,
                message: "token required".to_string(),
                retry_at_epoch_ms: None,
                provider_cooldown: false,
            },
        )]));
        let coordinator = persistent_coordinator(detector, now.clone(), &path);
        coordinator
            .check(
                request("acme/private", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        coordinator
            .inner
            .state_file
            .as_ref()
            .expect("state file")
            .set_post_publish_failure(true);

        coordinator.clear_native_github_auth_suppression().unwrap();

        let operation = EnvironmentEvidenceKey::new(&EnvironmentRef::Native, &key("acme/private"));
        assert!(!state(&coordinator.inner)
            .unwrap()
            .attempts
            .contains_key(&operation));
        drop(coordinator);
        let restarted = persistent_coordinator(Arc::new(ScriptedDetector::new([])), now, &path);
        assert!(!state(&restarted.inner)
            .unwrap()
            .attempts
            .contains_key(&operation));
    }

    #[tokio::test]
    async fn source_repair_clears_only_the_exact_environment_and_source() {
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("first")),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("second")),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("wsl-first")),
        ]));
        let coordinator = coordinator(detector, Arc::new(AtomicU64::new(1_000)));
        coordinator
            .check(
                request("acme/first", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        coordinator
            .check(
                request("acme/second", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        coordinator
            .check(
                request_in_environment(
                    "acme/first",
                    EvidenceCheckMode::Force,
                    EnvironmentRef::Wsl {
                        distro_name: "Ubuntu".to_string(),
                    },
                ),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        coordinator.record_provider_cooldown(&EnvironmentRef::Native, throttle_key(), 60_000);

        coordinator
            .clear_source_suppression(&EnvironmentRef::Native, &key("acme/first"))
            .unwrap();

        let first = EnvironmentEvidenceKey::new(&EnvironmentRef::Native, &key("acme/first"));
        let second = EnvironmentEvidenceKey::new(&EnvironmentRef::Native, &key("acme/second"));
        let wsl_first = EnvironmentEvidenceKey::new(
            &EnvironmentRef::Wsl {
                distro_name: "Ubuntu".to_string(),
            },
            &key("acme/first"),
        );
        let throttle = EnvironmentThrottleKey::new(&EnvironmentRef::Native, &throttle_key());
        let state = state(&coordinator.inner).unwrap();
        assert!(!state.attempts.contains_key(&first));
        assert!(!state.network_backoff.contains_key(&first));
        assert!(!state.network_failure_counts.contains_key(&first));
        assert!(state.attempts.contains_key(&second));
        assert!(state.network_backoff.contains_key(&second));
        assert!(state.network_failure_counts.contains_key(&second));
        assert!(state.attempts.contains_key(&wsl_first));
        assert!(state.network_backoff.contains_key(&wsl_first));
        assert!(state.network_failure_counts.contains_key(&wsl_first));
        assert!(state.provider_cooldowns.contains_key(&throttle));
    }

    #[tokio::test]
    async fn source_cleanup_write_failure_keeps_memory_and_disk_backoff() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let now = Arc::new(AtomicU64::new(1_000));
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("offline")),
            modified(
                "unexpected-revision",
                [(
                    "skills/alpha",
                    SkillRevision::GitTreeOid("unexpected-tree".into()),
                )],
            ),
        ]));
        let coordinator = persistent_coordinator(detector.clone(), now.clone(), &path);
        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let persisted_before = std::fs::read(&path).expect("persisted state before cleanup");
        coordinator
            .inner
            .state_file
            .as_ref()
            .expect("state file")
            .set_write_failure(true);

        assert!(coordinator
            .clear_source_suppression(&EnvironmentRef::Native, &key("acme/tools"))
            .is_err());
        coordinator
            .inner
            .state_file
            .as_ref()
            .expect("state file")
            .set_write_failure(false);
        assert_eq!(
            std::fs::read(&path).expect("persisted state after cleanup"),
            persisted_before
        );

        let backed_off = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(backed_off.freshness, EvidenceFreshness::BackingOff);
        assert_eq!(detector.calls(), 1);

        let restarted_detector = Arc::new(ScriptedDetector::new([modified(
            "unexpected-restart-revision",
            [(
                "skills/alpha",
                SkillRevision::GitTreeOid("unexpected-restart-tree".into()),
            )],
        )]));
        let restarted = persistent_coordinator(restarted_detector.clone(), now, &path);
        let restarted_backoff = restarted
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(restarted_backoff.freshness, EvidenceFreshness::BackingOff);
        assert_eq!(restarted_detector.calls(), 0);
    }

    #[tokio::test]
    async fn force_bypasses_transient_backoff_and_all_transient_failures_share_the_schedule() {
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("offline")),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::incomplete("truncated")),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                reason: EvidenceFailureReason::SourceUnavailable,
                message: "unavailable".to_string(),
                retry_at_epoch_ms: None,
                provider_cooldown: false,
            }),
        ]));
        let now = Arc::new(AtomicU64::new(1_000));
        let coordinator = coordinator(detector.clone(), now.clone());

        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        now.store(31_000, Ordering::SeqCst);
        let automatic = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(automatic.freshness, EvidenceFreshness::Unavailable);
        assert_eq!(
            automatic.last_attempt.unwrap().failure.unwrap().reason,
            EvidenceFailureReason::IncompleteEvidence
        );

        let blocked = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(blocked.freshness, EvidenceFreshness::BackingOff);
        assert_eq!(detector.calls(), 2);

        let forced = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            forced.last_attempt.unwrap().failure.unwrap().reason,
            EvidenceFailureReason::SourceUnavailable
        );
        assert_eq!(detector.calls(), 3);
    }

    #[tokio::test]
    async fn transient_backoff_follows_the_full_schedule_and_survives_restart() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let now = Arc::new(AtomicU64::new(1_000));
        let cases = [
            (EvidenceFailureReason::Network, 30_000),
            (EvidenceFailureReason::IncompleteEvidence, 60_000),
            (EvidenceFailureReason::SourceUnavailable, 2 * 60_000),
            (EvidenceFailureReason::Network, 5 * 60_000),
            (EvidenceFailureReason::IncompleteEvidence, 10 * 60_000),
            (EvidenceFailureReason::SourceUnavailable, 30 * 60_000),
            (EvidenceFailureReason::Network, 30 * 60_000),
        ];
        let mut previous_deadline = None;

        for (reason, expected_delay) in cases {
            if let Some(deadline) = previous_deadline {
                now.store(deadline - 1, Ordering::SeqCst);
            }
            let failure = match reason {
                EvidenceFailureReason::Network => EvidenceDetectionFailure::network("offline"),
                EvidenceFailureReason::IncompleteEvidence => {
                    EvidenceDetectionFailure::incomplete("incomplete")
                }
                EvidenceFailureReason::SourceUnavailable => EvidenceDetectionFailure {
                    reason,
                    message: "unavailable".to_string(),
                    retry_at_epoch_ms: None,
                    provider_cooldown: false,
                },
                _ => unreachable!("only transient failures belong in this schedule"),
            };
            let detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Failed(
                failure,
            )]));
            let coordinator = persistent_coordinator(detector.clone(), now.clone(), &path);

            if let Some(deadline) = previous_deadline {
                let blocked = coordinator
                    .check(
                        request("acme/tools", EvidenceCheckMode::Automatic),
                        CancellationSignal::default(),
                    )
                    .await
                    .unwrap();
                assert_eq!(blocked.freshness, EvidenceFreshness::BackingOff);
                assert_eq!(detector.calls(), 0);
                now.store(deadline, Ordering::SeqCst);
            }

            let checked_at = now.load(Ordering::SeqCst);
            let result = coordinator
                .check(
                    request("acme/tools", EvidenceCheckMode::Automatic),
                    CancellationSignal::default(),
                )
                .await
                .unwrap();
            let failure = result.last_attempt.unwrap().failure.unwrap();
            let deadline = checked_at + expected_delay;

            assert_eq!(failure.reason, reason);
            assert_eq!(failure.retry_at_epoch_ms, Some(deadline));
            assert_eq!(detector.calls(), 1);
            previous_deadline = Some(deadline);
            drop(coordinator);
        }
    }

    #[tokio::test]
    async fn network_backoff_is_isolated_by_environment() {
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("offline")),
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
        ]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));

        let native = coordinator
            .check(
                request_in_environment(
                    "acme/tools",
                    EvidenceCheckMode::Force,
                    EnvironmentRef::Native,
                ),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let wsl = coordinator
            .check(
                request_in_environment(
                    "acme/tools",
                    EvidenceCheckMode::Force,
                    EnvironmentRef::Wsl {
                        distro_name: "Ubuntu".to_string(),
                    },
                ),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(native.freshness, EvidenceFreshness::Unavailable);
        assert_eq!(wsl.freshness, EvidenceFreshness::Fresh);
        assert_eq!(detector.calls(), 2);
    }

    #[tokio::test]
    async fn in_flight_detection_is_isolated_by_environment() {
        let detector = Arc::new(ScriptedDetector::delayed(
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
            Duration::from_millis(60),
        ));
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));

        let native = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_in_environment(
                            "acme/tools",
                            EvidenceCheckMode::Force,
                            EnvironmentRef::Native,
                        ),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        let wsl = coordinator.check(
            request_in_environment(
                "acme/tools",
                EvidenceCheckMode::Force,
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                },
            ),
            CancellationSignal::default(),
        );

        assert!(native.await.unwrap().is_ok());
        assert!(wsl.await.is_ok());
        assert_eq!(detector.calls(), 2);
    }

    #[tokio::test]
    async fn successful_evidence_is_shared_across_environments() {
        let detector = Arc::new(ScriptedDetector::new([modified(
            "revision-1",
            [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
        )]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));

        coordinator
            .check(
                request_in_environment(
                    "acme/tools",
                    EvidenceCheckMode::Automatic,
                    EnvironmentRef::Native,
                ),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let wsl = coordinator
            .check(
                request_in_environment(
                    "acme/tools",
                    EvidenceCheckMode::Automatic,
                    EnvironmentRef::Wsl {
                        distro_name: "Ubuntu".to_string(),
                    },
                ),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(wsl.freshness, EvidenceFreshness::Cached);
        assert_eq!(wsl.last_attempt, None);
        assert_eq!(detector.calls(), 1);
    }

    #[tokio::test]
    async fn persisted_evidence_is_reused_after_restart() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let now = Arc::new(AtomicU64::new(1_000));
        let first_detector = Arc::new(ScriptedDetector::new([modified(
            "revision-1",
            [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
        )]));
        let first = persistent_coordinator(first_detector.clone(), now.clone(), &path);

        first
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(first_detector.calls(), 1);
        drop(first);

        now.store(2_000, Ordering::SeqCst);
        let second_detector = Arc::new(ScriptedDetector::new([]));
        let second = persistent_coordinator(second_detector.clone(), now, &path);
        let cached = second
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(cached.freshness, EvidenceFreshness::Cached);
        assert_eq!(second_detector.calls(), 0);
    }

    #[tokio::test]
    async fn user_action_failure_remains_suppressed_after_restart_but_force_can_retry() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let now = Arc::new(AtomicU64::new(1_000));
        let first_detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Failed(
            EvidenceDetectionFailure {
                reason: EvidenceFailureReason::AuthenticationRequired,
                message: "token required".to_string(),
                retry_at_epoch_ms: None,
                provider_cooldown: false,
            },
        )]));
        let first = persistent_coordinator(first_detector.clone(), now.clone(), &path);
        first
            .check(
                request("acme/private", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(first_detector.calls(), 1);
        drop(first);

        now.store(2_000, Ordering::SeqCst);
        let second_detector = Arc::new(ScriptedDetector::new([modified(
            "revision-1",
            [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
        )]));
        let second = persistent_coordinator(second_detector.clone(), now, &path);
        let automatic = second
            .check(
                request("acme/private", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(automatic.freshness, EvidenceFreshness::Unavailable);
        assert_eq!(
            automatic.last_attempt.unwrap().failure.unwrap().reason,
            EvidenceFailureReason::AuthenticationRequired,
        );
        assert_eq!(second_detector.calls(), 0);

        let forced = second
            .check(
                request("acme/private", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(forced.freshness, EvidenceFreshness::Fresh);
        assert_eq!(second_detector.calls(), 1);
    }

    #[tokio::test]
    async fn provider_cooldown_remains_effective_after_restart_until_its_deadline() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let now = Arc::new(AtomicU64::new(1_000));
        let first_detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Failed(
            EvidenceDetectionFailure {
                reason: EvidenceFailureReason::RateLimited,
                message: "rate limited".to_string(),
                retry_at_epoch_ms: Some(5_000),
                provider_cooldown: true,
            },
        )]));
        let first = persistent_coordinator(first_detector.clone(), now.clone(), &path);
        first
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(first_detector.calls(), 1);
        drop(first);

        now.store(2_000, Ordering::SeqCst);
        let second_detector = Arc::new(ScriptedDetector::new([modified(
            "revision-1",
            [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
        )]));
        let second = persistent_coordinator(second_detector.clone(), now.clone(), &path);
        let blocked = second
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let failure = blocked.last_attempt.unwrap().failure.unwrap();

        assert_eq!(blocked.freshness, EvidenceFreshness::CoolingDown);
        assert_eq!(failure.retry_at_epoch_ms, Some(5_000));
        assert_eq!(second_detector.calls(), 0);

        now.store(5_000, Ordering::SeqCst);
        let refreshed = second
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(refreshed.freshness, EvidenceFreshness::Fresh);
        assert_eq!(second_detector.calls(), 1);
    }

    #[tokio::test]
    async fn corrupt_persisted_state_is_quarantined_before_rebuilding() {
        let temp = tempdir().expect("tempdir");
        let state_dir = temp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let path = state_dir.join("update-check.json");
        std::fs::write(&path, b"not-json").expect("corrupt state");
        let detector = Arc::new(ScriptedDetector::new([modified(
            "revision-1",
            [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
        )]));
        let coordinator =
            persistent_coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)), &path);

        assert!(!path.exists());
        assert!(std::fs::read_dir(&state_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("update-check.json.corrupt-")));

        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(detector.calls(), 1);
    }

    #[tokio::test]
    async fn persisted_failure_omits_raw_provider_message() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Failed(
            EvidenceDetectionFailure::network("secret-provider-error"),
        )]));
        let coordinator = persistent_coordinator(detector, Arc::new(AtomicU64::new(1_000)), &path);

        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        let persisted = std::fs::read_to_string(path).expect("persisted state");
        assert!(!persisted.contains("secret-provider-error"));
        assert!(persisted.contains("network"));
    }

    #[tokio::test]
    async fn persisted_state_prunes_diagnostics_after_seven_days_and_sources_after_thirty() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/update-check.json");
        let now = Arc::new(AtomicU64::new(1_000));
        let detector = Arc::new(ScriptedDetector::new([
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("offline")),
        ]));
        let coordinator = persistent_coordinator(detector, now.clone(), &path);
        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        now.store(2_000, Ordering::SeqCst);
        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        drop(coordinator);

        now.store(2_000 + 8 * 24 * 60 * 60 * 1_000, Ordering::SeqCst);
        drop(persistent_coordinator(
            Arc::new(ScriptedDetector::new([])),
            now.clone(),
            &path,
        ));
        let after_diagnostic_cleanup: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            after_diagnostic_cleanup["attempts"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            after_diagnostic_cleanup["evidence"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        now.store(2_000 + 31 * 24 * 60 * 60 * 1_000, Ordering::SeqCst);
        drop(persistent_coordinator(
            Arc::new(ScriptedDetector::new([])),
            now,
            &path,
        ));
        let after_source_cleanup: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            after_source_cleanup["evidence"].as_array().unwrap().len(),
            0
        );
    }

    #[tokio::test]
    async fn network_backoff_doubles_and_resets_after_success() {
        let now = Arc::new(AtomicU64::new(1_000));
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("first")),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("second")),
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("after success")),
        ]));
        let coordinator = SourceEvidenceCoordinator::with_clock(detector.clone(), {
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        });

        let first = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(first.freshness, EvidenceFreshness::Unavailable);
        assert_eq!(detector.calls(), 1);

        now.store(30_999, Ordering::SeqCst);
        let backing_off = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(backing_off.freshness, EvidenceFreshness::BackingOff);
        assert_eq!(detector.calls(), 1);

        now.store(31_000, Ordering::SeqCst);
        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(detector.calls(), 2);

        now.store(90_999, Ordering::SeqCst);
        let backing_off = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(backing_off.freshness, EvidenceFreshness::BackingOff);
        assert_eq!(detector.calls(), 2);

        now.store(91_000, Ordering::SeqCst);
        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(detector.calls(), 3);

        now.store(91_001, Ordering::SeqCst);
        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(detector.calls(), 4);
        let operation_key =
            EnvironmentEvidenceKey::new(&EnvironmentRef::Native, &key("acme/tools"));
        assert_eq!(
            state(&coordinator.inner)
                .unwrap()
                .network_backoff
                .get(&operation_key),
            Some(&121_001),
        );

        now.store(120_999, Ordering::SeqCst);
        let cached = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(cached.freshness, EvidenceFreshness::Cached);
        assert_eq!(detector.calls(), 4);
    }

    #[tokio::test]
    async fn failed_refresh_preserves_last_successful_evidence_and_ttl() {
        let detector = Arc::new(ScriptedDetector::new([
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network("offline")),
        ]));
        let now = Arc::new(AtomicU64::new(1_000));
        let coordinator = coordinator(detector, now.clone());
        let first = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let first_evidence = first.evidence.unwrap();

        now.store(first_evidence.expires_at_epoch_ms + 1, Ordering::SeqCst);
        let failed = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(failed.freshness, EvidenceFreshness::Stale);
        assert_eq!(failed.evidence.unwrap(), first_evidence);
        assert_eq!(
            failed.last_attempt.unwrap().failure.unwrap().reason,
            EvidenceFailureReason::Network
        );
    }

    #[tokio::test]
    async fn not_modified_refreshes_ttl_without_replacing_cached_facts() {
        let detector = Arc::new(ScriptedDetector::new([
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
            EvidenceDetectionOutcome::NotModified,
        ]));
        let now = Arc::new(AtomicU64::new(1_000));
        let coordinator = coordinator(detector.clone(), now.clone());

        let first = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .unwrap();
        now.store(first.expires_at_epoch_ms + 1, Ordering::SeqCst);
        let refreshed = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let evidence = refreshed.evidence.unwrap();

        assert_eq!(refreshed.freshness, EvidenceFreshness::Fresh);
        assert_eq!(evidence.snapshot_id.commit_revision, "revision-1");
        assert_eq!(evidence.skill_revisions, first.skill_revisions);
        assert_eq!(
            evidence.expires_at_epoch_ms,
            now.load(Ordering::SeqCst) + EVIDENCE_TTL_MS
        );
        assert_eq!(detector.calls(), 2);
    }

    #[tokio::test]
    async fn sparse_revisions_merge_only_under_the_same_ref_revision() {
        let detector = Arc::new(ScriptedDetector::new([
            modified(
                "revision-1",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a".into()))],
            ),
            modified(
                "revision-1",
                [("skills/beta", SkillRevision::GitTreeOid("tree-b".into()))],
            ),
            modified(
                "revision-2",
                [("skills/alpha", SkillRevision::GitTreeOid("tree-a2".into()))],
            ),
        ]));
        let coordinator = coordinator(detector, Arc::new(AtomicU64::new(1_000)));

        coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let merged = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .unwrap();
        assert_eq!(merged.skill_revisions.len(), 2);

        let replaced = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Force),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .unwrap();
        assert_eq!(replaced.snapshot_id.commit_revision, "revision-2");
        assert_eq!(replaced.skill_revisions.len(), 1);
    }

    #[tokio::test]
    async fn detector_concurrency_is_limited_to_four() {
        let detector = Arc::new(ScriptedDetector::delayed(
            modified(
                "revision-1",
                [(
                    "skills/alpha",
                    SkillRevision::GitTreeOid("tree-alpha".into()),
                )],
            ),
            Duration::from_millis(40),
        ));
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));
        let checks = (0..8)
            .map(|index| {
                let coordinator = coordinator.clone();
                tokio::spawn(async move {
                    coordinator
                        .check(
                            request(&format!("acme/tools-{index}"), EvidenceCheckMode::Force),
                            CancellationSignal::default(),
                        )
                        .await
                })
            })
            .collect::<Vec<_>>();
        for check in checks {
            check.await.unwrap().unwrap();
        }

        assert_eq!(detector.peak(), DETECTOR_CONCURRENCY_LIMIT);
    }

    #[tokio::test]
    async fn cancelling_one_waiter_does_not_cancel_shared_detection() {
        let (detector, mut started) = ControlledBatchDetector::new(BTreeSet::new());
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));
        let cancellation = CancellationSignal::default();
        let cancelled_waiter = {
            let coordinator = coordinator.clone();
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request("acme/tools", EvidenceCheckMode::Force),
                        cancellation,
                    )
                    .await
            })
        };
        started.recv().await.expect("shared detection started");
        let mut surviving_waiter = Box::pin(coordinator.check(
            request("acme/tools", EvidenceCheckMode::Force),
            CancellationSignal::default(),
        ));
        assert_pending(surviving_waiter.as_mut()).await;
        cancellation.cancel();

        assert!(matches!(
            cancelled_waiter.await.unwrap(),
            Err(crate::error::AppError::MutationCancelled)
        ));
        detector.release_one();
        assert!(surviving_waiter.await.is_ok());
        assert_eq!(detector.calls(), 1);
    }

    #[tokio::test]
    async fn cancelling_the_last_waiter_cancels_shared_detection() {
        let (detector, mut started) = ControlledBatchDetector::new(BTreeSet::new());
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));
        let cancellation = CancellationSignal::default();
        let waiter = {
            let coordinator = coordinator.clone();
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request("acme/tools", EvidenceCheckMode::Force),
                        cancellation,
                    )
                    .await
            })
        };
        started.recv().await.expect("shared detection started");

        cancellation.cancel();
        assert!(matches!(
            waiter.await.unwrap(),
            Err(crate::error::AppError::MutationCancelled)
        ));
        let observed = tokio::time::timeout(Duration::from_millis(50), async {
            while detector.cancelled() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        detector.release_one();
        assert!(
            observed.is_ok(),
            "shared detector did not receive cancellation"
        );
    }

    #[tokio::test]
    async fn a_new_waiter_restarts_after_an_abandoned_detection_finishes() {
        let (detector, mut started) = ControlledBatchDetector::new(BTreeSet::new());
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));
        let cancellation = CancellationSignal::default();
        let abandoned = {
            let coordinator = coordinator.clone();
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request("acme/tools", EvidenceCheckMode::Force),
                        cancellation,
                    )
                    .await
            })
        };
        started.recv().await.expect("first detection started");
        cancellation.cancel();
        assert!(matches!(
            abandoned.await.unwrap(),
            Err(crate::error::AppError::MutationCancelled)
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while detector.cancelled() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detector observed cancellation");

        let retry = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request("acme/tools", EvidenceCheckMode::Force),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        detector.release_one();
        let (call, _) = tokio::time::timeout(Duration::from_millis(100), started.recv())
            .await
            .expect("replacement detection did not start")
            .expect("replacement detection started");
        assert_eq!(call, 1);
        detector.release_one();
        assert!(retry.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn cancellation_scope_and_proxy_configuration_failures_are_not_persisted_as_source_failures(
    ) {
        for error in [
            AppError::MutationCancelled,
            AppError::InvalidProxySettings {
                code: "configurationUnavailable".into(),
            },
            AppError::WellKnownScopeNotFound {
                scope_path: "/team".to_string(),
                root_url: "https://example.com".to_string(),
            },
        ] {
            let detector = Arc::new(ScriptedDetector::failing(error));
            let coordinator = coordinator(detector, Arc::new(AtomicU64::new(1_000)));
            let result = coordinator
                .check(
                    request("acme/tools", EvidenceCheckMode::Force),
                    CancellationSignal::default(),
                )
                .await;

            assert!(matches!(
                result,
                Err(AppError::MutationCancelled
                    | AppError::WellKnownScopeNotFound { .. }
                    | AppError::InvalidProxySettings { .. })
            ));
            let state = coordinator.inner.state.lock().unwrap();
            assert!(state.attempts.is_empty());
            assert!(state.network_backoff.is_empty());
            assert!(state.provider_cooldowns.is_empty());
        }
    }

    async fn assert_pending<F>(mut future: Pin<&mut F>)
    where
        F: Future,
    {
        poll_fn(|context| match future.as_mut().poll(context) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(_) => panic!("future completed before the shared detection was released"),
        })
        .await;
    }

    struct ControlledBatchDetector {
        calls: AtomicUsize,
        cancelled: AtomicUsize,
        started: tokio::sync::mpsc::UnboundedSender<(usize, BTreeSet<String>)>,
        release: Arc<tokio::sync::Semaphore>,
        failed_calls: BTreeSet<usize>,
        catalog: BTreeSet<String>,
    }

    impl ControlledBatchDetector {
        fn new(
            failed_calls: BTreeSet<usize>,
        ) -> (
            Arc<Self>,
            tokio::sync::mpsc::UnboundedReceiver<(usize, BTreeSet<String>)>,
        ) {
            let (started, receiver) = tokio::sync::mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    calls: AtomicUsize::new(0),
                    cancelled: AtomicUsize::new(0),
                    started,
                    release: Arc::new(tokio::sync::Semaphore::new(0)),
                    failed_calls,
                    catalog: BTreeSet::from([
                        "skills/alpha".to_string(),
                        "skills/beta".to_string(),
                        "skills/gamma".to_string(),
                    ]),
                }),
                receiver,
            )
        }

        fn release_one(&self) {
            self.release.add_permits(1);
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn cancelled(&self) -> usize {
            self.cancelled.load(Ordering::SeqCst)
        }
    }

    impl SourceEvidenceDetector for ControlledBatchDetector {
        fn detect<'a>(
            &'a self,
            request: EvidenceDetectionRequest,
            _previous: Option<RemoteEvidenceEntry>,
            cancellation: CancellationSignal,
        ) -> EvidenceFuture<'a> {
            Box::pin(async move {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                let paths: BTreeSet<String> = request
                    .requested_skill_paths
                    .into_iter()
                    .map(|member| member.path)
                    .collect();
                self.started
                    .send((call, paths.clone()))
                    .expect("controlled detector receiver");
                let permit = tokio::select! {
                    permit = self.release.acquire() => {
                        permit.expect("controlled detector release")
                    }
                    () = cancellation.cancelled() => {
                        self.cancelled.fetch_add(1, Ordering::SeqCst);
                        let permit = self.release.acquire().await
                            .expect("controlled cancellation release");
                        permit.forget();
                        return Err(crate::error::AppError::MutationCancelled);
                    }
                };
                permit.forget();
                if self.failed_calls.contains(&call) {
                    return Ok(EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure {
                        reason: EvidenceFailureReason::SourceUnavailable,
                        message: "controlled failure".to_string(),
                        retry_at_epoch_ms: None,
                        provider_cooldown: false,
                    }));
                }
                Ok(EvidenceDetectionOutcome::Modified(
                    RemoteEvidenceObservation {
                        location_catalog: None,
                        snapshot_id: RemoteSnapshotId::new(
                            NormalizedRef::Named("main".to_string()),
                            "refs/heads/main",
                            "revision-1",
                        ),
                        provider_validation: None,
                        catalog_complete: true,
                        member_failures: BTreeMap::new(),
                        complete_skill_path_catalog: self.catalog.clone(),
                        skill_revisions: paths
                            .into_iter()
                            .map(|path| {
                                (
                                    path.clone(),
                                    SkillRevision::GitTreeOid(format!("tree-{path}")),
                                )
                            })
                            .collect(),
                    },
                ))
            })
        }
    }

    async fn wait_for_batch_state(
        coordinator: &SourceEvidenceCoordinator,
        predicate: impl Fn(&InFlightDetection) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let matches = coordinator
                    .inner
                    .state
                    .lock()
                    .unwrap()
                    .in_flight
                    .values()
                    .next()
                    .is_some_and(&predicate);
                if matches {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("batch state transition");
    }

    #[tokio::test]
    async fn collecting_batch_merges_paths_before_a_detector_permit_is_available() {
        let (detector, mut started) = ControlledBatchDetector::new(BTreeSet::new());
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));
        let held_permits = coordinator
            .inner
            .detector_permits
            .clone()
            .acquire_many_owned(DETECTOR_CONCURRENCY_LIMIT as u32)
            .await
            .unwrap();
        let alpha = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/alpha"),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        wait_for_batch_state(&coordinator, |batch| {
            batch
                .collecting_skill_paths
                .contains(&EvidenceMember::protocol("skills/alpha".into()))
        })
        .await;
        let beta = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/beta"),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        wait_for_batch_state(&coordinator, |batch| {
            batch
                .collecting_skill_paths
                .iter()
                .map(|member| member.path.clone())
                .collect::<BTreeSet<_>>()
                == BTreeSet::from(["skills/alpha".to_string(), "skills/beta".to_string()])
        })
        .await;
        drop(held_permits);
        let (_, paths) = started.recv().await.expect("sealed batch");
        assert_eq!(
            paths,
            BTreeSet::from(["skills/alpha".to_string(), "skills/beta".to_string(),])
        );
        detector.release_one();

        alpha.await.unwrap().unwrap();
        beta.await.unwrap().unwrap();
        assert_eq!(detector.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn consecutive_running_tail_windows_are_promoted_without_losing_coverage() {
        let (detector, mut started) = ControlledBatchDetector::new(BTreeSet::new());
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));
        let alpha = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/alpha"),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        let (call, paths) = started.recv().await.expect("first batch");
        assert_eq!(call, 0);
        assert_eq!(paths, BTreeSet::from(["skills/alpha".to_string()]));
        let beta = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/beta"),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        wait_for_batch_state(&coordinator, |batch| {
            batch
                .pending_skill_paths
                .contains(&EvidenceMember::protocol("skills/beta".into()))
        })
        .await;
        detector.release_one();
        let (call, paths) = started.recv().await.expect("second batch");
        assert_eq!(call, 1);
        assert_eq!(paths, BTreeSet::from(["skills/beta".to_string()]));
        let gamma = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/gamma"),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        wait_for_batch_state(&coordinator, |batch| {
            batch
                .pending_skill_paths
                .contains(&EvidenceMember::protocol("skills/gamma".into()))
        })
        .await;
        detector.release_one();
        let (call, paths) = started.recv().await.expect("third batch");
        assert_eq!(call, 2);
        assert_eq!(paths, BTreeSet::from(["skills/gamma".to_string()]));
        detector.release_one();

        let alpha = alpha.await.unwrap().unwrap().evidence.unwrap();
        let beta = beta.await.unwrap().unwrap().evidence.unwrap();
        let gamma = gamma.await.unwrap().unwrap().evidence.unwrap();
        assert!(alpha.skill_revisions.contains_key("skills/alpha"));
        assert!(beta.skill_revisions.contains_key("skills/beta"));
        assert!(gamma.skill_revisions.contains_key("skills/gamma"));
        assert_eq!(detector.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn catalog_presence_without_revision_keeps_the_waiter_pending() {
        let detector = Arc::new(ScriptedDetector::new([
            modified("revision-1", []),
            modified(
                "revision-1",
                [("skills/beta", SkillRevision::GitTreeOid("tree-beta".into()))],
            ),
        ]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));

        let result = coordinator
            .check(
                request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/beta"),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert!(result
            .evidence
            .unwrap()
            .skill_revisions
            .contains_key("skills/beta"));
        assert_eq!(detector.calls(), 2);
    }

    #[tokio::test]
    async fn a_member_failure_is_a_terminal_observation_not_an_unfinished_request() {
        let EvidenceDetectionOutcome::Modified(mut observation) = modified("revision-1", []) else {
            unreachable!()
        };
        observation.member_failures.insert(
            "skills/beta".to_string(),
            crate::error::SourceAcquisitionFailureReason::InvalidContent,
        );
        let detector = Arc::new(ScriptedDetector::new([
            EvidenceDetectionOutcome::Modified(observation),
            EvidenceDetectionOutcome::Failed(EvidenceDetectionFailure::network(
                "unexpected extra request",
            )),
        ]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        let result = coordinator
            .check(
                request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/beta"),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(detector.calls(), 1);
        assert_eq!(
            result.evidence.unwrap().member_failures["skills/beta"],
            crate::error::SourceAcquisitionFailureReason::InvalidContent
        );
    }

    #[test]
    fn incomplete_catalog_does_not_prove_a_member_was_deleted() {
        let EvidenceDetectionOutcome::Modified(observation) = modified("revision-1", []) else {
            unreachable!()
        };
        let evidence = RemoteEvidenceEntry {
            location_catalog: None,
            checked_at_epoch_ms: 1,
            expires_at_epoch_ms: 100,
            snapshot_id: observation.snapshot_id,
            provider_validation: None,
            complete_skill_path_catalog: BTreeSet::new(),
            catalog_complete: false,
            member_failures: BTreeMap::new(),
            skill_revisions: BTreeMap::new(),
        };
        assert!(!evidence_covers_path(
            &evidence,
            &EvidenceMember::protocol("skills/unknown".into())
        ));
    }

    #[tokio::test]
    async fn path_absent_from_a_complete_catalog_completes_without_revision() {
        let detector = Arc::new(ScriptedDetector::new([EvidenceDetectionOutcome::Modified(
            RemoteEvidenceObservation {
                location_catalog: None,
                snapshot_id: RemoteSnapshotId::new(
                    NormalizedRef::Named("main".to_string()),
                    "refs/heads/main",
                    "revision-1",
                ),
                provider_validation: None,
                catalog_complete: true,
                member_failures: BTreeMap::new(),
                complete_skill_path_catalog: BTreeSet::from(["skills/alpha".to_string()]),
                skill_revisions: BTreeMap::new(),
            },
        )]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));

        let result = coordinator
            .check(
                request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/missing"),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert!(!result
            .evidence
            .unwrap()
            .complete_skill_path_catalog
            .contains("skills/missing"));
        assert_eq!(detector.calls(), 1);
    }

    #[tokio::test]
    async fn failed_batch_discards_pending_paths_that_already_received_the_failure() {
        let (detector, mut started) = ControlledBatchDetector::new(BTreeSet::from([0]));
        let coordinator = Arc::new(coordinator(
            detector.clone(),
            Arc::new(AtomicU64::new(1_000)),
        ));
        let alpha = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/alpha"),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        let (_, paths) = started.recv().await.expect("failed batch");
        assert_eq!(paths, BTreeSet::from(["skills/alpha".to_string()]));
        let beta = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/beta"),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        wait_for_batch_state(&coordinator, |batch| {
            batch
                .pending_skill_paths
                .contains(&EvidenceMember::protocol("skills/beta".into()))
        })
        .await;
        detector.release_one();
        assert!(alpha
            .await
            .unwrap()
            .unwrap()
            .last_attempt
            .unwrap()
            .failure
            .is_some());
        assert!(beta
            .await
            .unwrap()
            .unwrap()
            .last_attempt
            .unwrap()
            .failure
            .is_some());

        let gamma = {
            let coordinator = coordinator.clone();
            tokio::spawn(async move {
                coordinator
                    .check(
                        request_for_path("acme/tools", EvidenceCheckMode::Force, "skills/gamma"),
                        CancellationSignal::default(),
                    )
                    .await
            })
        };
        let (call, paths) = started.recv().await.expect("next batch");
        assert_eq!(call, 1);
        assert_eq!(paths, BTreeSet::from(["skills/gamma".to_string()]));
        detector.release_one();
        gamma.await.unwrap().unwrap();
        assert_eq!(detector.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn acquisition_refreshes_evidence_without_running_detector() {
        let detector = Arc::new(ScriptedDetector::new([]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        let identity = SourceIdentity::from_parsed(
            &parse_source("https://github.com/acme/tools#main").unwrap(),
        )
        .unwrap();
        coordinator
            .record_acquisition(
                coordinator.begin_acquisition().unwrap(),
                RemoteEvidenceKey::from_identity(&identity),
                EnvironmentKey::Native,
                RemoteSnapshotId::new(
                    NormalizedRef::Named("main".to_string()),
                    "main",
                    "revision-1",
                ),
                BTreeMap::from([(
                    "skills/alpha".to_string(),
                    SkillRevision::GitTreeOid("hash-a".into()),
                )]),
            )
            .unwrap();

        let result = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap();

        assert_eq!(result.freshness, EvidenceFreshness::Cached);
        assert_eq!(detector.calls(), 0);
    }

    #[tokio::test]
    async fn acquisition_merges_sparse_revisions_only_for_the_same_snapshot() {
        let detector = Arc::new(ScriptedDetector::new([]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        let identity = SourceIdentity::from_parsed(
            &parse_source("https://github.com/acme/tools#main").unwrap(),
        )
        .unwrap();
        let evidence_key = RemoteEvidenceKey::from_identity(&identity);
        let acquisition_key = EnvironmentKey::Native;
        let snapshot = |commit_revision: &str| {
            RemoteSnapshotId::new(
                NormalizedRef::Named("main".to_string()),
                "main",
                commit_revision,
            )
        };

        coordinator
            .record_acquisition(
                coordinator.begin_acquisition().unwrap(),
                evidence_key.clone(),
                acquisition_key.clone(),
                snapshot("revision-1"),
                BTreeMap::from([(
                    "skills/alpha".to_string(),
                    SkillRevision::GitTreeOid("hash-a".into()),
                )]),
            )
            .unwrap();
        coordinator
            .record_acquisition(
                coordinator.begin_acquisition().unwrap(),
                evidence_key.clone(),
                acquisition_key.clone(),
                snapshot("revision-1"),
                BTreeMap::from([(
                    "skills/beta".to_string(),
                    SkillRevision::GitTreeOid("hash-b".into()),
                )]),
            )
            .unwrap();
        let merged = coordinator
            .check(
                request("acme/tools", EvidenceCheckMode::Automatic),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .unwrap();
        assert_eq!(merged.skill_revisions.len(), 2);

        coordinator
            .record_acquisition(
                coordinator.begin_acquisition().unwrap(),
                evidence_key,
                acquisition_key,
                snapshot("revision-2"),
                BTreeMap::from([(
                    "skills/beta".to_string(),
                    SkillRevision::GitTreeOid("hash-b2".into()),
                )]),
            )
            .unwrap();
        let pruned = coordinator
            .check(
                request_for_path("acme/tools", EvidenceCheckMode::Automatic, "skills/beta"),
                CancellationSignal::default(),
            )
            .await
            .unwrap()
            .evidence
            .unwrap();
        assert_eq!(
            pruned.skill_revisions,
            BTreeMap::from([(
                "skills/beta".to_string(),
                SkillRevision::GitTreeOid("hash-b2".into()),
            )])
        );
        assert_eq!(detector.calls(), 0);
    }

    #[tokio::test]
    async fn both_content_request_orders_share_one_source_member() {
        use ContentAlgorithm::*;
        for (first, second) in [(LegacyV1EnUs, PortableV2), (PortableV2, LegacyV1EnUs)] {
            let algorithms = [first, second];
            let detector = Arc::new(ScriptedDetector::new(algorithms.iter().enumerate().map(
                |(index, algorithm)| {
                    modified(
                        "revision-1",
                        [(
                            "skills/alpha",
                            SkillRevision::Content(ContentRevision {
                                source_name: "alpha".into(),
                                hashes: BTreeMap::from([(*algorithm, format!("{index:064x}"))]),
                            }),
                        )],
                    )
                },
            )));
            let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1000)));
            for index in [0, 1, 1, 0] {
                let mut check = request("acme/tools", EvidenceCheckMode::Automatic);
                check.key = check.key.for_content();
                check.requested_skill_paths = BTreeSet::from([EvidenceMember {
                    path: "skills/alpha".into(),
                    content: Some(("alpha".into(), algorithms[index])),
                }]);
                let result = coordinator
                    .check(check, CancellationSignal::default())
                    .await
                    .unwrap();
                assert_eq!(
                    result.evidence.unwrap().skill_revisions["skills/alpha"]
                        .content_hash("alpha", algorithms[index]),
                    Some(format!("{index:064x}").as_str())
                );
            }
            assert_eq!(detector.calls(), 2);
        }
    }

    #[tokio::test]
    async fn v2_cache_migration_retains_tree_evidence_and_cooldown_and_drops_untagged_content() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("checks.json");
        let now = Arc::new(AtomicU64::new(1000));
        let first = persistent_coordinator(Arc::new(ScriptedDetector::new([])), now.clone(), &path);
        let check = request("acme/tools", EvidenceCheckMode::Force);
        first
            .check(check.clone(), CancellationSignal::default())
            .await
            .unwrap();
        first.record_provider_cooldown(&EnvironmentRef::Native, check.throttle_key.clone(), 12345);
        drop(first);
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved["schemaVersion"] = 2.into();
        let mut old = saved["evidence"][0].clone();
        old["key"]["provider"] = "git".into();
        old["key"]["contentEnvironment"] = serde_json::json!({"kind":"native"});
        old["value"]["skillRevisions"]["skills/alpha"] =
            serde_json::json!({"kind":"cliContentHash","value":"old"});
        saved["evidence"].as_array_mut().unwrap().push(old);
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        now.store(2000, Ordering::SeqCst);
        let second = persistent_coordinator(Arc::new(ScriptedDetector::new([])), now, &path);
        assert_eq!(
            second.provider_cooldown_deadline(&EnvironmentRef::Native, &check.throttle_key),
            Some(12345)
        );
        let result = second
            .check(check, CancellationSignal::default())
            .await
            .unwrap();
        assert_eq!(result.evidence.unwrap().checked_at_epoch_ms, 1000);
        let migrated: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(migrated["schemaVersion"], 4);
        assert_eq!(migrated["evidence"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn v3_cache_keeps_original_content_and_existing_cooldown() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("checks.json");
        let clock = Arc::new(AtomicU64::new(1000));
        let mut check = request("acme/tools", EvidenceCheckMode::Automatic);
        check.key = check.key.for_content();
        check.requested_skill_paths = BTreeSet::from([EvidenceMember {
            path: "skills/alpha".into(),
            content: Some(("alpha".into(), ContentAlgorithm::PortableV2)),
        }]);
        let detector = Arc::new(ScriptedDetector::new([modified(
            "revision-1",
            [(
                "skills/alpha",
                SkillRevision::original_content("alpha", "legacy", "portable"),
            )],
        )]));
        let first = persistent_coordinator(detector, clock.clone(), &path);
        first
            .check(check.clone(), CancellationSignal::default())
            .await
            .unwrap();
        first.record_provider_cooldown(&EnvironmentRef::Native, check.throttle_key.clone(), 12345);
        drop(first);
        let mut saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved["schemaVersion"] = 3.into();
        saved["evidence"][0]["value"]["skillRevisions"]["skills/alpha"]["value"] = serde_json::json!([
            {"projection":{"sourceName":"alpha","renameV1":null}, "hashes":{"legacyV1EnUs":"legacy","portableV2":"portable"}},
            {"projection":{"sourceName":"alpha","renameV1":"unused-alias"}, "hashes":{"portableV2":"renamed"}}
        ]);
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let detector = Arc::new(ScriptedDetector::new([]));
        let second = persistent_coordinator(detector.clone(), clock, &path);
        let result = second
            .check(check.clone(), CancellationSignal::default())
            .await
            .unwrap();
        assert_eq!(
            result.evidence.unwrap().skill_revisions["skills/alpha"],
            SkillRevision::original_content("alpha", "legacy", "portable")
        );
        assert_eq!(
            second.provider_cooldown_deadline(&EnvironmentRef::Native, &check.throttle_key),
            Some(12345)
        );
        assert_eq!(detector.calls(), 0);
    }

    #[tokio::test]
    async fn cli_content_evidence_is_not_reused_across_environments() {
        let detector = Arc::new(ScriptedDetector::new([
            modified(
                "revision-1",
                [(
                    "skills/alpha",
                    SkillRevision::original_content("alpha", "native-hash", "portable"),
                )],
            ),
            modified(
                "revision-1",
                [(
                    "skills/alpha",
                    SkillRevision::original_content("alpha", "wsl-hash", "portable"),
                )],
            ),
        ]));
        let coordinator = coordinator(detector.clone(), Arc::new(AtomicU64::new(1_000)));
        let identity = SourceIdentity::from_parsed(
            &parse_source("https://github.com/acme/tools.git#main").unwrap(),
        )
        .unwrap();
        let request = |environment| EvidenceCheckRequest {
            environment,
            key: RemoteEvidenceKey::from_identity(&identity).for_content(),
            throttle_key: ProviderThrottleKey::from_identity(&identity),
            mode: EvidenceCheckMode::Automatic,
            requested_skill_paths: BTreeSet::from([EvidenceMember {
                path: "skills/alpha".into(),
                content: Some(("alpha".into(), ContentAlgorithm::LegacyV1EnUs)),
            }]),
            acquisition: Arc::new(identity.acquisition().clone()),
            acquisition_transport_identity: identity.acquisition_transport().clone(),
        };
        coordinator
            .check(
                request(EnvironmentRef::Native),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        let wsl = coordinator
            .check(
                request(EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                }),
                CancellationSignal::default(),
            )
            .await
            .unwrap();
        assert_eq!(detector.calls(), 2);
        assert_eq!(
            wsl.evidence.unwrap().skill_revisions["skills/alpha"],
            SkillRevision::original_content("alpha", "wsl-hash", "portable")
        );
    }

    #[test]
    fn provider_cooldown_never_shrinks_across_repositories() {
        let mut state = CoordinatorState::default();
        let environment = EnvironmentRef::Native;
        let throttle = EnvironmentThrottleKey::new(&environment, &throttle_key());
        let alpha = EnvironmentEvidenceKey::new(&environment, &key("acme/alpha"));
        let beta = EnvironmentEvidenceKey::new(&environment, &key("acme/beta"));
        record_failure(
            &mut state,
            &throttle,
            &alpha,
            1_000,
            EvidenceDetectionFailure {
                reason: EvidenceFailureReason::RateLimited,
                message: "long cooldown".to_string(),
                retry_at_epoch_ms: Some(5_000),
                provider_cooldown: true,
            },
        );
        record_failure(
            &mut state,
            &throttle,
            &beta,
            1_100,
            EvidenceDetectionFailure {
                reason: EvidenceFailureReason::RateLimited,
                message: "short cooldown".to_string(),
                retry_at_epoch_ms: Some(3_000),
                provider_cooldown: true,
            },
        );

        assert_eq!(state.provider_cooldowns.get(&throttle), Some(&5_000));
    }
}
