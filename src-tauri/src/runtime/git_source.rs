use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::application::git_transport::GitSourceTransport;
use crate::core::mutation::CancellationSignal;
use crate::core::{
    clone_repo_with_progress_options, probe_remote_ref_revision_options, CloneProgress, CloneResult,
};
use crate::error::AppError;
use crate::runtime::proxy_settings::ProxySettingsStore;

pub(crate) struct ProcessGitTransport {
    settings: Arc<ProxySettingsStore>,
}

impl ProcessGitTransport {
    pub(crate) fn new(settings: Arc<ProxySettingsStore>) -> Self {
        Self { settings }
    }

    #[cfg(test)]
    pub(crate) fn preserving_existing_config() -> Self {
        Self::new(Arc::new(ProxySettingsStore::new(
            crate::models::NetworkProxySettings::default(),
        )))
    }

    pub(crate) fn probe_ref_revision_with_timeout(
        &self,
        url: &str,
        git_ref: Option<&str>,
        cancellation: CancellationSignal,
        timeout: Duration,
    ) -> Result<String, AppError> {
        let proxy = self.settings.native_git_proxy(url)?;
        probe_remote_ref_revision_options(url, git_ref, cancellation, proxy.as_deref(), timeout)
    }
}

impl GitSourceTransport for ProcessGitTransport {
    fn clone_source(
        &self,
        url: &str,
        git_ref: Option<&str>,
        on_progress: &(dyn Fn(CloneProgress) + Send + Sync),
        cancellation: CancellationSignal,
    ) -> Result<CloneResult, AppError> {
        let timeout_secs = self.settings.clone_timeout_secs();
        let started_at = Instant::now();
        let timeout = Duration::from_secs(timeout_secs);
        let proxy = self.settings.native_git_proxy(url)?;
        clone_repo_with_progress_options(
            url,
            git_ref,
            |mut progress| {
                progress.elapsed_secs = started_at.elapsed().as_secs();
                progress.timeout_secs = timeout_secs;
                on_progress(progress);
            },
            cancellation,
            proxy.as_deref(),
            timeout,
            timeout_secs,
        )
    }

    fn probe_ref_revision(
        &self,
        url: &str,
        git_ref: Option<&str>,
        cancellation: CancellationSignal,
    ) -> Result<String, AppError> {
        self.probe_ref_revision_with_timeout(
            url,
            git_ref,
            cancellation,
            Duration::from_secs(self.settings.clone_timeout_secs()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_fixture::BareSkillRepo;
    use crate::models::{GitProxyScope, NativeGitProxySettings, NetworkProxySettings, ProxyMode};

    #[test]
    fn native_proxy_is_selected_only_for_http_sources_in_scope() {
        let transport =
            ProcessGitTransport::new(Arc::new(ProxySettingsStore::new(NetworkProxySettings {
                mode: ProxyMode::Custom,
                custom_proxy_url: Some("http://proxy.example:7890".to_string()),
                native_git: NativeGitProxySettings::UseProxy {
                    proxy_url: "http://proxy.example:7890".to_string(),
                    scope: GitProxyScope::AllHttpHttps,
                },
                ..NetworkProxySettings::default()
            })));

        assert_eq!(
            transport
                .settings
                .native_git_proxy("http://example.com/repo.git")
                .expect("valid proxy settings"),
            Some("http://proxy.example:7890".to_string())
        );
        assert_eq!(
            transport
                .settings
                .native_git_proxy("https://example.com/repo.git")
                .expect("valid proxy settings"),
            Some("http://proxy.example:7890".to_string())
        );
        assert_eq!(
            transport
                .settings
                .native_git_proxy("git@example.com:repo.git")
                .expect("valid proxy settings"),
            None
        );
    }

    #[test]
    fn existing_git_config_mode_does_not_inject_a_proxy() {
        let existing = ProxySettingsStore::new(NetworkProxySettings {
            mode: ProxyMode::Custom,
            custom_proxy_url: Some("http://proxy.example:7890".to_string()),
            native_git: NativeGitProxySettings::UseExistingGitConfig,
            ..NetworkProxySettings::default()
        });

        assert_eq!(
            existing
                .native_git_proxy("https://example.com/repo.git")
                .expect("valid proxy settings"),
            None
        );
    }

    #[test]
    fn invalid_git_arguments_are_rejected_before_any_process_starts() {
        let transport = ProcessGitTransport::preserving_existing_config();
        let cancelled = CancellationSignal::default();
        cancelled.cancel();
        for (url, reference, capability) in [
            ("--config=private", None, "gitSourceUrlInvalid"),
            (
                "file:///unused.git",
                Some("--upload-pack=private"),
                "gitSourceRefInvalid",
            ),
            (
                "file:///unused.git",
                Some("refs/heads/-private"),
                "gitSourceRefInvalid",
            ),
            ("file:///unused.git", Some(""), "gitSourceRefInvalid"),
            (
                "https://secret@host.test/repo\nother",
                None,
                "gitSourceUrlInvalid",
            ),
        ] {
            let expected = AppError::CapabilityUnavailable {
                capability: capability.into(),
                path: None,
            };
            let cloned = transport.clone_source(
                url,
                reference,
                &|_| panic!("invalid input emitted progress"),
                cancelled.clone(),
            );
            assert_eq!(cloned.err(), Some(expected.clone()));
            assert_eq!(
                transport.probe_ref_revision(url, reference, cancelled.clone()),
                Err(expected)
            );
        }
    }

    #[test]
    fn process_transport_clones_and_probes_a_local_file_remote() {
        let remote = BareSkillRepo::new(&["skills/alpha"]);
        let transport = ProcessGitTransport::preserving_existing_config();
        let source = remote.local_source();

        let initial_revision = transport
            .probe_ref_revision(&source, Some("main"), CancellationSignal::default())
            .expect("probe initial revision");
        let cloned = transport
            .clone_source(
                &source,
                Some("main"),
                &|_| {},
                CancellationSignal::default(),
            )
            .expect("clone local remote");

        assert!(cloned.repo_path.join("skills/alpha/SKILL.md").is_file());
        assert_eq!(
            cloned.ref_revision.as_deref(),
            Some(initial_revision.as_str())
        );

        remote.publish_change("skills/alpha");
        let changed_revision = transport
            .probe_ref_revision(&source, Some("main"), CancellationSignal::default())
            .expect("probe changed revision");
        assert_ne!(changed_revision, initial_revision);
    }

    #[test]
    fn incomplete_submodules_block_content_but_allow_revision_probes() {
        let remote = BareSkillRepo::new(&["alpha"]);
        let child = BareSkillRepo::new(&["dependency"]);
        remote.add_submodule(&child.local_source(), "vendor/dependency");
        let transport = ProcessGitTransport::preserving_existing_config();
        let url = remote.local_source();
        let revision = transport
            .probe_ref_revision(&url, None, CancellationSignal::default())
            .unwrap();
        for reference in [
            "main".to_string(),
            format!("commit:{revision}"),
            revision.clone(),
        ] {
            assert_eq!(
                transport
                    .probe_ref_revision(&url, Some(&reference), CancellationSignal::default())
                    .unwrap(),
                revision
            );
            let phases = std::sync::Mutex::new(Vec::new());
            let result = transport.clone_source(
                &url,
                Some(&reference),
                &|progress| phases.lock().unwrap().push(progress.phase),
                CancellationSignal::default(),
            );
            assert_eq!(
                result.err(),
                Some(AppError::CapabilityUnavailable {
                    capability: "sourceSubmodulesIncomplete".into(),
                    path: None
                }),
                "{reference}"
            );
            let phases = phases.into_inner().unwrap();
            assert!(!phases
                .iter()
                .any(|phase| matches!(phase, crate::core::ClonePhase::Done)));
            assert!(matches!(
                phases.last(),
                Some(crate::core::ClonePhase::Error)
            ));
        }
    }

    #[test]
    fn gitmodules_without_recorded_submodules_does_not_block_content() {
        let remote = BareSkillRepo::new(&["alpha"]);
        std::fs::write(
            remote.work.join(".gitmodules"),
            "[submodule \"unused\"]\npath = vendor/unused\nurl = ../unused.git\n",
        )
        .unwrap();
        remote.publish_worktree("unused submodule configuration");
        let phases = std::sync::Mutex::new(Vec::new());
        let result = ProcessGitTransport::preserving_existing_config()
            .clone_source(
                &remote.local_source(),
                None,
                &|progress| phases.lock().unwrap().push(progress.phase),
                CancellationSignal::default(),
            )
            .unwrap();
        assert!(result.repo_path.join("skills/alpha/SKILL.md").is_file());
        assert!(matches!(
            phases.into_inner().unwrap().last(),
            Some(crate::core::ClonePhase::Done)
        ));
    }

    #[test]
    fn pinned_commit_acquisition_keeps_old_content_after_branch_advances() {
        let remote = BareSkillRepo::new(&["skills/alpha"]);
        let transport = ProcessGitTransport::preserving_existing_config();
        let source = remote.local_source();
        let original = transport
            .probe_ref_revision(&source, Some("main"), CancellationSignal::default())
            .unwrap();
        remote.publish_change("skills/alpha");
        for reference in [original.clone(), format!("commit:{original}")] {
            let cloned = transport
                .clone_source(
                    &source,
                    Some(&reference),
                    &|_| {},
                    CancellationSignal::default(),
                )
                .unwrap();
            assert_eq!(cloned.ref_revision.as_deref(), Some(original.as_str()));
            assert!(
                std::fs::read_to_string(cloned.repo_path.join("skills/alpha/SKILL.md"))
                    .unwrap()
                    .contains("v1 test skill")
            );
            assert_eq!(
                transport
                    .probe_ref_revision(&source, Some(&reference), CancellationSignal::default())
                    .unwrap(),
                original
            );
        }
    }

    #[test]
    fn pinned_commit_unavailable_is_distinct_from_a_missing_branch() {
        let remote = BareSkillRepo::new(&["alpha"]);
        let transport = ProcessGitTransport::preserving_existing_config();
        let commit = "f".repeat(40);
        let error = transport
            .clone_source(
                &remote.local_source(),
                Some(&format!("commit:{commit}")),
                &|_| {},
                CancellationSignal::default(),
            )
            .err()
            .unwrap();
        assert_eq!(error, AppError::GitCommitUnavailable { commit });
    }
}
