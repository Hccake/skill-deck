use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use specta::Type;
use tokio::sync::watch;
use uuid::Uuid;

use crate::application::agent_intent::AgentWriteIntent;
use crate::application::mutation::plan::RuntimeRevisions;
use crate::core::mutation::CancellationSignal;
use crate::core::skill_payload::{SkillPayload, SkillPayloadManifest};
use crate::environment::planning::{ResolvedTargetFact, TargetEntryKind};
use crate::environment::runtime::{ExecutionBackend, PhysicalParentIdentity};
use crate::environment::types::{
    normalized_wsl_distro_name, same_environment_identity, EnvironmentKey, EnvironmentRef,
    SkillLocation, SkillLocationRef,
};
use crate::error::AppError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoverySourceLocation {
    Native {
        root: PathBuf,
        ref_revision: Option<String>,
    },
    WslNative {
        distro_name: String,
        linux_root: String,
        ref_revision: Option<String>,
    },
}

impl DiscoverySourceLocation {
    pub(crate) fn ref_revision(&self) -> Option<&str> {
        match self {
            Self::Native { ref_revision, .. } | Self::WslNative { ref_revision, .. } => {
                ref_revision.as_deref()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverySourceDescriptor {
    pub source: String,
    pub source_type: String,
    pub source_url: Option<String>,
    pub ref_name: Option<String>,
    pub ref_kind: Option<crate::models::GitRefKind>,
    pub redirected_download_host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverySkillSnapshot {
    pub skill_name: String,
    pub install_dir_name: String,
    pub relative_path: String,
    pub plugin_name: Option<String>,
    pub source_metadata_fingerprint: String,
}

#[derive(Clone)]
pub struct RetainedDiscoverySource {
    pub(crate) incomplete_submodules: environment_engine::git_source::IncompleteSubmodules,
    location_catalog: Option<crate::core::update_locations::UpdateLocationCatalog>,
    location: DiscoverySourceLocation,
    descriptor: DiscoverySourceDescriptor,
    skills: BTreeMap<String, DiscoverySkillSnapshot>,
    well_known_metadata:
        HashMap<String, crate::application::wellknown_access::WellKnownTrustMetadata>,
    member_failures: BTreeMap<String, crate::error::SourceAcquisitionFailureReason>,
    redirected_download_hosts: Vec<String>,
    _owner: Arc<dyn Send + Sync>,
    managed_bytes: u64,
    cleanup: Option<Arc<dyn RetainedSourceCleanup>>,
    available: bool,
}

pub trait RetainedSourceCleanup: Send + Sync {
    fn remove(&self) -> PayloadStorageFuture<'_, Result<(), AppError>>;
}

impl RetainedDiscoverySource {
    pub(crate) fn location_catalog(
        &self,
    ) -> Option<&crate::core::update_locations::UpdateLocationCatalog> {
        self.location_catalog.as_ref()
    }
    pub fn new(
        location: DiscoverySourceLocation,
        descriptor: DiscoverySourceDescriptor,
        skills: BTreeMap<String, DiscoverySkillSnapshot>,
        owner: impl Send + Sync + 'static,
    ) -> Self {
        Self {
            location,
            descriptor,
            skills,
            incomplete_submodules: Default::default(),
            location_catalog: None,
            well_known_metadata: HashMap::new(),
            member_failures: BTreeMap::new(),
            redirected_download_hosts: Vec::new(),
            _owner: Arc::new(owner),
            managed_bytes: 0,
            cleanup: None,
            available: true,
        }
    }

    pub(crate) fn with_managed_storage(
        mut self,
        bytes: u64,
        cleanup: Arc<dyn RetainedSourceCleanup>,
    ) -> Self {
        self.managed_bytes = bytes;
        self.cleanup = Some(cleanup);
        self
    }

    pub(crate) fn with_well_known_metadata(
        mut self,
        metadata: HashMap<String, crate::application::wellknown_access::WellKnownTrustMetadata>,
    ) -> Self {
        self.well_known_metadata = metadata;
        self
    }

    pub(crate) fn well_known_metadata(
        &self,
        skill_name: &str,
    ) -> Option<&crate::application::wellknown_access::WellKnownTrustMetadata> {
        self.well_known_metadata.get(skill_name)
    }

    pub(crate) fn with_source_outcomes(
        mut self,
        failures: BTreeMap<String, crate::error::SourceAcquisitionFailureReason>,
        hosts: Vec<String>,
    ) -> Self {
        self.member_failures = failures;
        self.redirected_download_hosts = hosts;
        self
    }

    pub(crate) fn member_failure(
        &self,
        name: &str,
    ) -> Option<crate::error::SourceAcquisitionFailureReason> {
        self.member_failures.get(name).copied()
    }

    pub(crate) fn download_hosts(&self) -> Vec<String> {
        self.redirected_download_hosts
            .iter()
            .cloned()
            .chain(self.descriptor.redirected_download_host.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn location(&self) -> &DiscoverySourceLocation {
        &self.location
    }

    pub fn descriptor(&self) -> &DiscoverySourceDescriptor {
        &self.descriptor
    }

    pub fn skill(&self, relative_path: &str) -> Option<&DiscoverySkillSnapshot> {
        self.skills.get(relative_path)
    }

    pub fn skills(&self) -> impl Iterator<Item = &DiscoverySkillSnapshot> {
        self.skills.values()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverySessionHandle {
    pub session_id: String,
    pub environment: EnvironmentRef,
    pub source_fingerprint: String,
    pub expires_at_epoch_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AcquiredPayloadHandle {
    pub session_id: String,
    pub skill_path: String,
    pub environment: EnvironmentRef,
    pub payload_id: String,
    pub manifest_hash: String,
    pub source_fingerprint: String,
    pub expires_at_epoch_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopySourceSnapshot {
    pub source_context: SkillLocationRef,
    pub skill_name: String,
    pub revisions: RuntimeRevisions,
    pub lock_version: u64,
    pub lock_key: String,
    pub lock_entry: Option<Value>,
    pub project_identity: ResolvedTargetFact,
    /// 本次复制选定的实际直接安装目录。
    pub standard_identity: ResolvedTargetFact,
    pub agent_intents: Vec<AgentWriteIntent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadPlanningMetadata {
    pub skill_name: String,
    pub install_dir_name: String,
    pub source: String,
    pub source_type: String,
    pub source_url: Option<String>,
    pub ref_name: Option<String>,
    pub ref_kind: Option<crate::models::GitRefKind>,
    pub skill_path: String,
    pub plugin_name: Option<String>,
    pub computed_hash: String,
    pub portable_hash: String,
    /// Provider 可比较的上游版本，例如 Git tree object ID。
    pub upstream_revision: Option<String>,
    pub well_known: Option<WellKnownPlanningMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WellKnownPlanningMetadata {
    pub artifact_url: String,
    pub digest: String,
}

impl PayloadPlanningMetadata {
    #[cfg(test)]
    fn legacy_incomplete(skill_path: &str) -> Self {
        let name = skill_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(skill_path)
            .to_string();
        Self {
            skill_name: name.clone(),
            install_dir_name: name,
            source: String::new(),
            source_type: String::new(),
            source_url: None,
            ref_name: None,
            ref_kind: None,
            skill_path: skill_path.to_string(),
            plugin_name: None,
            computed_hash: String::new(),
            portable_hash: String::new(),
            upstream_revision: None,
            well_known: None,
        }
    }

    pub fn project_hash(&self) -> Result<&str, AppError> {
        if self.portable_hash.is_empty() {
            return Err(AppError::Validation {
                field: Some("computedHash".into()),
                message: "missing current project content hash".into(),
            });
        }
        Ok(&self.portable_hash)
    }

    pub fn global_skill_folder_hash(&self) -> String {
        match self.source_type.as_str() {
            "well-known" | "github" => self.upstream_revision.clone().unwrap_or_default(),
            _ => self.portable_hash.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), AppError> {
        if self.skill_name.trim().is_empty()
            || self.install_dir_name.trim().is_empty()
            || self.source.trim().is_empty()
            || self.source_type.trim().is_empty()
            || self.skill_path.trim().is_empty()
            || self.computed_hash.trim().is_empty()
        {
            return Err(AppError::Validation {
                field: Some("payloadPlanningMetadata".to_string()),
                message: "payload planning metadata is incomplete".to_string(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PayloadSessionLimits {
    pub ttl_ms: u64,
    pub max_sessions: usize,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PayloadStorageKey {
    session_id: String,
    skill_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadLocalSource {
    InProcess,
    NativeManaged {
        payload_root: PathBuf,
    },
    WslManaged {
        distro_name: String,
        worker_generation: u64,
        worker_payload_id: u64,
    },
}

impl PayloadStorageKey {
    pub fn new(session_id: impl Into<String>, skill_path: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            skill_path: skill_path.into(),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn skill_path(&self) -> &str {
        &self.skill_path
    }
}

pub type PayloadStorageFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadCleanupWarningCode {
    UnknownEntry,
    InvalidMarker,
    FutureMarkerVersion,
    BoundaryRejected,
    DeleteFailed,
    SizeUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadCleanupWarning {
    pub code: PayloadCleanupWarningCode,
    pub candidate_name: Option<String>,
    pub technical_details: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PayloadCleanupReport {
    pub removed_sessions: usize,
    pub protected_sessions: usize,
    pub external_retained_bytes: u64,
    pub capacity_blocked: bool,
    pub warnings: Vec<PayloadCleanupWarning>,
}

pub trait PayloadSessionMaintenance: Send + Sync {
    fn sweep_orphans<'a>(
        &'a self,
        protected_session_ids: &'a HashSet<String>,
    ) -> PayloadStorageFuture<'a, Result<PayloadCleanupReport, AppError>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendAcquiredPayload {
    pub manifest: SkillPayloadManifest,
    pub total_bytes: u64,
    pub computed_hash: String,
    pub portable_hash: String,
}

pub(crate) struct StoredPayload {
    pub manifest: SkillPayloadManifest,
    pub total_bytes: u64,
    pub planning_metadata: PayloadPlanningMetadata,
}

pub trait PayloadSessionStorage: Send + Sync {
    fn read_source_update_candidates<'a>(
        &'a self,
        _cancellation: CancellationSignal,
    ) -> PayloadStorageFuture<'a, Result<crate::core::update_locations::CandidateDocuments, AppError>>
    {
        Box::pin(async { Err(AppError::StalePayload) })
    }

    fn read_source_skill_md<'a>(
        &'a self,
        _source_root: &'a str,
        _cancellation: CancellationSignal,
    ) -> PayloadStorageFuture<'a, Result<Vec<u8>, AppError>> {
        Box::pin(async { Err(AppError::StalePayload) })
    }
    fn local_source(&self, _key: &PayloadStorageKey) -> Result<PayloadLocalSource, AppError> {
        Ok(PayloadLocalSource::InProcess)
    }

    fn store<'a>(
        &'a self,
        key: &'a PayloadStorageKey,
        payload: SkillPayload,
    ) -> PayloadStorageFuture<'a, Result<u64, AppError>>;

    fn acquire_from_source_path<'a>(
        &'a self,
        _key: &'a PayloadStorageKey,
        _source_root: &'a str,
        _cancellation: Option<CancellationSignal>,
    ) -> PayloadStorageFuture<'a, Result<BackendAcquiredPayload, AppError>> {
        Box::pin(async {
            Err(AppError::CapabilityUnavailable {
                capability: "backendPayloadAcquisition".to_string(),
                path: None,
            })
        })
    }

    fn acquire_from_path<'a>(
        &'a self,
        _key: &'a PayloadStorageKey,
        _source_root: &'a str,
        _cancellation: Option<CancellationSignal>,
    ) -> PayloadStorageFuture<'a, Result<BackendAcquiredPayload, AppError>> {
        Box::pin(async {
            Err(AppError::CapabilityUnavailable {
                capability: "backendPathPayloadAcquisition".to_string(),
                path: None,
            })
        })
    }

    fn source_metadata_fingerprint<'a>(
        &'a self,
        _source_root: &'a str,
    ) -> PayloadStorageFuture<'a, Result<String, AppError>> {
        Box::pin(async {
            Err(AppError::CapabilityUnavailable {
                capability: "backendSourceMetadataFingerprint".to_string(),
                path: None,
            })
        })
    }

    fn source_upstream_revision<'a>(
        &'a self,
        _repository_root: &'a str,
        _skill_path: &'a str,
    ) -> PayloadStorageFuture<'a, Result<Option<String>, AppError>> {
        Box::pin(async { Ok(None) })
    }

    fn verify<'a>(
        &'a self,
        key: &'a PayloadStorageKey,
    ) -> PayloadStorageFuture<'a, Result<Option<SkillPayloadManifest>, AppError>>;

    fn read_blob<'a>(
        &'a self,
        key: &'a PayloadStorageKey,
        blob_id: &'a str,
    ) -> PayloadStorageFuture<'a, Result<Option<Vec<u8>>, AppError>>;

    fn remove<'a>(
        &'a self,
        key: &'a PayloadStorageKey,
    ) -> PayloadStorageFuture<'a, Result<(), AppError>>;

    fn remove_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> PayloadStorageFuture<'a, Result<(), AppError>>;
}

#[cfg(test)]
#[derive(Default)]
pub struct InMemoryPayloadSessionStorage {
    payloads: Mutex<HashMap<PayloadStorageKey, Arc<SkillPayload>>>,
}

#[cfg(test)]
impl PayloadSessionStorage for InMemoryPayloadSessionStorage {
    fn store<'a>(
        &'a self,
        key: &'a PayloadStorageKey,
        payload: SkillPayload,
    ) -> PayloadStorageFuture<'a, Result<u64, AppError>> {
        Box::pin(async move {
            let bytes = payload.blobs.values().map(|blob| blob.len() as u64).sum();
            lock(&self.payloads)?.insert(key.clone(), Arc::new(payload));
            Ok(bytes)
        })
    }

    fn verify<'a>(
        &'a self,
        key: &'a PayloadStorageKey,
    ) -> PayloadStorageFuture<'a, Result<Option<SkillPayloadManifest>, AppError>> {
        Box::pin(async move {
            let payload = lock(&self.payloads)?.get(key).cloned();
            match payload {
                Some(payload) => {
                    crate::core::skill_payload::verify_skill_payload_integrity(&payload)?;
                    Ok(Some(payload.manifest()))
                }
                None => Ok(None),
            }
        })
    }

    fn read_blob<'a>(
        &'a self,
        key: &'a PayloadStorageKey,
        blob_id: &'a str,
    ) -> PayloadStorageFuture<'a, Result<Option<Vec<u8>>, AppError>> {
        Box::pin(async move {
            Ok(lock(&self.payloads)?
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
            lock(&self.payloads)?.remove(key);
            Ok(())
        })
    }

    fn remove_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> PayloadStorageFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            lock(&self.payloads)?.retain(|key, _| key.session_id != session_id);
            Ok(())
        })
    }
}

#[derive(Clone)]
pub struct PayloadSessionManager {
    inner: Arc<PayloadSessionManagerInner>,
}

struct PayloadSessionManagerInner {
    limits: PayloadSessionLimits,
    default_storage: Arc<dyn PayloadSessionStorage>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    sessions: Mutex<HashMap<String, SessionRecord>>,
    maintenance: Mutex<HashMap<EnvironmentKey, PayloadMaintenanceState>>,
}

#[derive(Debug, Clone, Copy, Default)]
struct PayloadMaintenanceState {
    external_retained_bytes: u64,
    capacity_blocked: bool,
    gate: PayloadMaintenanceGate,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PayloadMaintenanceGate {
    #[default]
    Ready,
    Pending,
    Failed,
}

#[derive(Clone)]
struct SessionRecord {
    environment: EnvironmentRef,
    environment_key: EnvironmentKey,
    invalidated: bool,
    source_fingerprint: String,
    expires_at_epoch_ms: u64,
    created_at_epoch_ms: u64,
    total_bytes: u64,
    pin_count: usize,
    busy_count: usize,
    pending_payloads:
        HashMap<String, watch::Receiver<Option<Result<AcquiredPayloadHandle, AppError>>>>,
    payloads: HashMap<String, PayloadRecord>,
    copy_source_snapshots: HashMap<String, CopySourceSnapshot>,
    storage: Arc<dyn PayloadSessionStorage>,
    retained_source: Option<RetainedDiscoverySource>,
    source_bytes: u64,
    source_optional: bool,
    // 来源目录可以早于预览释放，提交必须和本次取得的内容一起保留。
    git_commit: Option<String>,
}

impl SessionRecord {
    async fn remove_storage(&mut self, session_id: &str) -> Result<(), AppError> {
        self.invalidated = true;
        if let Some(source) = &mut self.retained_source {
            source.available = false;
            if let Some(cleanup) = &source.cleanup {
                cleanup.remove().await?;
            }
        }
        self.retained_source = None;
        self.total_bytes = self.total_bytes.saturating_sub(self.source_bytes);
        self.source_bytes = 0;
        self.storage.remove_session(session_id).await
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PayloadRecord {
    payload_id: String,
    manifest_hash: String,
    planning_metadata: PayloadPlanningMetadata,
}

struct PayloadIoGuard {
    manager: Arc<PayloadSessionManagerInner>,
    session_id: String,
    skill_path: Option<String>,
}

impl Drop for PayloadIoGuard {
    fn drop(&mut self) {
        if let Ok(mut sessions) = self.manager.sessions.lock() {
            if let Some(session) = sessions.get_mut(&self.session_id) {
                if let Some(skill_path) = &self.skill_path {
                    session.pending_payloads.remove(skill_path);
                }
                session.busy_count = session.busy_count.saturating_sub(1);
            }
        }
    }
}

pub struct PinnedPayloadLease {
    manager: Weak<PayloadSessionManagerInner>,
    session_id: String,
    storage: Arc<dyn PayloadSessionStorage>,
    key: PayloadStorageKey,
    manifest: SkillPayloadManifest,
    planning_metadata: PayloadPlanningMetadata,
    pub(crate) git_commit: Option<String>,
}

impl PinnedPayloadLease {
    pub fn manifest(&self) -> &SkillPayloadManifest {
        &self.manifest
    }

    pub fn planning_metadata(&self) -> &PayloadPlanningMetadata {
        &self.planning_metadata
    }

    pub async fn load_payload(&self) -> Result<SkillPayload, AppError> {
        load_payload_from_storage(self.storage.as_ref(), &self.key, &self.manifest).await
    }

    pub fn local_source(&self) -> Result<PayloadLocalSource, AppError> {
        self.storage.local_source(&self.key)
    }
}

impl Drop for PinnedPayloadLease {
    fn drop(&mut self) {
        let Some(manager) = self.manager.upgrade() else {
            return;
        };
        if let Ok(mut sessions) = manager.sessions.lock() {
            if let Some(session) = sessions.get_mut(&self.session_id) {
                session.pin_count = session.pin_count.saturating_sub(1);
            }
        };
    }
}

impl PayloadSessionManager {
    pub fn new(
        storage: Arc<dyn PayloadSessionStorage>,
        limits: PayloadSessionLimits,
        now: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(PayloadSessionManagerInner {
                limits,
                default_storage: storage,
                now: Arc::new(now),
                sessions: Mutex::new(HashMap::new()),
                maintenance: Mutex::new(HashMap::new()),
            }),
        }
    }

    #[cfg(test)]
    pub fn in_memory(
        limits: PayloadSessionLimits,
        now: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        Self::new(
            Arc::new(InMemoryPayloadSessionStorage::default()),
            limits,
            now,
        )
    }

    pub async fn discover(
        &self,
        environment: EnvironmentRef,
        source_fingerprint: impl Into<String>,
    ) -> Result<DiscoverySessionHandle, AppError> {
        self.discover_internal(
            environment,
            source_fingerprint.into(),
            self.inner.default_storage.clone(),
            None,
        )
        .await
    }

    pub async fn discover_with_source(
        &self,
        environment: EnvironmentRef,
        source_fingerprint: impl Into<String>,
        storage: Arc<dyn PayloadSessionStorage>,
        retained_source: RetainedDiscoverySource,
    ) -> Result<DiscoverySessionHandle, AppError> {
        self.discover_internal(
            environment,
            source_fingerprint.into(),
            storage,
            Some(retained_source),
        )
        .await
    }

    pub async fn discover_with_retained_source(
        &self,
        environment: EnvironmentRef,
        source_fingerprint: impl Into<String>,
        retained_source: RetainedDiscoverySource,
    ) -> Result<DiscoverySessionHandle, AppError> {
        self.discover_internal(
            environment,
            source_fingerprint.into(),
            self.inner.default_storage.clone(),
            Some(retained_source),
        )
        .await
    }

    async fn discover_internal(
        &self,
        environment: EnvironmentRef,
        source_fingerprint: String,
        storage: Arc<dyn PayloadSessionStorage>,
        retained_source: Option<RetainedDiscoverySource>,
    ) -> Result<DiscoverySessionHandle, AppError> {
        let manager = self.clone();
        tokio::spawn(async move {
            manager
                .discover_owned(environment, source_fingerprint, storage, retained_source)
                .await
        })
        .await
        .map_err(|error| AppError::ExecutionFailed {
            message: error.to_string(),
        })?
    }

    async fn discover_owned(
        &self,
        environment: EnvironmentRef,
        source_fingerprint: String,
        storage: Arc<dyn PayloadSessionStorage>,
        retained_source: Option<RetainedDiscoverySource>,
    ) -> Result<DiscoverySessionHandle, AppError> {
        let now = (self.inner.now)();
        let session_id = Uuid::new_v4().simple().to_string();
        let expires_at_epoch_ms = now.saturating_add(self.inner.limits.ttl_ms);
        let source_bytes = retained_source
            .as_ref()
            .map_or(0, |source| source.managed_bytes);
        let record = SessionRecord {
            environment: environment.clone(),
            environment_key: EnvironmentKey::from_ref(&environment),
            invalidated: false,
            source_fingerprint: source_fingerprint.clone(),
            expires_at_epoch_ms,
            created_at_epoch_ms: now,
            total_bytes: source_bytes,
            source_bytes,
            source_optional: false,
            git_commit: retained_source
                .as_ref()
                .and_then(|source| source.location().ref_revision())
                .map(str::to_owned),
            pin_count: 0,
            busy_count: 0,
            pending_payloads: HashMap::new(),
            payloads: HashMap::new(),
            copy_source_snapshots: HashMap::new(),
            storage: storage.clone(),
            retained_source,
        };
        lock(&self.inner.sessions)?.insert(session_id.clone(), record);
        if let Err(error) = self.enforce_capacity(Some(&session_id)).await {
            let error = if source_bytes > self.inner.limits.max_bytes
                && matches!(&error, AppError::CapabilityUnavailable { capability, .. } if capability == "payloadSessionCapacity")
            {
                AppError::CapabilityUnavailable {
                    capability: "sourceSessionCapacity".into(),
                    path: None,
                }
            } else {
                error
            };
            let removed = lock(&self.inner.sessions)?.remove(&session_id);
            if let Some(mut record) = removed {
                if let Err(cleanup_error) = record.remove_storage(&session_id).await {
                    lock(&self.inner.sessions)?.insert(session_id, record);
                    return Err(cleanup_error);
                }
            }
            return Err(error);
        }

        Ok(DiscoverySessionHandle {
            session_id,
            environment,
            source_fingerprint,
            expires_at_epoch_ms,
        })
    }

    pub fn source_snapshot(
        &self,
        discovery: &DiscoverySessionHandle,
    ) -> Result<RetainedDiscoverySource, AppError> {
        let now = (self.inner.now)();
        let mut sessions = lock(&self.inner.sessions)?;
        valid_discovery_session(&mut sessions, discovery, now)?
            .retained_source
            .clone()
            .filter(|source| source.available)
            .ok_or(AppError::StalePayload)
    }

    pub async fn release_source_snapshot(
        &self,
        discovery: &DiscoverySessionHandle,
    ) -> Result<(), AppError> {
        let manager = self.clone();
        let discovery = discovery.clone();
        tokio::spawn(async move { manager.release_source_snapshot_owned(&discovery).await })
            .await
            .map_err(|error| AppError::ExecutionFailed {
                message: error.to_string(),
            })?
    }

    async fn release_source_snapshot_owned(
        &self,
        discovery: &DiscoverySessionHandle,
    ) -> Result<(), AppError> {
        let source = {
            let mut sessions = lock(&self.inner.sessions)?;
            let session = sessions
                .get_mut(&discovery.session_id)
                .ok_or(AppError::StalePayload)?;
            if session.source_fingerprint != discovery.source_fingerprint {
                return Err(AppError::StalePayload);
            }
            if session
                .retained_source
                .as_ref()
                .is_some_and(|source| Arc::strong_count(&source._owner) > 1)
            {
                return Err(AppError::StalePayload);
            }
            session.busy_count += 1;
            session.retained_source.take()
        };
        let result =
            if let Some(cleanup) = source.as_ref().and_then(|source| source.cleanup.as_ref()) {
                cleanup.remove().await
            } else {
                Ok(())
            };
        let mut sessions = lock(&self.inner.sessions)?;
        let session = sessions
            .get_mut(&discovery.session_id)
            .ok_or(AppError::StalePayload)?;
        session.busy_count = session.busy_count.saturating_sub(1);
        match result {
            Ok(()) => {
                session.total_bytes = session.total_bytes.saturating_sub(session.source_bytes);
                session.source_bytes = 0;
            }
            Err(_) => {
                session.retained_source = source.map(|mut source| {
                    source.available = false;
                    source
                });
            }
        }
        result
    }

    pub(crate) async fn make_source_optional(
        &self,
        discovery: &DiscoverySessionHandle,
    ) -> Result<(), AppError> {
        {
            let mut sessions = lock(&self.inner.sessions)?;
            let session = sessions
                .get_mut(&discovery.session_id)
                .ok_or(AppError::StalePayload)?;
            if session.source_fingerprint != discovery.source_fingerprint {
                return Err(AppError::StalePayload);
            }
            session.source_optional = true;
        }
        self.enforce_capacity(Some(&discovery.session_id)).await
    }

    pub(crate) fn register_location_catalog(
        &self,
        discovery: &DiscoverySessionHandle,
        catalog: crate::core::update_locations::UpdateLocationCatalog,
    ) -> Result<(), AppError> {
        let mut sessions = lock(&self.inner.sessions)?;
        let source = valid_discovery_session(&mut sessions, discovery, (self.inner.now)())?
            .retained_source
            .as_mut()
            .ok_or(AppError::StalePayload)?;
        source.location_catalog = Some(catalog);
        Ok(())
    }

    pub(crate) fn register_saved_source_skill(
        &self,
        discovery: &DiscoverySessionHandle,
        skill: DiscoverySkillSnapshot,
    ) -> Result<(), AppError> {
        let mut sessions = lock(&self.inner.sessions)?;
        let source = valid_discovery_session(&mut sessions, discovery, (self.inner.now)())?
            .retained_source
            .as_mut()
            .ok_or(AppError::StalePayload)?;
        source
            .skills
            .entry(skill.relative_path.clone())
            .or_insert(skill);
        Ok(())
    }

    pub fn storage_for_discovery(
        &self,
        discovery: &DiscoverySessionHandle,
    ) -> Result<Arc<dyn PayloadSessionStorage>, AppError> {
        let now = (self.inner.now)();
        let mut sessions = lock(&self.inner.sessions)?;
        Ok(valid_discovery_session(&mut sessions, discovery, now)?
            .storage
            .clone())
    }

    pub fn existing_payload_handle(
        &self,
        discovery: &DiscoverySessionHandle,
        skill_path: &str,
    ) -> Result<Option<AcquiredPayloadHandle>, AppError> {
        let now = (self.inner.now)();
        let mut sessions = lock(&self.inner.sessions)?;
        let session = valid_discovery_session(&mut sessions, discovery, now)?;
        if session.pending_payloads.contains_key(skill_path) {
            return Ok(None);
        }
        Ok(session
            .payloads
            .get(skill_path)
            .map(|payload| AcquiredPayloadHandle {
                session_id: discovery.session_id.clone(),
                skill_path: skill_path.to_string(),
                environment: discovery.environment.clone(),
                payload_id: payload.payload_id.clone(),
                manifest_hash: payload.manifest_hash.clone(),
                source_fingerprint: discovery.source_fingerprint.clone(),
                expires_at_epoch_ms: discovery.expires_at_epoch_ms,
            }))
    }

    pub fn bind_copy_source_snapshot(
        &self,
        handle: &AcquiredPayloadHandle,
        snapshot: CopySourceSnapshot,
    ) -> Result<(), AppError> {
        let now = (self.inner.now)();
        let mut sessions = lock(&self.inner.sessions)?;
        validate_payload_handle(&sessions, handle, now)?;
        let session = sessions
            .get_mut(&handle.session_id)
            .expect("validated session");
        let payload = session
            .payloads
            .get(&handle.skill_path)
            .expect("validated payload");
        validate_copy_source_snapshot_binding(handle, payload, &snapshot)?;
        match session.copy_source_snapshots.get(&handle.skill_path) {
            Some(existing) if existing == &snapshot => Ok(()),
            Some(_) => Err(AppError::StalePayload),
            None => {
                session
                    .copy_source_snapshots
                    .insert(handle.skill_path.clone(), snapshot);
                Ok(())
            }
        }
    }

    pub fn copy_source_snapshot(
        &self,
        handle: &AcquiredPayloadHandle,
    ) -> Result<CopySourceSnapshot, AppError> {
        let now = (self.inner.now)();
        let sessions = lock(&self.inner.sessions)?;
        validate_payload_handle(&sessions, handle, now)?;
        let session = sessions.get(&handle.session_id).expect("validated session");
        let payload = session
            .payloads
            .get(&handle.skill_path)
            .expect("validated payload");
        let snapshot = session
            .copy_source_snapshots
            .get(&handle.skill_path)
            .ok_or(AppError::StalePayload)?;
        validate_copy_source_snapshot_binding(handle, payload, snapshot)?;
        Ok(snapshot.clone())
    }

    pub fn protected_session_ids(
        &self,
        environment: &EnvironmentRef,
    ) -> Result<HashSet<String>, AppError> {
        Ok(lock(&self.inner.sessions)?
            .iter()
            .filter(|(_, session)| session.environment_key == EnvironmentKey::from_ref(environment))
            .map(|(session_id, _)| session_id.clone())
            .collect())
    }

    pub fn retire_wsl_sessions(&self) -> usize {
        let Ok(mut sessions) = self.inner.sessions.lock() else {
            log::error!("payload session lock poisoned while retiring WSL sessions");
            return 0;
        };
        let retired_ids = sessions
            .iter()
            .filter(|(_, session)| matches!(session.environment, EnvironmentRef::Wsl { .. }))
            .map(|(session_id, _)| session_id.clone())
            .collect::<Vec<_>>();
        let retired = retired_ids
            .iter()
            .filter_map(|session_id| sessions.remove(session_id))
            .collect::<Vec<_>>();
        let retired_count = retired.len();
        drop(sessions);
        drop(retired);
        retired_count
    }

    pub fn begin_maintenance(&self, environment: &EnvironmentRef) -> Result<(), AppError> {
        self.update_maintenance_state(environment, |state| {
            state.gate = PayloadMaintenanceGate::Pending;
        })
    }

    #[cfg(test)]
    pub fn apply_maintenance_report(
        &self,
        environment: &EnvironmentRef,
        report: &PayloadCleanupReport,
    ) -> Result<(), AppError> {
        self.record_maintenance_report(environment, report)?;
        self.complete_maintenance(environment)
    }

    pub fn record_maintenance_report(
        &self,
        environment: &EnvironmentRef,
        report: &PayloadCleanupReport,
    ) -> Result<(), AppError> {
        self.update_maintenance_state(environment, |state| {
            state.external_retained_bytes = report.external_retained_bytes;
            state.capacity_blocked = report.capacity_blocked;
        })
    }

    pub fn complete_maintenance(&self, environment: &EnvironmentRef) -> Result<(), AppError> {
        self.update_maintenance_state(environment, |state| {
            state.gate = PayloadMaintenanceGate::Ready;
        })
    }

    pub fn fail_maintenance(&self, environment: &EnvironmentRef) -> Result<(), AppError> {
        self.update_maintenance_state(environment, |state| {
            state.gate = PayloadMaintenanceGate::Failed;
        })
    }

    fn update_maintenance_state(
        &self,
        environment: &EnvironmentRef,
        update: impl FnOnce(&mut PayloadMaintenanceState),
    ) -> Result<(), AppError> {
        let mut maintenance = lock(&self.inner.maintenance)?;
        let state = maintenance
            .entry(EnvironmentKey::from_ref(environment))
            .or_default();
        update(state);
        Ok(())
    }

    #[cfg(test)]
    pub async fn acquire_payload(
        &self,
        discovery: &DiscoverySessionHandle,
        skill_path: impl Into<String>,
        payload: SkillPayload,
    ) -> Result<AcquiredPayloadHandle, AppError> {
        let skill_path = skill_path.into();
        let metadata = PayloadPlanningMetadata::legacy_incomplete(&skill_path);
        self.acquire_payload_record(discovery, skill_path, payload, metadata)
            .await
    }

    pub async fn acquire_payload_with_metadata(
        &self,
        discovery: &DiscoverySessionHandle,
        skill_path: impl Into<String>,
        payload: SkillPayload,
        planning_metadata: PayloadPlanningMetadata,
    ) -> Result<AcquiredPayloadHandle, AppError> {
        let skill_path = skill_path.into();
        planning_metadata.validate()?;
        if planning_metadata.skill_path != skill_path {
            return Err(AppError::StalePayload);
        }
        self.acquire_payload_record(discovery, skill_path, payload, planning_metadata)
            .await
    }

    async fn acquire_payload_record(
        &self,
        discovery: &DiscoverySessionHandle,
        skill_path: String,
        payload: SkillPayload,
        planning_metadata: PayloadPlanningMetadata,
    ) -> Result<AcquiredPayloadHandle, AppError> {
        let expected = PayloadRecord {
            payload_id: payload.payload_id.as_str().to_string(),
            manifest_hash: payload.payload_root_hash.clone(),
            planning_metadata: planning_metadata.clone(),
        };
        let handle = self
            .prepare_payload(discovery, skill_path, move |storage, key| async move {
                let manifest = payload.manifest();
                let total_bytes = storage.store(&key, payload).await?;
                Ok(StoredPayload {
                    manifest,
                    total_bytes,
                    planning_metadata,
                })
            })
            .await?;
        self.validate_record(&handle, &expected)?;
        Ok(handle)
    }

    fn validate_record(
        &self,
        handle: &AcquiredPayloadHandle,
        expected: &PayloadRecord,
    ) -> Result<(), AppError> {
        let sessions = lock(&self.inner.sessions)?;
        validate_payload_handle(&sessions, handle, (self.inner.now)())?;
        if sessions[&handle.session_id]
            .payloads
            .get(&handle.skill_path)
            != Some(expected)
        {
            return Err(AppError::StalePayload);
        }
        Ok(())
    }

    /// 同一发现会话中的一个 Skill 只由一个任务准备。调用方离开后，该任务继续负责 I/O 和收尾。
    pub(crate) async fn prepare_payload<F, Fut>(
        &self,
        discovery: &DiscoverySessionHandle,
        skill_path: String,
        prepare: F,
    ) -> Result<AcquiredPayloadHandle, AppError>
    where
        F: FnOnce(Arc<dyn PayloadSessionStorage>, PayloadStorageKey) -> Fut + Send + 'static,
        Fut: Future<Output = Result<StoredPayload, AppError>> + Send + 'static,
    {
        self.ensure_maintenance_ready(&discovery.environment)?;
        let (mut receiver, producer) = {
            let mut sessions = lock(&self.inner.sessions)?;
            let session = valid_discovery_session(&mut sessions, discovery, (self.inner.now)())?;
            if let Some(receiver) = session.pending_payloads.get(&skill_path) {
                (receiver.clone(), None)
            } else if let Some(record) = session.payloads.get(&skill_path) {
                return Ok(payload_handle(discovery, &skill_path, record));
            } else {
                let (sender, receiver) = watch::channel(None);
                session
                    .pending_payloads
                    .insert(skill_path.clone(), receiver.clone());
                session.busy_count += 1;
                let guard = PayloadIoGuard {
                    manager: self.inner.clone(),
                    session_id: discovery.session_id.clone(),
                    skill_path: Some(skill_path.clone()),
                };
                (
                    receiver,
                    Some((
                        sender,
                        session.storage.clone(),
                        session.retained_source.clone(),
                        guard,
                    )),
                )
            }
        };
        if let Some((sender, storage, retained_source, guard)) = producer {
            let manager = self.clone();
            let discovery = discovery.clone();
            tokio::spawn(async move {
                let _source = retained_source;
                let key = PayloadStorageKey::new(&discovery.session_id, &skill_path);
                let prepared =
                    AssertUnwindSafe(async { prepare(storage.clone(), key.clone()).await })
                        .catch_unwind()
                        .await
                        .unwrap_or_else(|_| {
                            Err(AppError::ExecutionFailed {
                                message: "payload preparation task panicked".to_string(),
                            })
                        });
                let mut reserved_bytes = 0;
                let result = match prepared {
                    Ok(prepared) => {
                        manager
                            .publish_payload(&discovery, &skill_path, prepared, &mut reserved_bytes)
                            .await
                    }
                    Err(error) => Err(error),
                };
                let result = if result.is_err() {
                    let cleanup = storage.remove(&key).await;
                    if let Ok(mut sessions) = manager.inner.sessions.lock() {
                        if let Some(session) = sessions.get_mut(&discovery.session_id) {
                            if cleanup.is_ok() {
                                session.total_bytes =
                                    session.total_bytes.saturating_sub(reserved_bytes);
                            } else {
                                // 清理失败的内容仍由该会话持有，后续容量清理会再次尝试。
                                session.invalidated = true;
                            }
                        }
                    }
                    cleanup.and(result)
                } else {
                    result
                };
                drop(guard);
                sender.send_replace(Some(result));
            });
        }
        loop {
            if let Some(result) = receiver.borrow().clone() {
                let handle = result?;
                let sessions = lock(&self.inner.sessions)?;
                validate_payload_handle(&sessions, &handle, (self.inner.now)())?;
                return Ok(handle);
            }
            receiver
                .changed()
                .await
                .map_err(|_| AppError::ExecutionFailed {
                    message: "payload preparation ended without a result".to_string(),
                })?;
        }
    }

    async fn publish_payload(
        &self,
        discovery: &DiscoverySessionHandle,
        skill_path: &str,
        prepared: StoredPayload,
        reserved_bytes: &mut u64,
    ) -> Result<AcquiredPayloadHandle, AppError> {
        crate::core::skill_payload::verify_skill_payload_manifest(&prepared.manifest)?;
        {
            let mut sessions = lock(&self.inner.sessions)?;
            let session = valid_discovery_session(&mut sessions, discovery, (self.inner.now)())?;
            session.total_bytes = session.total_bytes.saturating_add(prepared.total_bytes);
            *reserved_bytes = prepared.total_bytes;
        }
        self.enforce_capacity(Some(&discovery.session_id)).await?;
        let mut sessions = lock(&self.inner.sessions)?;
        let session = valid_discovery_session(&mut sessions, discovery, (self.inner.now)())?;
        let record = PayloadRecord {
            payload_id: prepared.manifest.payload_id().as_str().to_string(),
            manifest_hash: prepared.manifest.payload_root_hash,
            planning_metadata: prepared.planning_metadata,
        };
        let handle = payload_handle(discovery, skill_path, &record);
        session.payloads.insert(skill_path.to_string(), record);
        Ok(handle)
    }

    pub async fn pin_verified(
        &self,
        handle: &AcquiredPayloadHandle,
    ) -> Result<PinnedPayloadLease, AppError> {
        let manager = self.clone();
        let handle = handle.clone();
        tokio::spawn(async move { manager.pin_verified_owned(&handle).await })
            .await
            .map_err(|error| AppError::ExecutionFailed {
                message: format!("payload verification task failed: {error}"),
            })?
    }

    async fn pin_verified_owned(
        &self,
        handle: &AcquiredPayloadHandle,
    ) -> Result<PinnedPayloadLease, AppError> {
        self.ensure_maintenance_ready(&handle.environment)?;
        let now = (self.inner.now)();
        let key = PayloadStorageKey::new(&handle.session_id, &handle.skill_path);
        let (storage, _guard) = {
            let mut sessions = lock(&self.inner.sessions)?;
            validate_payload_handle(&sessions, handle, now)?;
            let session = sessions
                .get_mut(&handle.session_id)
                .expect("validated session");
            session.busy_count += 1;
            (
                session.storage.clone(),
                PayloadIoGuard {
                    manager: self.inner.clone(),
                    session_id: handle.session_id.clone(),
                    skill_path: None,
                },
            )
        };
        let manifest = storage.verify(&key).await?.ok_or(AppError::StalePayload)?;
        if manifest.payload_id().as_str() != handle.payload_id
            || manifest.payload_root_hash != handle.manifest_hash
        {
            return Err(AppError::StalePayload);
        }
        let (planning_metadata, git_commit) = {
            let mut sessions = lock(&self.inner.sessions)?;
            validate_payload_handle(&sessions, handle, (self.inner.now)())?;
            let session = sessions
                .get_mut(&handle.session_id)
                .expect("validated session");
            session.pin_count = session.pin_count.saturating_add(1);
            (
                session
                    .payloads
                    .get(&handle.skill_path)
                    .expect("validated payload")
                    .planning_metadata
                    .clone(),
                session.git_commit.clone(),
            )
        };

        Ok(PinnedPayloadLease {
            manager: Arc::downgrade(&self.inner),
            session_id: handle.session_id.clone(),
            storage,
            key,
            manifest,
            planning_metadata,
            git_commit,
        })
    }

    pub async fn pin_derived_payload(
        &self,
        canonical: &PinnedPayloadLease,
        derivation_id: &str,
        payload: SkillPayload,
    ) -> Result<PinnedPayloadLease, AppError> {
        if derivation_id.is_empty()
            || derivation_id.len() > 64
            || !derivation_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(AppError::StalePayload);
        }
        crate::core::skill_payload::verify_skill_payload_integrity(&payload)?;
        let owner = canonical.manager.upgrade().ok_or(AppError::StalePayload)?;
        if !Arc::ptr_eq(&owner, &self.inner) {
            return Err(AppError::StalePayload);
        }
        let now = (self.inner.now)();
        let discovery = {
            let sessions = lock(&self.inner.sessions)?;
            let session = sessions
                .get(&canonical.session_id)
                .filter(|session| session.expires_at_epoch_ms >= now && !session.invalidated)
                .ok_or_else(|| expired(&canonical.session_id))?;
            let record = session
                .payloads
                .get(canonical.key.skill_path())
                .ok_or(AppError::StalePayload)?;
            if record.payload_id != canonical.manifest.payload_id().as_str()
                || record.manifest_hash != canonical.manifest.payload_root_hash
                || record.planning_metadata != canonical.planning_metadata
            {
                return Err(AppError::StalePayload);
            }
            DiscoverySessionHandle {
                session_id: canonical.session_id.clone(),
                environment: session.environment.clone(),
                source_fingerprint: session.source_fingerprint.clone(),
                expires_at_epoch_ms: session.expires_at_epoch_ms,
            }
        };
        let mut key_hasher = Sha256::new();
        key_hasher.update(canonical.key.skill_path().as_bytes());
        key_hasher.update([0]);
        key_hasher.update(derivation_id.as_bytes());
        let storage_key = format!(
            "__skill_deck_derived__/{derivation_id}/{:x}",
            key_hasher.finalize()
        );
        let handle = self
            .acquire_payload_record(
                &discovery,
                storage_key,
                payload,
                canonical.planning_metadata.clone(),
            )
            .await?;
        self.pin_verified(&handle).await
    }

    #[cfg(test)]
    pub async fn cleanup(&self) -> Result<usize, AppError> {
        self.cleanup_internal(None).await
    }

    #[cfg(test)]
    pub async fn invalidate_environment(
        &self,
        environment: &EnvironmentRef,
    ) -> Result<usize, AppError> {
        {
            let mut sessions = lock(&self.inner.sessions)?;
            let environment_key = EnvironmentKey::from_ref(environment);
            for session in sessions.values_mut() {
                if session.environment_key == environment_key {
                    session.invalidated = true;
                }
            }
        }
        self.cleanup_internal(None).await
    }

    async fn enforce_capacity(&self, protected_session_id: Option<&str>) -> Result<(), AppError> {
        let protected_environment = protected_session_id.and_then(|session_id| {
            self.inner
                .sessions
                .lock()
                .ok()?
                .get(session_id)
                .map(|session| (session.environment_key.clone(), session.environment.clone()))
        });
        if let Some((environment_key, environment)) = protected_environment.as_ref() {
            self.ensure_maintenance_ready(environment)?;
            let maintenance = lock(&self.inner.maintenance)?;
            let state = maintenance.get(environment_key).copied();
            if state.is_some_and(|state| state.capacity_blocked) {
                return Err(AppError::PayloadStorageRequiresCleanup {
                    environment: environment.clone(),
                });
            }
        }
        self.cleanup_internal(protected_session_id).await?;
        loop {
            let candidate = {
                let sessions = lock(&self.inner.sessions)?;
                if sessions
                    .values()
                    .map(|session| session.total_bytes)
                    .sum::<u64>()
                    .saturating_add(
                        lock(&self.inner.maintenance)?
                            .values()
                            .map(|state| state.external_retained_bytes)
                            .sum::<u64>(),
                    )
                    <= self.inner.limits.max_bytes
                {
                    None
                } else {
                    sessions
                        .iter()
                        .find(|(_, session)| {
                            session.source_optional
                                && session.source_bytes > 0
                                && session.busy_count == 0
                                && session
                                    .retained_source
                                    .as_ref()
                                    .is_some_and(|source| Arc::strong_count(&source._owner) == 1)
                        })
                        .map(|(id, session)| DiscoverySessionHandle {
                            session_id: id.clone(),
                            environment: session.environment.clone(),
                            source_fingerprint: session.source_fingerprint.clone(),
                            expires_at_epoch_ms: session.expires_at_epoch_ms,
                        })
                }
            };
            let Some(candidate) = candidate else {
                break;
            };
            self.release_source_snapshot_owned(&candidate).await?;
        }
        let sessions = lock(&self.inner.sessions)?;
        let session_bytes = sessions
            .values()
            .map(|session| session.total_bytes)
            .sum::<u64>();
        let external_bytes = lock(&self.inner.maintenance)?
            .values()
            .map(|state| state.external_retained_bytes)
            .sum::<u64>();
        let total_bytes = session_bytes.saturating_add(external_bytes);
        if sessions.len() > self.inner.limits.max_sessions
            || total_bytes > self.inner.limits.max_bytes
        {
            return Err(AppError::CapabilityUnavailable {
                capability: "payloadSessionCapacity".to_string(),
                path: None,
            });
        }
        Ok(())
    }

    fn ensure_maintenance_ready(&self, environment: &EnvironmentRef) -> Result<(), AppError> {
        let state = lock(&self.inner.maintenance)?
            .get(&EnvironmentKey::from_ref(environment))
            .copied();
        match state.map(|state| state.gate) {
            Some(PayloadMaintenanceGate::Pending) => Err(AppError::CapabilityUnavailable {
                capability: "runtimeMaintenancePending".to_string(),
                path: None,
            }),
            Some(PayloadMaintenanceGate::Failed) => Err(AppError::CapabilityUnavailable {
                capability: "runtimeMaintenanceFailed".to_string(),
                path: None,
            }),
            _ => Ok(()),
        }
    }

    async fn cleanup_internal(
        &self,
        protected_session_id: Option<&str>,
    ) -> Result<usize, AppError> {
        let now = (self.inner.now)();
        let external_bytes = lock(&self.inner.maintenance)?
            .values()
            .map(|state| state.external_retained_bytes)
            .sum::<u64>();
        let mut removed = 0;
        loop {
            let candidate = {
                let mut sessions = lock(&self.inner.sessions)?;
                let over_count = sessions.len() > self.inner.limits.max_sessions;
                let over_bytes = sessions
                    .values()
                    .map(|session| session.total_bytes)
                    .sum::<u64>()
                    .saturating_add(external_bytes)
                    > self.inner.limits.max_bytes;
                let mut removable = sessions
                    .iter()
                    .filter(|(session_id, session)| {
                        session.pin_count == 0
                            && session.busy_count == 0
                            && session
                                .retained_source
                                .as_ref()
                                .is_none_or(|source| Arc::strong_count(&source._owner) == 1)
                            && protected_session_id != Some(session_id.as_str())
                            && (session.invalidated
                                || session.expires_at_epoch_ms < now
                                || over_count
                                || over_bytes)
                    })
                    .map(|(session_id, session)| {
                        (
                            session_id.clone(),
                            session.expires_at_epoch_ms < now,
                            session.created_at_epoch_ms,
                        )
                    })
                    .collect::<Vec<_>>();
                removable.sort_by_key(|(_, expired, created)| (!*expired, *created));
                removable.first().and_then(|(session_id, _, _)| {
                    sessions
                        .remove(session_id)
                        .map(|record| (session_id.clone(), record))
                })
            };
            let Some((session_id, mut record)) = candidate else {
                break;
            };
            if let Err(error) = record.remove_storage(&session_id).await {
                lock(&self.inner.sessions)?.insert(session_id, record);
                return Err(error);
            }
            removed += 1;
        }
        Ok(removed)
    }
}

fn valid_discovery_session<'a>(
    sessions: &'a mut HashMap<String, SessionRecord>,
    discovery: &DiscoverySessionHandle,
    now: u64,
) -> Result<&'a mut SessionRecord, AppError> {
    let session = sessions
        .get_mut(&discovery.session_id)
        .filter(|session| session.expires_at_epoch_ms >= now)
        .ok_or_else(|| expired(&discovery.session_id))?;
    if session.invalidated {
        return Err(AppError::StaleEnvironment);
    }
    if session.environment_key != EnvironmentKey::from_ref(&discovery.environment)
        || session.source_fingerprint != discovery.source_fingerprint
        || session.expires_at_epoch_ms != discovery.expires_at_epoch_ms
    {
        return Err(AppError::StalePayload);
    }
    Ok(session)
}

fn validate_payload_handle(
    sessions: &HashMap<String, SessionRecord>,
    handle: &AcquiredPayloadHandle,
    now: u64,
) -> Result<(), AppError> {
    let session = sessions
        .get(&handle.session_id)
        .filter(|session| session.expires_at_epoch_ms >= now)
        .ok_or_else(|| expired(&handle.session_id))?;
    if session.invalidated {
        return Err(AppError::StaleEnvironment);
    }
    let payload = session
        .payloads
        .get(&handle.skill_path)
        .ok_or(AppError::StalePayload)?;
    if session.environment_key != EnvironmentKey::from_ref(&handle.environment)
        || session.source_fingerprint != handle.source_fingerprint
        || session.expires_at_epoch_ms != handle.expires_at_epoch_ms
        || payload.payload_id != handle.payload_id
        || payload.manifest_hash != handle.manifest_hash
    {
        return Err(AppError::StalePayload);
    }
    Ok(())
}

fn validate_copy_source_snapshot_binding(
    handle: &AcquiredPayloadHandle,
    payload: &PayloadRecord,
    snapshot: &CopySourceSnapshot,
) -> Result<(), AppError> {
    let valid_project = matches!(
        &snapshot.source_context.scope,
        SkillLocation::Project { project_id } if !project_id.trim().is_empty()
    );
    let project_identity = &snapshot.project_identity;
    let matching_identity = match (
        &project_identity.key.backend,
        &project_identity.key.physical_parent,
        &project_identity.destination.environment,
    ) {
        (
            ExecutionBackend::NativeWindows,
            PhysicalParentIdentity::Windows { .. },
            EnvironmentRef::Native,
        )
        | (
            ExecutionBackend::NativeUnix,
            PhysicalParentIdentity::Unix { .. },
            EnvironmentRef::Native,
        ) => true,
        (
            ExecutionBackend::WslPosix {
                distro_name: backend,
            },
            PhysicalParentIdentity::Wsl {
                distro_name: owner, ..
            },
            EnvironmentRef::Wsl { distro_name },
        ) => {
            let distro = normalized_wsl_distro_name(distro_name);
            !distro.is_empty()
                && normalized_wsl_distro_name(backend) == distro
                && normalized_wsl_distro_name(owner) == distro
                && match &snapshot.source_context.environment {
                    EnvironmentRef::Native => true,
                    EnvironmentRef::Wsl { distro_name } => {
                        normalized_wsl_distro_name(distro_name) == distro
                    }
                }
        }
        _ => false,
    } && project_identity.entry_kind == TargetEntryKind::Directory;
    if !valid_project
        || !same_environment_identity(&snapshot.source_context.environment, &handle.environment)
        || snapshot.skill_name != payload.planning_metadata.skill_name
        || !matching_identity
    {
        return Err(AppError::StalePayload);
    }
    Ok(())
}

fn payload_handle(
    discovery: &DiscoverySessionHandle,
    skill_path: &str,
    record: &PayloadRecord,
) -> AcquiredPayloadHandle {
    AcquiredPayloadHandle {
        session_id: discovery.session_id.clone(),
        skill_path: skill_path.to_string(),
        environment: discovery.environment.clone(),
        payload_id: record.payload_id.clone(),
        manifest_hash: record.manifest_hash.clone(),
        source_fingerprint: discovery.source_fingerprint.clone(),
        expires_at_epoch_ms: discovery.expires_at_epoch_ms,
    }
}

pub(crate) async fn load_payload_from_storage(
    storage: &dyn PayloadSessionStorage,
    key: &PayloadStorageKey,
    manifest: &SkillPayloadManifest,
) -> Result<SkillPayload, AppError> {
    let mut blobs = std::collections::BTreeMap::new();
    for entry in &manifest.entries {
        let Some(blob_id) = entry.blob_id.as_deref() else {
            continue;
        };
        if !blobs.contains_key(blob_id) {
            let blob = storage
                .read_blob(key, blob_id)
                .await?
                .ok_or(AppError::StalePayload)?;
            blobs.insert(blob_id.to_string(), blob);
        }
    }
    SkillPayload::restore_verified(
        manifest.entries.clone(),
        blobs,
        manifest.payload_root_hash.clone(),
        manifest.payload_id().as_str().to_string(),
    )
}

fn expired(session_id: &str) -> AppError {
    AppError::PayloadSessionExpired {
        session_id: session_id.to_string(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, AppError> {
    mutex.lock().map_err(|_| AppError::Io {
        message: "payload session state is unavailable".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use tempfile::tempdir;

    use super::*;
    use crate::core::skill_payload::build_skill_payload;
    use crate::environment::runtime::{
        ContextSnapshotRevision, EntryFingerprint, PhysicalParentIdentity, PhysicalTargetKey,
    };
    use crate::environment::types::{EnvironmentRef, ResourceLocator};
    use crate::error::AppError;

    fn payload() -> crate::core::skill_payload::SkillPayload {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("demo");
        fs::create_dir_all(&root).expect("root");
        fs::write(root.join("SKILL.md"), b"skill").expect("skill");
        build_skill_payload(&root).expect("payload")
    }

    fn manager(now: Arc<AtomicU64>) -> PayloadSessionManager {
        PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            move || now.load(Ordering::SeqCst),
        )
    }

    struct SourceCleanupFixture {
        fail: std::sync::atomic::AtomicBool,
        calls: AtomicU64,
    }

    impl RetainedSourceCleanup for SourceCleanupFixture {
        fn remove(&self) -> PayloadStorageFuture<'_, Result<(), AppError>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.fail.load(Ordering::SeqCst) {
                    Err(AppError::Io {
                        message: "source is occupied".into(),
                    })
                } else {
                    Ok(())
                }
            })
        }
    }

    #[tokio::test]
    async fn source_capacity_reclaims_optional_checkout_without_evicting_ready_payload() {
        let root = tempdir().unwrap();
        let manager = PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000,
            },
            || 1_000,
        );
        let cleanup = Arc::new(SourceCleanupFixture {
            fail: std::sync::atomic::AtomicBool::new(true),
            calls: AtomicU64::new(0),
        });
        let retained = || {
            RetainedDiscoverySource::new(
                DiscoverySourceLocation::Native {
                    root: root.path().to_path_buf(),
                    ref_revision: None,
                },
                DiscoverySourceDescriptor {
                    source: "source".into(),
                    source_type: "git".into(),
                    source_url: None,
                    ref_name: None,
                    ref_kind: None,
                    redirected_download_host: None,
                },
                BTreeMap::new(),
                (),
            )
            .with_managed_storage(900, cleanup.clone())
        };
        let first = manager
            .discover_with_retained_source(EnvironmentRef::Native, "first", retained())
            .await
            .unwrap();
        let handle = manager
            .acquire_payload(&first, "demo", payload())
            .await
            .unwrap();
        let lease = manager.pin_verified(&handle).await.unwrap();
        manager.make_source_optional(&first).await.unwrap();
        assert!(manager.release_source_snapshot(&first).await.is_err());
        assert_eq!(
            lock(&manager.inner.sessions).unwrap()[&first.session_id].source_bytes,
            900
        );
        assert!(manager.pin_verified(&handle).await.is_ok());
        cleanup.fail.store(false, Ordering::SeqCst);
        let second = manager
            .discover_with_retained_source(EnvironmentRef::Native, "second", retained())
            .await
            .unwrap();
        assert_eq!(
            lock(&manager.inner.sessions).unwrap()[&first.session_id].source_bytes,
            0
        );
        assert!(manager.source_snapshot(&first).is_err());
        assert!(manager.source_snapshot(&second).is_ok());
        assert!(manager.pin_verified(&handle).await.is_ok());
        assert_eq!(cleanup.calls.load(Ordering::SeqCst), 2);
        drop(lease);
    }

    #[tokio::test]
    async fn oversized_source_is_rejected_without_invalidating_prepared_content() {
        let root = tempdir().unwrap();
        let manager = PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000,
            },
            || 1_000,
        );
        let cleanup = Arc::new(SourceCleanupFixture {
            fail: std::sync::atomic::AtomicBool::new(false),
            calls: AtomicU64::new(0),
        });
        let ready = manager
            .discover(EnvironmentRef::Native, "ready")
            .await
            .unwrap();
        let handle = manager
            .acquire_payload(&ready, "demo", payload())
            .await
            .unwrap();
        let lease = manager.pin_verified(&handle).await.unwrap();
        let source = RetainedDiscoverySource::new(
            DiscoverySourceLocation::Native {
                root: root.path().to_path_buf(),
                ref_revision: None,
            },
            DiscoverySourceDescriptor {
                source: "large".into(),
                source_type: "git".into(),
                source_url: None,
                ref_name: None,
                ref_kind: None,
                redirected_download_host: None,
            },
            BTreeMap::new(),
            (),
        )
        .with_managed_storage(2_000, cleanup.clone());
        let error = manager
            .discover_with_retained_source(EnvironmentRef::Native, "large", source)
            .await
            .unwrap_err();
        assert!(
            matches!(error, AppError::CapabilityUnavailable { capability, .. } if capability == "sourceSessionCapacity")
        );
        assert_eq!(cleanup.calls.load(Ordering::SeqCst), 1);
        assert_eq!(lock(&manager.inner.sessions).unwrap().len(), 1);
        assert!(manager.pin_verified(&handle).await.is_ok());
        drop(lease);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn managed_source_size_does_not_follow_directory_links() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("managed");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::File::create(outside.join("large"))
            .unwrap()
            .set_len(1_000_000)
            .unwrap();
        fs::write(root.join("small"), b"small").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        #[cfg(windows)]
        junction::create(&outside, root.join("link")).unwrap();
        assert!(environment_engine::directory::size_no_follow(&root).unwrap() < 100_000);
    }

    fn copy_source_snapshot(environment: EnvironmentRef) -> CopySourceSnapshot {
        CopySourceSnapshot {
            source_context: SkillLocationRef {
                environment,
                scope: SkillLocation::Project {
                    project_id: "source-project".to_string(),
                },
            },
            skill_name: "demo".to_string(),
            revisions: RuntimeRevisions {
                registry: "registry-1".to_string(),
                environment: "environment-1".to_string(),
                context: ContextSnapshotRevision::parse("context-source-1").unwrap(),
            },
            lock_version: 1,
            lock_key: "demo".into(),
            lock_entry: Some(serde_json::json!({
                "source": "owner/repo",
                "sourceType": "github"
            })),
            project_identity: ResolvedTargetFact {
                key: PhysicalTargetKey {
                    backend: ExecutionBackend::NativeUnix,
                    physical_parent: PhysicalParentIdentity::Unix {
                        device: 1,
                        inode: 2,
                    },
                    normalized_final_child_name: "source".to_string(),
                },
                destination: ResourceLocator {
                    environment: EnvironmentRef::Native,
                    native_path: "/work/source".to_string(),
                },
                storage_access: crate::environment::types::StorageAccess::Native,
                fingerprint: EntryFingerprint("entry-v1-source".to_string()),
                entry_kind: TargetEntryKind::Directory,
                link_target: None,
                link_target_identity: None,
            },
            standard_identity: ResolvedTargetFact {
                key: PhysicalTargetKey {
                    backend: ExecutionBackend::NativeUnix,
                    physical_parent: PhysicalParentIdentity::Unix {
                        device: 1,
                        inode: 3,
                    },
                    normalized_final_child_name: "demo".to_string(),
                },
                destination: ResourceLocator {
                    environment: EnvironmentRef::Native,
                    native_path: "/source/.agents/skills/demo".to_string(),
                },
                storage_access: crate::environment::types::StorageAccess::Native,
                fingerprint: EntryFingerprint("entry-v1-demo".to_string()),
                entry_kind: TargetEntryKind::Directory,
                link_target: None,
                link_target_identity: None,
            },
            agent_intents: Vec::new(),
        }
    }

    #[derive(Default)]
    struct MutableStorage {
        payloads: Mutex<HashMap<PayloadStorageKey, SkillPayload>>,
        blob_reads: std::sync::atomic::AtomicUsize,
        stores: std::sync::atomic::AtomicUsize,
    }

    impl MutableStorage {
        fn tamper_blob(&self) {
            let mut payloads = self.payloads.lock().expect("storage");
            let payload = payloads.values_mut().next().expect("payload");
            payload.blobs.values_mut().next().expect("blob")[0] ^= 0xff;
        }

        fn tamper_manifest(&self) {
            let mut payloads = self.payloads.lock().expect("storage");
            let payload = payloads.values_mut().next().expect("payload");
            payload.entries[0].executable = !payload.entries[0].executable;
        }

        fn len(&self) -> usize {
            self.payloads.lock().expect("storage").len()
        }

        fn blob_reads(&self) -> usize {
            self.blob_reads.load(Ordering::SeqCst)
        }

        fn seed(&self, key: PayloadStorageKey, payload: SkillPayload) {
            self.payloads.lock().expect("storage").insert(key, payload);
        }

        fn stores(&self) -> usize {
            self.stores.load(Ordering::SeqCst)
        }
    }

    impl PayloadSessionStorage for MutableStorage {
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
                    .expect("storage")
                    .insert(key.clone(), payload);
                Ok(bytes)
            })
        }

        fn verify<'a>(
            &'a self,
            key: &'a PayloadStorageKey,
        ) -> PayloadStorageFuture<'a, Result<Option<SkillPayloadManifest>, AppError>> {
            Box::pin(async move {
                let payload = self.payloads.lock().expect("storage").get(key).cloned();
                match payload {
                    Some(payload) => {
                        crate::core::skill_payload::verify_skill_payload_integrity(&payload)?;
                        Ok(Some(payload.manifest()))
                    }
                    None => Ok(None),
                }
            })
        }

        fn read_blob<'a>(
            &'a self,
            key: &'a PayloadStorageKey,
            blob_id: &'a str,
        ) -> PayloadStorageFuture<'a, Result<Option<Vec<u8>>, AppError>> {
            Box::pin(async move {
                self.blob_reads.fetch_add(1, Ordering::SeqCst);
                Ok(self
                    .payloads
                    .lock()
                    .expect("storage")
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
                self.payloads.lock().expect("storage").remove(key);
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
                    .expect("storage")
                    .retain(|key, _| key.session_id != session_id);
                Ok(())
            })
        }
    }

    fn manager_with_storage(
        storage: Arc<dyn PayloadSessionStorage>,
        limits: PayloadSessionLimits,
        now: Arc<AtomicU64>,
    ) -> PayloadSessionManager {
        PayloadSessionManager::new(storage, limits, move || now.load(Ordering::SeqCst))
    }

    struct DropCounter(Arc<AtomicU64>);

    #[tokio::test]
    async fn different_skills_prepare_concurrently_in_the_same_native_session() {
        use crate::environment::native::acquire::NativePayloadSessionStorage;
        use crate::payload_storage_test_support::PausedPayloadStorage;

        let root = tempdir().unwrap();
        let storage = Arc::new(PausedPayloadStorage::new(Arc::new(
            NativePayloadSessionStorage::new(root.path()).unwrap(),
        )));
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 1,
                max_bytes: 1024 * 1024,
            },
            Arc::new(AtomicU64::new(1_000)),
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .unwrap();
        let mut tasks = Vec::new();
        for index in 0..8 {
            tasks.push(tokio::spawn({
                let manager = manager.clone();
                let discovery = discovery.clone();
                async move {
                    manager
                        .acquire_payload(&discovery, format!("skills/demo-{index}"), payload())
                        .await
                }
            }));
            storage.store_pause.wait_until_started().await;
        }
        for _ in &tasks {
            storage.store_pause.resume();
        }
        let mut paths = HashSet::new();
        for task in tasks {
            let handle = tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            paths.insert(handle.skill_path.clone());
            let lease = manager.pin_verified(&handle).await.unwrap();
            assert!(lease
                .load_payload()
                .await
                .unwrap()
                .blobs
                .values()
                .any(|bytes| bytes == b"skill"));
        }
        assert_eq!(paths.len(), 8);
        assert_eq!(storage.stores.load(Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn abandoned_preparation_completes_io_and_recovers_capacity() {
        use crate::environment::native::acquire::NativePayloadSessionStorage;
        use crate::payload_storage_test_support::PausedPayloadStorage;

        let root = tempdir().unwrap();
        let storage = Arc::new(PausedPayloadStorage::new(Arc::new(
            NativePayloadSessionStorage::new(root.path()).unwrap(),
        )));
        let now = Arc::new(AtomicU64::new(1_000));
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 1,
                max_bytes: 1024 * 1024,
            },
            now.clone(),
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .unwrap();
        let acquisition = tokio::spawn({
            let manager = manager.clone();
            let discovery = discovery.clone();
            async move {
                manager
                    .acquire_payload(&discovery, "skills/demo", payload())
                    .await
            }
        });
        storage.store_pause.wait_until_started().await;
        acquisition.abort();
        assert!(acquisition.await.unwrap_err().is_cancelled());

        now.store(1_101, Ordering::SeqCst);
        assert_eq!(manager.cleanup().await.unwrap(), 0);
        storage.store_pause.resume();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while manager.cleanup().await.unwrap() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("abandoned acquisition must release the session after I/O");
        assert!(root.path().read_dir().unwrap().next().is_none());
        manager
            .discover(EnvironmentRef::Native, "source-v2")
            .await
            .expect("capacity recovered");
    }

    #[tokio::test]
    async fn preparation_failure_is_shared_and_partial_storage_can_be_retried() {
        use crate::environment::native::acquire::NativePayloadSessionStorage;
        use crate::payload_storage_test_support::PausedPayloadStorage;

        let root = tempdir().unwrap();
        let storage = Arc::new(PausedPayloadStorage::new(Arc::new(
            NativePayloadSessionStorage::new(root.path()).unwrap(),
        )));
        storage.fail_after_store.store(true, Ordering::SeqCst);
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 1,
                max_bytes: 1024 * 1024,
            },
            Arc::new(AtomicU64::new(1_000)),
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .unwrap();
        let first = tokio::spawn({
            let manager = manager.clone();
            let discovery = discovery.clone();
            async move {
                manager
                    .acquire_payload(&discovery, "skills/demo", payload())
                    .await
            }
        });
        storage.store_pause.wait_until_started().await;
        let second = manager.acquire_payload(&discovery, "skills/demo", payload());
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        storage.store_pause.resume();
        let first_error = first.await.unwrap().unwrap_err();
        assert_eq!(
            first_error,
            AppError::Io {
                message: "injected store failure".to_string()
            }
        );
        assert_eq!(second.await.unwrap_err(), first_error);

        storage.store_pause.resume();
        let retried = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .unwrap();
        let lease = manager.pin_verified(&retried).await.unwrap();
        assert!(lease
            .load_payload()
            .await
            .unwrap()
            .blobs
            .values()
            .any(|bytes| bytes == b"skill"));
        assert_eq!(storage.stores.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn dropping_one_waiter_keeps_other_waiters_and_conflicting_content_is_rejected() {
        use crate::environment::native::acquire::NativePayloadSessionStorage;
        use crate::payload_storage_test_support::PausedPayloadStorage;

        let root = tempdir().unwrap();
        let storage = Arc::new(PausedPayloadStorage::new(Arc::new(
            NativePayloadSessionStorage::new(root.path().join("payloads")).unwrap(),
        )));
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 1,
                max_bytes: 1024 * 1024,
            },
            Arc::new(AtomicU64::new(1_000)),
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .unwrap();
        let first = tokio::spawn({
            let manager = manager.clone();
            let discovery = discovery.clone();
            async move {
                manager
                    .acquire_payload(&discovery, "skills/demo", payload())
                    .await
            }
        });
        storage.store_pause.wait_until_started().await;
        let second = manager.acquire_payload(&discovery, "skills/demo", payload());
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());

        let changed_root = root.path().join("changed");
        fs::create_dir(&changed_root).unwrap();
        fs::write(changed_root.join("SKILL.md"), b"changed").unwrap();
        let conflicting = manager.acquire_payload(
            &discovery,
            "skills/demo",
            build_skill_payload(&changed_root).unwrap(),
        );
        tokio::pin!(conflicting);
        assert!(futures_util::poll!(&mut conflicting).is_pending());
        storage.store_pause.resume();

        let handle = second.await.unwrap();
        assert_eq!(conflicting.await.unwrap_err(), AppError::StalePayload);
        assert_eq!(storage.stores.load(Ordering::SeqCst), 1);
        assert!(manager.pin_verified(&handle).await.is_ok());
    }

    #[tokio::test]
    async fn abandoned_verification_finishes_before_releasing_the_session() {
        use crate::environment::native::acquire::NativePayloadSessionStorage;
        use crate::payload_storage_test_support::{PausedPayloadStorage, PayloadIoPause};

        let root = tempdir().unwrap();
        let mut storage = PausedPayloadStorage::new(Arc::new(
            NativePayloadSessionStorage::new(root.path()).unwrap(),
        ));
        storage.verify_pause = Some(PayloadIoPause::default());
        let storage = Arc::new(storage);
        let now = Arc::new(AtomicU64::new(1_000));
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 1,
                max_bytes: 1024 * 1024,
            },
            now.clone(),
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .unwrap();
        storage.store_pause.resume();
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .unwrap();
        let verification = tokio::spawn({
            let manager = manager.clone();
            async move { manager.pin_verified(&handle).await }
        });
        let pause = storage.verify_pause.as_ref().unwrap();
        pause.wait_until_started().await;
        verification.abort();
        assert!(verification.await.err().unwrap().is_cancelled());

        now.store(1_101, Ordering::SeqCst);
        assert_eq!(
            manager.cleanup().await.unwrap(),
            0,
            "I/O still owns the session"
        );
        pause.resume();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while manager.cleanup().await.unwrap() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completed verification must release its temporary hold");
        manager
            .discover(EnvironmentRef::Native, "source-v2")
            .await
            .expect("capacity recovered");
    }

    #[tokio::test]
    async fn concurrent_payload_requests_share_one_native_snapshot() {
        use crate::environment::native::acquire::NativePayloadSessionStorage;
        use crate::payload_storage_test_support::PausedPayloadStorage;

        let root = tempdir().unwrap();
        let storage = Arc::new(PausedPayloadStorage::new(Arc::new(
            NativePayloadSessionStorage::new(root.path()).unwrap(),
        )));
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            Arc::new(AtomicU64::new(1_000)),
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .unwrap();
        let content = payload();
        let first = tokio::spawn({
            let manager = manager.clone();
            let discovery = discovery.clone();
            let content = content.clone();
            async move {
                manager
                    .acquire_payload(&discovery, "skills/demo", content)
                    .await
            }
        });
        storage.store_pause.wait_until_started().await;

        let second = manager.acquire_payload(&discovery, "skills/demo", content);
        tokio::pin!(second);
        assert!(
            futures_util::poll!(&mut second).is_pending(),
            "duplicate acquisition must wait"
        );
        storage.store_pause.resume();
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(first, second)
        })
        .await
        .unwrap();
        let first = first.unwrap().unwrap();
        let second = second.unwrap();

        assert_eq!(
            serde_json::to_value(&first).unwrap(),
            serde_json::to_value(second).unwrap()
        );
        assert_eq!(storage.stores.load(Ordering::SeqCst), 1);
        let lease = manager.pin_verified(&first).await.unwrap();
        let restored = lease.load_payload().await.unwrap();
        assert!(restored.blobs.values().any(|bytes| bytes == b"skill"));
    }

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn retained_source_owner_lives_until_the_discovery_session_is_cleaned() {
        let now = Arc::new(AtomicU64::new(1_000));
        let drops = Arc::new(AtomicU64::new(0));
        let manager = manager(now.clone());
        let discovery = manager
            .discover_with_source(
                EnvironmentRef::Native,
                "source-v1",
                Arc::new(InMemoryPayloadSessionStorage::default()),
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::Native {
                        root: PathBuf::from("/managed/source"),
                        ref_revision: None,
                    },
                    DiscoverySourceDescriptor {
                        source: "source".to_string(),
                        source_type: "local".to_string(),
                        source_url: None,
                        ref_name: None,
                        ref_kind: None,
                        redirected_download_host: None,
                    },
                    BTreeMap::new(),
                    DropCounter(drops.clone()),
                ),
            )
            .await
            .expect("discovery");

        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(
            manager
                .source_snapshot(&discovery)
                .expect("retained source")
                .location(),
            &DiscoverySourceLocation::Native {
                root: PathBuf::from("/managed/source"),
                ref_revision: None,
            }
        );

        now.store(1_101, Ordering::SeqCst);
        assert_eq!(manager.cleanup().await.expect("cleanup"), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn each_discovery_session_uses_its_own_backend_storage() {
        let now = Arc::new(AtomicU64::new(2_000));
        let default_storage = Arc::new(MutableStorage::default());
        let wsl_storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            default_storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            now,
        );
        let discovery = manager
            .discover_with_source(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu-24.04".to_string(),
                },
                "source-v1",
                wsl_storage.clone(),
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::WslNative {
                        distro_name: "Ubuntu-24.04".to_string(),
                        linux_root: "/mnt/c/tmp/skill-deck-source-1/repo".to_string(),
                        ref_revision: None,
                    },
                    DiscoverySourceDescriptor {
                        source: "source".to_string(),
                        source_type: "git".to_string(),
                        source_url: Some("https://example.com/repo.git".to_string()),
                        ref_name: None,
                        ref_kind: None,
                        redirected_download_host: None,
                    },
                    BTreeMap::new(),
                    (),
                ),
            )
            .await
            .expect("discovery");

        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");
        let lease = manager.pin_verified(&handle).await.expect("pin");

        assert_eq!(default_storage.stores(), 0);
        assert_eq!(wsl_storage.stores(), 1);
        assert_eq!(lease.manifest().payload_root_hash, handle.manifest_hash);
    }

    #[tokio::test]
    async fn preview_handle_holds_no_lease_and_expires_normally() {
        let now = Arc::new(AtomicU64::new(1_000));
        let manager = manager(now.clone());
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");

        now.store(1_101, Ordering::SeqCst);
        assert_eq!(manager.cleanup().await.expect("cleanup"), 1);
        assert!(matches!(
            manager.pin_verified(&handle).await,
            Err(AppError::PayloadSessionExpired { .. })
        ));
    }

    #[tokio::test]
    async fn copy_source_snapshot_uses_the_payload_handle_lifetime() {
        let now = Arc::new(AtomicU64::new(2_500));
        let manager = manager(now.clone());
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");
        let snapshot = copy_source_snapshot(EnvironmentRef::Native);

        manager
            .bind_copy_source_snapshot(&handle, snapshot.clone())
            .expect("bind snapshot");
        assert_eq!(
            manager
                .copy_source_snapshot(&handle)
                .expect("read snapshot"),
            snapshot
        );

        now.store(2_601, Ordering::SeqCst);
        assert!(matches!(
            manager.copy_source_snapshot(&handle),
            Err(AppError::PayloadSessionExpired { .. })
        ));
    }

    #[tokio::test]
    async fn copy_source_snapshot_accepts_matching_wsl_identity_and_rejects_mixed_types() {
        let environment = EnvironmentRef::Wsl {
            distro_name: "Ubuntu".into(),
        };
        let manager = manager(Arc::new(AtomicU64::new(2_500)));
        let discovery = manager
            .discover(environment.clone(), "source-v1")
            .await
            .unwrap();
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .unwrap();
        let mut snapshot = copy_source_snapshot(environment.clone());
        snapshot.project_identity.destination.environment = environment;
        snapshot.project_identity.key.backend = ExecutionBackend::WslPosix {
            distro_name: "ubuntu".into(),
        };
        snapshot.project_identity.key.physical_parent = PhysicalParentIdentity::Wsl {
            distro_name: "ubuntu".into(),
            device: 1,
            inode: 2,
        };

        let mut wrong_backend = snapshot.clone();
        wrong_backend.project_identity.key.backend = ExecutionBackend::NativeUnix;
        let mut wrong_parent = snapshot.clone();
        wrong_parent.project_identity.key.physical_parent = PhysicalParentIdentity::Unix {
            device: 1,
            inode: 2,
        };
        let mut wrong_distro = snapshot.clone();
        wrong_distro.project_identity.destination.environment = EnvironmentRef::Wsl {
            distro_name: "Debian".into(),
        };
        let mut missing = snapshot.clone();
        missing.project_identity.entry_kind = TargetEntryKind::Missing;
        for invalid in [wrong_backend, wrong_parent, wrong_distro, missing] {
            assert!(matches!(
                manager.bind_copy_source_snapshot(&handle, invalid),
                Err(AppError::StalePayload)
            ));
        }
        manager
            .bind_copy_source_snapshot(&handle, snapshot.clone())
            .expect("WSL project snapshot");
        assert_eq!(manager.copy_source_snapshot(&handle).unwrap(), snapshot);
    }

    #[tokio::test]
    async fn copy_source_snapshot_rejects_conflicting_or_forged_bindings() {
        let now = Arc::new(AtomicU64::new(3_000));
        let manager = manager(now);
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");
        let snapshot = copy_source_snapshot(EnvironmentRef::Native);

        manager
            .bind_copy_source_snapshot(&handle, snapshot.clone())
            .expect("bind snapshot");
        manager
            .bind_copy_source_snapshot(&handle, snapshot.clone())
            .expect("idempotent binding");

        let mut conflicting = snapshot;
        conflicting.lock_entry = None;
        assert!(matches!(
            manager.bind_copy_source_snapshot(&handle, conflicting),
            Err(AppError::StalePayload)
        ));

        let mut forged = handle;
        forged.environment = EnvironmentRef::Wsl {
            distro_name: "Ubuntu".to_string(),
        };
        assert!(matches!(
            manager.copy_source_snapshot(&forged),
            Err(AppError::StalePayload)
        ));
    }

    #[tokio::test]
    async fn execute_lease_protects_payload_until_drop() {
        let now = Arc::new(AtomicU64::new(5_000));
        let manager = manager(now.clone());
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");
        let lease = manager.pin_verified(&handle).await.expect("pin payload");

        now.store(5_101, Ordering::SeqCst);
        assert_eq!(manager.cleanup().await.expect("protected cleanup"), 0);
        assert_eq!(lease.manifest().payload_root_hash, handle.manifest_hash);

        drop(lease);
        assert_eq!(manager.cleanup().await.expect("cleanup after drop"), 1);
    }

    #[tokio::test]
    async fn pin_verifies_only_manifest_until_bridge_requests_payload_blobs() {
        let now = Arc::new(AtomicU64::new(8_000));
        let storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            now,
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");

        let lease = manager.pin_verified(&handle).await.expect("pin");
        assert_eq!(lease.manifest().payload_root_hash, handle.manifest_hash);
        assert_eq!(storage.blob_reads(), 0);
        assert_eq!(
            lease.local_source().expect("backend-local source"),
            PayloadLocalSource::InProcess
        );
        assert_eq!(storage.blob_reads(), 0);

        let bridged = lease.load_payload().await.expect("bridge payload");
        assert_eq!(bridged.payload_root_hash, handle.manifest_hash);
        assert_eq!(storage.blob_reads(), 1);
    }

    #[tokio::test]
    async fn registers_payload_already_acquired_in_the_owning_backend() {
        let now = Arc::new(AtomicU64::new(9_000));
        let storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            now,
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let payload = payload();
        let manifest = payload.manifest();
        storage.seed(
            PayloadStorageKey::new(&discovery.session_id, "skills/demo"),
            payload,
        );

        let handle = manager
            .prepare_payload(
                &discovery,
                "skills/demo".to_string(),
                move |_, _| async move {
                    Ok(StoredPayload {
                        manifest,
                        total_bytes: 5,
                        planning_metadata: PayloadPlanningMetadata::legacy_incomplete(
                            "skills/demo",
                        ),
                    })
                },
            )
            .await
            .expect("register existing");
        let lease = manager.pin_verified(&handle).await.expect("pin");
        assert_eq!(lease.manifest().payload_root_hash, handle.manifest_hash);
        assert_eq!(storage.stores(), 0);
    }

    #[tokio::test]
    async fn pin_rejects_tampered_blob_content() {
        let now = Arc::new(AtomicU64::new(10_000));
        let storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            now,
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");

        storage.tamper_blob();

        assert!(matches!(
            manager.pin_verified(&handle).await,
            Err(AppError::StalePayload)
        ));
    }

    #[tokio::test]
    async fn pin_rejects_tampered_manifest() {
        let now = Arc::new(AtomicU64::new(20_000));
        let storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            now,
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");

        storage.tamper_manifest();

        assert!(matches!(
            manager.pin_verified(&handle).await,
            Err(AppError::StalePayload)
        ));
    }

    #[tokio::test]
    async fn cleanup_waits_for_every_concurrent_lease() {
        let now = Arc::new(AtomicU64::new(30_000));
        let manager = manager(now.clone());
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");
        let first = manager.pin_verified(&handle).await.expect("first lease");
        let second = manager.pin_verified(&handle).await.expect("second lease");

        now.store(30_101, Ordering::SeqCst);
        drop(first);
        assert_eq!(manager.cleanup().await.expect("one lease remains"), 0);
        assert_eq!(second.manifest().payload_root_hash, handle.manifest_hash);

        drop(second);
        assert_eq!(manager.cleanup().await.expect("all leases released"), 1);
    }

    #[tokio::test]
    async fn pinned_lease_keeps_immutable_lock_planning_metadata_inside_the_session() {
        let now = Arc::new(AtomicU64::new(35_000));
        let manager = manager(now);
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let metadata = PayloadPlanningMetadata {
            skill_name: "demo".to_string(),
            install_dir_name: "demo".to_string(),
            source: "owner/repo".to_string(),
            source_type: "github".to_string(),
            source_url: Some("https://github.com/owner/repo.git".to_string()),
            ref_name: Some("main".to_string()),
            ref_kind: None,
            skill_path: "skills/demo".to_string(),
            plugin_name: None,
            computed_hash: "computed-v1".to_string(),
            portable_hash: "portable-content".into(),
            upstream_revision: Some("tree-v1".to_string()),
            well_known: None,
        };
        let handle = manager
            .acquire_payload_with_metadata(&discovery, "skills/demo", payload(), metadata.clone())
            .await
            .expect("payload handle");

        let lease = manager.pin_verified(&handle).await.expect("lease");

        assert_eq!(lease.planning_metadata(), &metadata);
        assert!(!serde_json::to_value(&handle)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("planningMetadata"));
    }

    #[tokio::test]
    async fn derived_payload_reuses_the_canonical_backend_session_and_metadata() {
        let now = Arc::new(AtomicU64::new(38_000));
        let storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 1024 * 1024,
            },
            now,
        );
        let discovery = manager
            .discover(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                },
                "source-v1",
            )
            .await
            .unwrap();
        let temp = tempdir().unwrap();
        fs::write(
            temp.path().join("SKILL.md"),
            "---\nname: demo\ndescription: Demo\nallowed-tools: Bash\n---\n# Demo\n",
        )
        .unwrap();
        let original_payload = build_skill_payload(temp.path()).unwrap();
        let metadata = PayloadPlanningMetadata {
            skill_name: "demo".to_string(),
            install_dir_name: "demo".to_string(),
            source: "owner/repo".to_string(),
            source_type: "github".to_string(),
            source_url: Some("https://github.com/owner/repo.git".to_string()),
            ref_name: Some("main".to_string()),
            ref_kind: None,
            skill_path: "skills/demo".to_string(),
            plugin_name: None,
            computed_hash: "canonical-computed-hash".to_string(),
            portable_hash: "portable-content".into(),
            upstream_revision: Some("canonical-tree-hash".to_string()),
            well_known: None,
        };
        let handle = manager
            .acquire_payload_with_metadata(
                &discovery,
                "skills/demo",
                original_payload,
                metadata.clone(),
            )
            .await
            .unwrap();
        let canonical = manager.pin_verified(&handle).await.unwrap();
        let derived_payload =
            crate::core::eve::derive_eve_skill_payload(&canonical.load_payload().await.unwrap())
                .unwrap();

        let first = manager
            .pin_derived_payload(&canonical, "eve", derived_payload.clone())
            .await
            .unwrap();
        let second = manager
            .pin_derived_payload(&canonical, "eve", derived_payload)
            .await
            .unwrap();

        assert_ne!(
            first.manifest().payload_id(),
            canonical.manifest().payload_id()
        );
        assert_eq!(first.manifest(), second.manifest());
        assert_eq!(first.planning_metadata(), &metadata);
        assert_eq!(second.planning_metadata(), &metadata);
        assert_eq!(
            first.local_source().unwrap(),
            canonical.local_source().unwrap()
        );
        assert_eq!(storage.stores(), 2);
    }

    #[tokio::test]
    async fn session_count_limit_never_evicts_a_pinned_session() {
        let now = Arc::new(AtomicU64::new(40_000));
        let storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            storage,
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 1,
                max_bytes: 1024 * 1024,
            },
            now,
        );
        let first = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("first discovery");
        let handle = manager
            .acquire_payload(&first, "skills/demo", payload())
            .await
            .expect("payload handle");
        let lease = manager.pin_verified(&handle).await.expect("lease");

        assert!(matches!(
            manager.discover(EnvironmentRef::Native, "source-v2").await,
            Err(AppError::CapabilityUnavailable { .. })
        ));
        assert_eq!(lease.manifest().payload_root_hash, handle.manifest_hash);

        drop(lease);
        assert_eq!(
            manager
                .cleanup()
                .await
                .expect("failed session was rolled back"),
            0
        );
        manager
            .discover(EnvironmentRef::Native, "source-v3")
            .await
            .expect("old unpinned session can be evicted");
        assert!(matches!(
            manager.pin_verified(&handle).await,
            Err(AppError::PayloadSessionExpired { .. })
        ));
    }

    #[tokio::test]
    async fn oversized_payload_is_rejected_without_leaking_storage() {
        let now = Arc::new(AtomicU64::new(50_000));
        let storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 4,
            },
            now,
        );
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");

        assert!(matches!(
            manager
                .acquire_payload(&discovery, "skills/demo", payload())
                .await,
            Err(AppError::CapabilityUnavailable { .. })
        ));
        assert_eq!(storage.len(), 0);
    }

    #[tokio::test]
    async fn serialized_handles_expose_identity_but_no_backend_path_or_credentials() {
        let now = Arc::new(AtomicU64::new(60_000));
        let manager = manager(now);
        let discovery = manager
            .discover(EnvironmentRef::Native, "sha256-source")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");

        let json = serde_json::to_value(handle).expect("serialize handle");
        assert_eq!(
            json.as_object()
                .expect("object")
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            [
                "environment",
                "expiresAtEpochMs",
                "manifestHash",
                "payloadId",
                "sessionId",
                "skillPath",
                "sourceFingerprint",
            ]
            .into_iter()
            .collect()
        );
        let encoded = json.to_string();
        assert!(!encoded.contains("nativePath"));
        assert!(!encoded.contains("credential"));
        assert!(!encoded.contains("prepared"));
    }

    #[tokio::test]
    async fn manager_restart_invalidates_old_handles_even_when_storage_survives() {
        let now = Arc::new(AtomicU64::new(70_000));
        let storage = Arc::new(MutableStorage::default());
        let limits = PayloadSessionLimits {
            ttl_ms: 100,
            max_sessions: 4,
            max_bytes: 1024 * 1024,
        };
        let first_manager = manager_with_storage(storage.clone(), limits, now.clone());
        let discovery = first_manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery");
        let handle = first_manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload handle");
        drop(first_manager);

        let restarted = manager_with_storage(storage, limits, now);
        assert!(matches!(
            restarted.pin_verified(&handle).await,
            Err(AppError::PayloadSessionExpired { .. })
        ));
    }

    #[tokio::test]
    async fn environment_loss_invalidates_handles_but_defers_cleanup_until_lease_drop() {
        let now = Arc::new(AtomicU64::new(80_000));
        let manager = manager(now);
        let environment = EnvironmentRef::Wsl {
            distro_name: "Ubuntu".to_string(),
        };
        let discovery = manager
            .discover(environment.clone(), "source-v1")
            .await
            .unwrap();
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .unwrap();
        let lease = manager.pin_verified(&handle).await.unwrap();

        assert_eq!(
            manager.invalidate_environment(&environment).await.unwrap(),
            0
        );
        assert!(matches!(
            manager.pin_verified(&handle).await,
            Err(AppError::StaleEnvironment)
        ));
        assert_eq!(manager.cleanup().await.unwrap(), 0);

        drop(lease);
        assert_eq!(manager.cleanup().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn discovery_session_accepts_case_insensitive_wsl_environment_alias() {
        let now = Arc::new(AtomicU64::new(85_000));
        let manager = manager(now);
        let discovery = manager
            .discover(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                },
                "source-v1",
            )
            .await
            .expect("discovery");
        let mut alias = discovery.clone();
        alias.environment = EnvironmentRef::Wsl {
            distro_name: "UBUNTU".to_string(),
        };

        manager
            .storage_for_discovery(&alias)
            .expect("same environment identity reuses the session");
    }

    #[tokio::test]
    async fn payload_maintenance_accounts_external_bytes_and_blocks_unmeasurable_roots() {
        let now = Arc::new(AtomicU64::new(90_000));
        let storage = Arc::new(MutableStorage::default());
        let manager = manager_with_storage(
            storage.clone(),
            PayloadSessionLimits {
                ttl_ms: 100,
                max_sessions: 4,
                max_bytes: 8,
            },
            now,
        );
        manager
            .apply_maintenance_report(
                &EnvironmentRef::Native,
                &PayloadCleanupReport {
                    removed_sessions: 0,
                    protected_sessions: 0,
                    external_retained_bytes: 4,
                    capacity_blocked: false,
                    warnings: Vec::new(),
                },
            )
            .expect("maintenance report");
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-v1")
            .await
            .expect("discovery within remaining capacity");

        assert!(matches!(
            manager
                .acquire_payload(&discovery, "skills/demo", payload())
                .await,
            Err(AppError::CapabilityUnavailable { .. })
        ));
        assert_eq!(storage.len(), 0);

        manager
            .apply_maintenance_report(
                &EnvironmentRef::Native,
                &PayloadCleanupReport {
                    removed_sessions: 0,
                    protected_sessions: 0,
                    external_retained_bytes: 0,
                    capacity_blocked: true,
                    warnings: vec![PayloadCleanupWarning {
                        code: PayloadCleanupWarningCode::SizeUnavailable,
                        candidate_name: Some("session-future".to_string()),
                        technical_details: None,
                    }],
                },
            )
            .expect("blocked report");

        assert!(matches!(
            manager.discover(EnvironmentRef::Native, "source-v2").await,
            Err(AppError::PayloadStorageRequiresCleanup {
                environment: EnvironmentRef::Native
            })
        ));
    }

    #[tokio::test]
    async fn payload_maintenance_pending_blocks_discovery_until_a_report_is_applied() {
        let now = Arc::new(AtomicU64::new(95_000));
        let manager = manager(now);
        let environment = EnvironmentRef::Wsl {
            distro_name: "Ubuntu".to_string(),
        };

        manager
            .begin_maintenance(&environment)
            .expect("begin maintenance");

        assert!(matches!(
            manager.discover(environment.clone(), "source-pending").await,
            Err(AppError::CapabilityUnavailable { capability, path: None })
                if capability == "runtimeMaintenancePending"
        ));

        manager
            .apply_maintenance_report(&environment, &PayloadCleanupReport::default())
            .expect("maintenance report");

        manager
            .discover(environment, "source-ready")
            .await
            .expect("discovery after maintenance");
    }

    #[tokio::test]
    async fn payload_maintenance_pending_blocks_pinning_existing_handles() {
        let now = Arc::new(AtomicU64::new(97_000));
        let manager = manager(now);
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-existing")
            .await
            .expect("discovery");
        let handle = manager
            .acquire_payload(&discovery, "skills/demo", payload())
            .await
            .expect("payload");
        manager
            .begin_maintenance(&EnvironmentRef::Native)
            .expect("begin maintenance");

        let error = match manager.pin_verified(&handle).await {
            Ok(_) => panic!("maintenance gate did not reject pin"),
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                AppError::CapabilityUnavailable { ref capability, path: None }
                    if capability == "runtimeMaintenancePending"
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn failed_runtime_maintenance_returns_a_stable_payload_gate_error() {
        let now = Arc::new(AtomicU64::new(96_000));
        let manager = manager(now);
        let environment = EnvironmentRef::Wsl {
            distro_name: "Ubuntu".to_string(),
        };
        manager
            .begin_maintenance(&environment)
            .expect("begin maintenance");
        manager
            .fail_maintenance(&environment)
            .expect("fail maintenance");

        assert!(matches!(
            manager.discover(
                EnvironmentRef::Wsl {
                    distro_name: "ubuntu".to_string(),
                },
                "source-failed"
            ).await,
            Err(AppError::CapabilityUnavailable { capability, path: None })
                if capability == "runtimeMaintenanceFailed"
        ));
    }

    #[tokio::test]
    async fn protected_session_ids_are_scoped_by_environment() {
        let now = Arc::new(AtomicU64::new(100_000));
        let manager = manager(now);
        let native = manager
            .discover(EnvironmentRef::Native, "native-source")
            .await
            .expect("native");
        let wsl = manager
            .discover(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                },
                "wsl-source",
            )
            .await
            .expect("wsl");

        assert_eq!(
            manager
                .protected_session_ids(&EnvironmentRef::Native)
                .expect("native protected sessions"),
            HashSet::from([native.session_id])
        );
        assert_eq!(
            manager
                .protected_session_ids(&EnvironmentRef::Wsl {
                    distro_name: "ubuntu".to_string(),
                })
                .expect("WSL protected sessions"),
            HashSet::from([wsl.session_id])
        );
    }

    #[tokio::test]
    async fn retiring_wsl_sessions_keeps_native_sessions_and_invalidates_old_handles() {
        let now = Arc::new(AtomicU64::new(100_000));
        let manager = manager(now);
        let native = manager
            .discover(EnvironmentRef::Native, "native-source")
            .await
            .expect("native");
        let wsl = manager
            .discover(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                },
                "wsl-source",
            )
            .await
            .expect("wsl");

        assert_eq!(manager.retire_wsl_sessions(), 1);

        assert!(manager.storage_for_discovery(&native).is_ok());
        assert!(matches!(
            manager.storage_for_discovery(&wsl),
            Err(AppError::PayloadSessionExpired { session_id })
                if session_id == wsl.session_id
        ));
    }

    #[test]
    fn global_lock_hash_projection_keeps_cli_semantics_without_inventing_revisions() {
        let metadata =
            |source_type: &str, upstream_revision: Option<&str>| PayloadPlanningMetadata {
                skill_name: "demo".to_string(),
                install_dir_name: "demo".to_string(),
                source: "source".to_string(),
                source_type: source_type.to_string(),
                source_url: None,
                ref_name: None,
                ref_kind: None,
                skill_path: "skills/demo".to_string(),
                plugin_name: None,
                computed_hash: "computed-sha256".to_string(),
                portable_hash: "portable-content".into(),
                upstream_revision: upstream_revision.map(str::to_string),
                well_known: None,
            };

        assert_eq!(
            metadata("local", None).global_skill_folder_hash(),
            "portable-content"
        );
        for source in ["git", "gitlab", "download"] {
            assert_eq!(
                metadata(source, Some("historical-content")).global_skill_folder_hash(),
                "portable-content"
            );
        }
        assert_eq!(metadata("well-known", None).global_skill_folder_hash(), "");
        assert_eq!(metadata("github", None).global_skill_folder_hash(), "");
        assert_eq!(
            metadata("github", Some("tree-object-id")).global_skill_folder_hash(),
            "tree-object-id"
        );
    }
}
