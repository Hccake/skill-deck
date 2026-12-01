use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::application::payload_session::{DiscoverySessionHandle, PayloadSessionManager};
use crate::core::mutation::CancellationSignal;
use crate::core::source_identity::{AcquisitionTransportIdentity, NormalizedRef, SourceIdentity};
use crate::environment::types::{EnvironmentKey, EnvironmentRef};

pub const SOURCE_SNAPSHOT_REUSE_TTL_MS: u64 = 5 * 60 * 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PayloadAcquisitionKey {
    pub acquisition_transport_identity: AcquisitionTransportIdentity,
    pub normalized_ref: NormalizedRef,
    pub environment: EnvironmentKey,
}

impl PayloadAcquisitionKey {
    pub fn new(
        acquisition_transport_identity: AcquisitionTransportIdentity,
        normalized_ref: NormalizedRef,
        environment: &EnvironmentRef,
    ) -> Self {
        Self {
            acquisition_transport_identity,
            normalized_ref,
            environment: EnvironmentKey::from_ref(environment),
        }
    }

    pub fn from_identity(identity: &SourceIdentity, environment: &EnvironmentRef) -> Self {
        Self {
            acquisition_transport_identity: identity.acquisition_transport().clone(),
            normalized_ref: identity.normalized_ref().clone(),
            environment: EnvironmentKey::from_ref(environment),
        }
    }
}

#[derive(Clone)]
pub struct SourceSnapshotReuseIndex {
    state: Arc<Mutex<SourceSnapshotReuseState>>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

#[derive(Default)]
struct SourceSnapshotReuseState {
    entries: HashMap<PayloadAcquisitionKey, SourceSnapshotReuseEntry>,
    next_order: u64,
    generations: HashMap<PayloadAcquisitionKey, u64>,
}

pub struct SourceSnapshotCandidate {
    pub ref_revision: String,
    pub discovery: DiscoverySessionHandle,
    generation: u64,
}

#[derive(Clone)]
struct SourceSnapshotReuseEntry {
    /// Git 引用版本或下载响应摘要；成员版本由各 Skill 的来源摘要单独比较。
    ref_revision: String,
    discovery: DiscoverySessionHandle,
    reuse_deadline_epoch_ms: u64,
    cancellation: Option<CancellationSignal>,
}

impl Default for SourceSnapshotReuseIndex {
    fn default() -> Self {
        Self::with_clock(|| chrono::Utc::now().timestamp_millis().max(0) as u64)
    }
}

impl SourceSnapshotReuseIndex {
    pub fn with_clock(now: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self {
            state: Arc::new(Mutex::new(SourceSnapshotReuseState::default())),
            now: Arc::new(now),
        }
    }

    pub fn begin_acquisition(&self) -> u64 {
        let mut state = self.state.lock().expect("source snapshot reuse state");
        state.next_order = state.next_order.wrapping_add(1);
        state.next_order
    }

    #[cfg(test)]
    pub fn remember(
        &self,
        key: PayloadAcquisitionKey,
        revision: String,
        discovery: DiscoverySessionHandle,
    ) {
        let generation = self.begin_acquisition();
        self.remember_if_current(key, generation, revision, discovery, None);
    }

    /// 只登记当前获取代次的结果；新检查开始后，迟到的旧获取不能重新开放复用。
    pub fn remember_if_current(
        &self,
        key: PayloadAcquisitionKey,
        generation: u64,
        revision: String,
        discovery: DiscoverySessionHandle,
        cancellation: Option<CancellationSignal>,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.generations.get(&key).copied().unwrap_or(0) > generation
            || cancellation
                .as_ref()
                .is_some_and(CancellationSignal::is_cancelled)
        {
            return false;
        }
        state.generations.insert(key.clone(), generation);
        state.entries.insert(
            key,
            SourceSnapshotReuseEntry {
                ref_revision: revision,
                discovery,
                reuse_deadline_epoch_ms: (self.now)().saturating_add(SOURCE_SNAPSHOT_REUSE_TTL_MS),
                cancellation,
            },
        );
        true
    }

    pub fn find(
        &self,
        key: &PayloadAcquisitionKey,
        ref_revision: &str,
        sessions: &PayloadSessionManager,
    ) -> Option<DiscoverySessionHandle> {
        self.candidate(key, sessions)
            .filter(|candidate| candidate.ref_revision == ref_revision)
            .map(|candidate| candidate.discovery)
    }

    pub fn candidate(
        &self,
        key: &PayloadAcquisitionKey,
        sessions: &PayloadSessionManager,
    ) -> Option<SourceSnapshotCandidate> {
        let mut state = self.state.lock().ok()?;
        let entry = state.entries.get(key)?.clone();
        if entry.reuse_deadline_epoch_ms < (self.now)()
            || entry
                .cancellation
                .as_ref()
                .is_some_and(CancellationSignal::is_cancelled)
            || sessions.source_snapshot(&entry.discovery).is_err()
        {
            state.entries.remove(key);
            return None;
        }
        Some(SourceSnapshotCandidate {
            ref_revision: entry.ref_revision,
            discovery: entry.discovery,
            generation: *state.generations.get(key)?,
        })
    }

    pub fn invalidate_candidate(
        &self,
        key: &PayloadAcquisitionKey,
        candidate: &SourceSnapshotCandidate,
        generation: u64,
    ) {
        if let Ok(mut state) = self.state.lock() {
            if candidate.generation <= generation
                && state.generations.get(key) == Some(&candidate.generation)
            {
                state.entries.remove(key);
                state.generations.insert(key.clone(), generation);
            }
        }
    }

    /// 强制检查下载来源时，撤销上一次响应以及此前仍在获取的响应。
    pub fn revoke_for_download_check(&self, key: &PayloadAcquisitionKey) {
        if let Ok(mut state) = self.state.lock() {
            state.entries.remove(key);
            state.next_order = state.next_order.wrapping_add(1);
            let order = state.next_order;
            state.generations.insert(key.clone(), order);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.entries.len())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::application::payload_session::{
        DiscoverySessionHandle, DiscoverySourceDescriptor, DiscoverySourceLocation,
        PayloadSessionLimits, RetainedDiscoverySource,
    };
    use crate::core::source_identity::{
        AcquisitionTransport, AcquisitionTransportIdentity, NormalizedRef,
    };
    use crate::environment::types::EnvironmentRef;

    fn key() -> PayloadAcquisitionKey {
        PayloadAcquisitionKey::new(
            AcquisitionTransportIdentity::new(
                AcquisitionTransport::Https,
                "github.com",
                "acme/tools",
            ),
            NormalizedRef::Named("main".to_string()),
            &EnvironmentRef::Native,
        )
    }

    fn retained_source() -> RetainedDiscoverySource {
        RetainedDiscoverySource::new(
            DiscoverySourceLocation::Native {
                root: "/tmp/source".into(),
                ref_revision: None,
            },
            DiscoverySourceDescriptor {
                source: "acme/tools".to_string(),
                source_type: "github".to_string(),
                source_url: Some("https://github.com/acme/tools".to_string()),
                ref_name: Some("main".to_string()),
                ref_kind: None,
                redirected_download_host: None,
            },
            BTreeMap::new(),
            (),
        )
    }

    fn limits() -> PayloadSessionLimits {
        PayloadSessionLimits {
            ttl_ms: 60 * 60 * 1_000,
            max_sessions: 8,
            max_bytes: 1024 * 1024,
        }
    }

    #[tokio::test]
    async fn a_new_check_prevents_late_candidate_registration_without_retiring_a_preview() {
        let sessions = PayloadSessionManager::in_memory(limits(), || 1_000);
        let handle = sessions
            .discover_with_retained_source(EnvironmentRef::Native, "source", retained_source())
            .await
            .unwrap();
        let index = SourceSnapshotReuseIndex::with_clock(|| 1_000);
        let generation = index.begin_acquisition();
        index.remember_if_current(key(), generation, "old".into(), handle.clone(), None);
        index.revoke_for_download_check(&key());
        assert!(!index.remember_if_current(key(), generation, "late".into(), handle.clone(), None));
        assert!(index.candidate(&key(), &sessions).is_none());
        assert!(sessions.source_snapshot(&handle).is_ok());
        assert!(index.remember_if_current(
            key(),
            index.begin_acquisition(),
            "current".into(),
            handle,
            None,
        ));
        assert_eq!(
            index.candidate(&key(), &sessions).unwrap().ref_revision,
            "current"
        );
    }

    #[tokio::test]
    async fn cancellation_after_registration_rejects_candidate_but_keeps_retained_content() {
        let sessions = PayloadSessionManager::in_memory(limits(), || 1_000);
        let handle = sessions
            .discover_with_retained_source(EnvironmentRef::Native, "source", retained_source())
            .await
            .unwrap();
        let index = SourceSnapshotReuseIndex::with_clock(|| 1_000);
        let cancellation = CancellationSignal::default();
        assert!(index.remember_if_current(
            key(),
            0,
            "response".into(),
            handle.clone(),
            Some(cancellation.clone())
        ));
        cancellation.cancel();
        assert!(index.candidate(&key(), &sessions).is_none());
        assert!(sessions.source_snapshot(&handle).is_ok());
    }

    #[tokio::test]
    async fn valid_session_handle_is_reused_until_the_five_minute_deadline() {
        let now = Arc::new(AtomicU64::new(1_000));
        let sessions = PayloadSessionManager::in_memory(limits(), {
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        });
        let handle = sessions
            .discover_with_retained_source(EnvironmentRef::Native, "source", retained_source())
            .await
            .unwrap();
        let index = SourceSnapshotReuseIndex::with_clock({
            let now = now.clone();
            move || now.load(Ordering::SeqCst)
        });
        index.remember(key(), "revision-1".to_string(), handle.clone());

        assert_eq!(
            index
                .find(&key(), "revision-1", &sessions)
                .map(|found| found.session_id),
            Some(handle.session_id.clone())
        );
        now.store(1_000 + SOURCE_SNAPSHOT_REUSE_TTL_MS + 1, Ordering::SeqCst);
        assert!(index.find(&key(), "revision-1", &sessions).is_none());
    }

    #[tokio::test]
    async fn late_ref_probe_preserves_a_newer_candidate() {
        let sessions = PayloadSessionManager::in_memory(limits(), || 1_000);
        let handle = sessions
            .discover_with_retained_source(EnvironmentRef::Native, "source", retained_source())
            .await
            .unwrap();
        let index = SourceSnapshotReuseIndex::with_clock(|| 1_000);
        index.remember(key(), "commit-A".into(), handle.clone());
        let probe = index.begin_acquisition();
        let observed = index.candidate(&key(), &sessions).unwrap();
        assert_eq!(observed.ref_revision, "commit-A");
        index.remember(key(), "commit-B".into(), handle.clone());
        index.invalidate_candidate(&key(), &observed, probe);
        assert!(!index.remember_if_current(key(), probe, "commit-A".into(), handle, None));
        assert_eq!(
            index.candidate(&key(), &sessions).unwrap().ref_revision,
            "commit-B"
        );
    }

    #[tokio::test]
    async fn prepared_snapshot_rejects_a_candidate_from_an_earlier_check() {
        let sessions = PayloadSessionManager::in_memory(limits(), || 1_000);
        let handle = sessions
            .discover_with_retained_source(EnvironmentRef::Native, "source", retained_source())
            .await
            .unwrap();
        let index = SourceSnapshotReuseIndex::with_clock(|| 1_000);
        let old_generation = index.begin_acquisition();
        index.remember(key(), "commit-B".into(), handle.clone());
        assert!(!index.remember_if_current(key(), old_generation, "commit-A".into(), handle, None));
        assert_eq!(
            index.candidate(&key(), &sessions).unwrap().ref_revision,
            "commit-B"
        );
    }

    #[test]
    fn missing_session_handle_invalidates_only_the_reuse_entry() {
        let sessions = PayloadSessionManager::in_memory(limits(), || 1_000);
        let index = SourceSnapshotReuseIndex::with_clock(|| 1_000);
        let missing = DiscoverySessionHandle {
            session_id: "missing".to_string(),
            environment: EnvironmentRef::Native,
            source_fingerprint: "source".to_string(),
            expires_at_epoch_ms: 10_000,
        };
        index.remember(key(), "revision-1".to_string(), missing);

        assert!(index.find(&key(), "revision-1", &sessions).is_none());
        assert_eq!(index.len(), 0);
    }

    #[tokio::test]
    async fn ref_revision_mismatch_is_a_reuse_miss() {
        let sessions = PayloadSessionManager::in_memory(limits(), || 1_000);
        let handle = sessions
            .discover_with_retained_source(EnvironmentRef::Native, "source", retained_source())
            .await
            .unwrap();
        let index = SourceSnapshotReuseIndex::with_clock(|| 1_000);
        index.remember(key(), "revision-1".to_string(), handle);

        assert!(index.find(&key(), "revision-2", &sessions).is_none());
        assert_eq!(index.len(), 1);
    }

    #[tokio::test]
    async fn candidate_exposes_retained_revision_for_confirm_time_probe() {
        let sessions = PayloadSessionManager::in_memory(limits(), || 1_000);
        let handle = sessions
            .discover_with_retained_source(EnvironmentRef::Native, "source", retained_source())
            .await
            .unwrap();
        let index = SourceSnapshotReuseIndex::with_clock(|| 1_000);
        index.remember(key(), "revision-1".to_string(), handle.clone());

        assert_eq!(
            index
                .candidate(&key(), &sessions)
                .map(|candidate| (candidate.ref_revision, candidate.discovery.session_id)),
            Some(("revision-1".to_string(), handle.session_id))
        );
    }
}
