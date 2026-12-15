//! 远端版本缓存的磁盘格式、历史版本转换和完整性检查。
use super::*;

const PERSISTED_STATE_SCHEMA_VERSION: u32 = 4;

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
pub(super) struct PersistedCoordinatorState {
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
    pub(super) fn from_coordinator(state: &CoordinatorState, updated_at_epoch_ms: u64) -> Self {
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

    pub(super) fn into_coordinator(self) -> Result<CoordinatorState, AppError> {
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

pub(super) fn invalid_persisted_state(message: &str) -> AppError {
    AppError::Json {
        message: format!("invalid update-check state: {message}"),
    }
}
