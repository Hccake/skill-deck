use crate::core::local_lock::LocalSkillLockEntry;
use crate::core::skill_lock::SkillLockEntry;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum ContentBaselineFormat {
    GlobalUnspecified,
    Project,
    LibraryLegacy,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InstallationRecordContext {
    pub format: ContentBaselineFormat,
    pub source_alias: Option<String>,
    pub has_commit: bool,
    pub tracked_commit: Option<String>,
    pub scoped_hash: bool,
    #[serde(skip)]
    legacy_project_id: Option<String>,
}

impl InstallationRecordContext {
    pub fn new(format: ContentBaselineFormat) -> Self {
        Self {
            format,
            source_alias: None,
            has_commit: false,
            tracked_commit: None,
            scoped_hash: false,
            legacy_project_id: None,
        }
    }

    /// 列表和检查按磁盘上的同一条记录关联。检查时换算出的摘要只用于内容比较。
    pub(crate) fn from_document(
        schema: crate::core::lossless_lock::LockSchema,
        document: &crate::core::lossless_lock::LosslessLockDocument,
        key: &str,
        entry: &serde_json::Value,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let mut context = Self::from_lock(schema, key, entry);
        let original = document.original_value();
        if schema == crate::core::lossless_lock::LockSchema::Project && original["version"] == 1 {
            let bytes = serde_json::to_vec(&(key, &original["skills"][key])).expect("JSON record");
            context.legacy_project_id = Some(format!("project-v1:{:x}", Sha256::digest(bytes)));
        }
        context
    }

    pub fn from_lock(
        schema: crate::core::lossless_lock::LockSchema,
        key: &str,
        entry: &serde_json::Value,
    ) -> Self {
        let format = match schema {
            crate::core::lossless_lock::LockSchema::Global => {
                ContentBaselineFormat::GlobalUnspecified
            }
            crate::core::lossless_lock::LockSchema::Project => ContentBaselineFormat::Project,
        };
        Self {
            format,
            source_alias: environment_engine::lock::source_alias(key, entry).map(str::to_owned),
            has_commit: entry.get("commit").is_some(),
            tracked_commit: environment_engine::lock::tracked_git_commit(key, entry)
                .map(str::to_owned),
            scoped_hash: environment_engine::lock::has_declared_hash_scope(entry),
            legacy_project_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NormalizedUpdateMetadata {
    pub record_context: InstallationRecordContext,
    pub source: String,
    pub source_type: String,
    pub source_url: Option<String>,
    pub ref_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ref_kind: Option<crate::models::GitRefKind>,
    pub skill_path: Option<String>,
    pub remote_hash: Option<String>,
    pub computed_hash: Option<String>,
    pub well_known_digest: Option<String>,
}

impl NormalizedUpdateMetadata {
    pub fn comparison_fingerprint(&self, installed_name: &str) -> String {
        use sha2::{Digest, Sha256};
        if let Some(id) = &self.record_context.legacy_project_id {
            return id.clone();
        }
        let value = match crate::core::SourceIdentity::from_metadata(self) {
            Ok(identity) => serde_json::json!([
                identity.key(),
                installed_name,
                self.record_context,
                self.skill_path
                    .as_deref()
                    .map(crate::core::skill_paths::normalize_skill_folder_path),
                self.uses_content_baseline(),
                self.comparison_baseline(),
            ]),
            Err(_) => {
                serde_json::to_value(self).expect("update metadata serializes deterministically")
            }
        };
        format!(
            "comparison-v3:{:x}",
            Sha256::digest(value.to_string().as_bytes())
        )
    }

    pub fn uses_content_baseline(&self) -> bool {
        match self.source_type.as_str() {
            "git" | "gitlab" | "download" => true,
            "github" => match self.record_context.format {
                ContentBaselineFormat::GlobalUnspecified => self
                    .remote_hash
                    .as_deref()
                    .is_some_and(crate::core::download_source::valid_content_hash),
                ContentBaselineFormat::Project | ContentBaselineFormat::LibraryLegacy => self
                    .remote_hash
                    .as_deref()
                    .is_none_or(|hash| !environment_engine::git_ref::is_full_commit(hash)),
            },
            _ => false,
        }
    }

    pub fn comparison_baseline(&self) -> Option<&str> {
        match self.source_type.as_str() {
            "git" | "gitlab" | "download" => {
                let hash = match self.record_context.format {
                    ContentBaselineFormat::Project => self.computed_hash.as_deref(),
                    _ => self
                        .computed_hash
                        .as_deref()
                        .or(self.remote_hash.as_deref()),
                };
                hash.filter(|value| crate::core::download_source::valid_content_hash(value))
            }
            "well-known" => self
                .well_known_digest
                .as_deref()
                .filter(|value| !value.is_empty()),
            "github" if self.uses_content_baseline() => {
                let hash = match self.record_context.format {
                    ContentBaselineFormat::Project => self.computed_hash.as_deref(),
                    ContentBaselineFormat::GlobalUnspecified => self.remote_hash.as_deref(),
                    ContentBaselineFormat::LibraryLegacy => self
                        .computed_hash
                        .as_deref()
                        .or(self.remote_hash.as_deref()),
                };
                hash.filter(|hash| crate::core::download_source::valid_content_hash(hash))
            }
            "github" => self
                .remote_hash
                .as_deref()
                .filter(|hash| environment_engine::git_ref::is_full_commit(hash)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCapability {
    pub can_check_for_updates: bool,
    pub can_check_automatically: bool,
    pub can_run_update: bool,
    pub reason: Option<String>,
}

pub fn recover_source_url(
    source: &str,
    source_type: &str,
    source_url: Option<&str>,
) -> Option<String> {
    source_url
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if source.is_empty() || source_type == "download" {
                None
            } else if source_type == "github" {
                Some(format!("https://github.com/{}", source))
            } else {
                Some(source.to_string())
            }
        })
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn download_records_with_explicit_url_and_content_baseline_allow_manual_maintenance() {
        let baseline = "a".repeat(64);
        let metadata = global("download", &baseline);
        let capability = derive_update_capability(&metadata);
        assert!(capability.can_run_update);
        assert!(capability.can_check_for_updates);
        assert!(!capability.can_check_automatically);
        assert_eq!(metadata.ref_name, None);
        assert_eq!(metadata.ref_kind, None);
        assert_eq!(metadata.comparison_baseline(), Some(baseline.as_str()));
        assert_eq!(capability.reason, None);
    }

    #[test]
    fn download_record_qualification_separates_url_path_and_baseline() {
        let mut metadata = global("download", "");
        assert!(derive_update_capability(&metadata).can_run_update);
        assert!(!derive_update_capability(&metadata).can_check_for_updates);
        metadata.remote_hash = Some("not-a-content-hash".into());
        assert_eq!(metadata.comparison_baseline(), None);
        metadata.remote_hash = Some("b".repeat(64));
        for url in [
            None,
            Some("https://example.com/a.zip?token=private"),
            Some("https://u:p@example.com/a.zip"),
            Some("https://example.com/a.zip#member"),
        ] {
            metadata.source_url = url.map(str::to_owned);
            assert!(
                !derive_update_capability(&metadata).can_run_update,
                "{url:?}"
            );
        }
        metadata.source_url = Some("https://example.com/SKILL.md".into());
        metadata.skill_path = Some("SKILL.md".into());
        assert!(derive_update_capability(&metadata).can_run_update);
        metadata.skill_path = None;
        assert!(!derive_update_capability(&metadata).can_run_update);
    }

    #[test]
    fn download_normalization_does_not_promote_a_display_url_to_maintenance() {
        let entry = LocalSkillLockEntry {
            source: "https://example.com/skills.zip".into(),
            source_type: "download".into(),
            computed_hash: "a".repeat(64),
            skill_path: Some("skills/demo/SKILL.md".into()),
            source_url: None,
            ref_name: None,
            ref_kind: None,
            remote_hash: None,
            well_known_digest: None,
            version: None,
            via: None,
            subagents: None,
            plugin_name: None,
        };
        let metadata = normalize_local_lock_entry(&entry);
        assert_eq!(metadata.source_url, None);
        assert!(!derive_update_capability(&metadata).can_run_update);
    }

    fn global(source_type: &str, baseline: &str) -> NormalizedUpdateMetadata {
        normalize_global_lock_entry(&SkillLockEntry {
            source: "acme/tools".into(),
            source_type: source_type.into(),
            source_url: format!("https://example.com/acme/tools-{source_type}.git"),
            source_base_url: None,
            well_known_digest: None,
            ref_name: Some("main".into()),
            ref_kind: None,
            skill_path: Some("skills/demo".into()),
            skill_folder_hash: baseline.into(),
            installed_at: String::new(),
            updated_at: String::new(),
            plugin_name: None,
        })
    }

    fn project(
        source_type: &str,
        computed_hash: &str,
        upstream_revision: Option<&str>,
    ) -> NormalizedUpdateMetadata {
        normalize_local_lock_entry(&LocalSkillLockEntry {
            version: None,
            via: None,
            source: "acme/tools".into(),
            ref_name: Some("main".into()),
            ref_kind: None,
            source_type: source_type.into(),
            source_url: Some(format!("https://example.com/acme/tools-{source_type}.git")),
            well_known_digest: None,
            computed_hash: computed_hash.into(),
            remote_hash: upstream_revision.map(str::to_string),
            skill_path: Some("skills/demo".into()),
            subagents: None,
            plugin_name: None,
        })
    }

    #[test]
    fn test_recover_source_url_does_not_invent_github_url_for_empty_source() {
        assert_eq!(recover_source_url("", "github", None), None);
        assert_eq!(recover_source_url("", "github", Some("")), None);
    }

    #[test]
    fn project_content_baseline_must_come_from_computed_hash() {
        let hash = "bd77a5d7c6e53491a36d39aae56f7887a1cc6e36255834d7cdd9a5c1d69aadc7";
        for provider in ["github", "git", "gitlab", "download"] {
            assert_eq!(
                project(provider, "", Some(hash)).comparison_baseline(),
                None,
                "{provider}"
            );
            assert_eq!(
                project(provider, hash, None).comparison_baseline(),
                Some(hash),
                "{provider}"
            );
            assert_eq!(
                global(provider, hash).comparison_baseline(),
                Some(hash),
                "{provider}"
            );
        }
    }

    #[test]
    fn provider_and_scope_choose_the_correct_comparison_baseline() {
        let cases = [
            (
                global("github", "cccccccccccccccccccccccccccccccccccccccc"),
                Some("cccccccccccccccccccccccccccccccccccccccc"),
            ),
            (
                global(
                    "gitlab",
                    "238b1adc1310b2e41679fbbb86a8da976d6b23f1c0370eea35c53422f8b22fc8",
                ),
                Some("238b1adc1310b2e41679fbbb86a8da976d6b23f1c0370eea35c53422f8b22fc8"),
            ),
            (
                global(
                    "git",
                    "238b1adc1310b2e41679fbbb86a8da976d6b23f1c0370eea35c53422f8b22fc8",
                ),
                Some("238b1adc1310b2e41679fbbb86a8da976d6b23f1c0370eea35c53422f8b22fc8"),
            ),
            (
                project(
                    "github",
                    "project-local-hash",
                    Some("cccccccccccccccccccccccccccccccccccccccc"),
                ),
                Some("cccccccccccccccccccccccccccccccccccccccc"),
            ),
            (
                project(
                    "gitlab",
                    "bd77a5d7c6e53491a36d39aae56f7887a1cc6e36255834d7cdd9a5c1d69aadc7",
                    None,
                ),
                Some("bd77a5d7c6e53491a36d39aae56f7887a1cc6e36255834d7cdd9a5c1d69aadc7"),
            ),
            (
                project(
                    "git",
                    "bd77a5d7c6e53491a36d39aae56f7887a1cc6e36255834d7cdd9a5c1d69aadc7",
                    None,
                ),
                Some("bd77a5d7c6e53491a36d39aae56f7887a1cc6e36255834d7cdd9a5c1d69aadc7"),
            ),
        ];

        for (metadata, expected) in cases {
            assert_eq!(metadata.comparison_baseline(), expected);
            assert!(derive_update_capability(&metadata).can_check_for_updates);
        }
    }

    #[test]
    fn project_generic_git_keeps_computed_hash_out_of_upstream_revision() {
        let metadata = project(
            "git",
            "bd77a5d7c6e53491a36d39aae56f7887a1cc6e36255834d7cdd9a5c1d69aadc7",
            None,
        );

        assert_eq!(
            metadata.computed_hash.as_deref(),
            Some("bd77a5d7c6e53491a36d39aae56f7887a1cc6e36255834d7cdd9a5c1d69aadc7")
        );
        assert_eq!(metadata.remote_hash, None);
        assert_eq!(
            metadata.comparison_baseline(),
            Some("bd77a5d7c6e53491a36d39aae56f7887a1cc6e36255834d7cdd9a5c1d69aadc7")
        );
    }

    #[test]
    fn local_source_cannot_check_or_run_update() {
        let capability = derive_update_capability(&project("local", "local-hash", None));

        assert!(!capability.can_check_for_updates);
        assert!(!capability.can_run_update);
        assert_eq!(capability.reason.as_deref(), Some("local-source"));
    }

    #[test]
    fn dependency_source_is_maintained_by_the_project_package() {
        let capability = derive_update_capability(&project("node_modules", "content", None));
        assert!(!capability.can_check_for_updates);
        assert!(!capability.can_run_update);
        assert_eq!(capability.reason.as_deref(), Some("dependency-source"));
    }

    #[test]
    fn well_known_capability_uses_index_and_digest_evidence_only() {
        let global = |source_base_url: Option<&str>, digest: Option<&str>| {
            normalize_global_lock_entry(&SkillLockEntry {
                source: "example.com".into(),
                source_type: "well-known".into(),
                source_url: "https://cdn.example.com/demo/SKILL.md".into(),
                source_base_url: source_base_url.map(str::to_string),
                well_known_digest: digest.map(str::to_string),
                ref_name: None,
                ref_kind: None,
                skill_path: None,
                skill_folder_hash: String::new(),
                installed_at: String::new(),
                updated_at: String::new(),
                plugin_name: None,
            })
        };

        let complete = global(
            Some("https://example.com/catalog/index.json"),
            Some("sha256:v2"),
        );
        assert!(derive_update_capability(&complete).can_run_update);
        assert!(derive_update_capability(&complete).can_check_for_updates);

        let index_only = global(Some("https://example.com/catalog/index.json"), None);
        assert!(derive_update_capability(&index_only).can_run_update);
        assert!(!derive_update_capability(&index_only).can_check_for_updates);

        let artifact_only = global(None, Some("sha256:v2"));
        assert_eq!(artifact_only.source_url, None);
        assert!(!derive_update_capability(&artifact_only).can_run_update);

        let source_host_only = global(None, None);
        assert_eq!(source_host_only.source_url, None);
        assert!(!derive_update_capability(&source_host_only).can_run_update);
    }

    #[test]
    fn project_well_known_source_url_is_the_index() {
        let metadata = normalize_local_lock_entry(&LocalSkillLockEntry {
            version: None,
            via: None,
            source: "example.com".into(),
            ref_name: None,
            ref_kind: None,
            source_type: "well-known".into(),
            source_url: Some("https://example.com/catalog/index.json".into()),
            well_known_digest: Some("sha256:v2".into()),
            computed_hash: "local-content".into(),
            remote_hash: None,
            skill_path: None,
            subagents: None,
            plugin_name: None,
        });

        assert_eq!(
            metadata.source_url.as_deref(),
            Some("https://example.com/catalog/index.json")
        );
        assert!(derive_update_capability(&metadata).can_check_for_updates);
    }
}

pub fn normalize_global_lock_entry(entry: &SkillLockEntry) -> NormalizedUpdateMetadata {
    let well_known = is_well_known_source_type(&entry.source_type);
    NormalizedUpdateMetadata {
        record_context: crate::core::InstallationRecordContext::new(
            crate::core::ContentBaselineFormat::GlobalUnspecified,
        ),
        source: entry.source.clone(),
        source_type: entry.source_type.clone(),
        source_url: if entry.source_type == "download" {
            (!entry.source_url.is_empty()).then(|| entry.source_url.clone())
        } else if well_known {
            entry
                .source_base_url
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        } else {
            recover_source_url(
                &entry.source,
                &entry.source_type,
                Some(entry.source_url.as_str()),
            )
        },
        ref_name: (entry.source_type != "download")
            .then(|| entry.ref_name.clone())
            .flatten(),
        ref_kind: (entry.source_type != "download")
            .then_some(entry.ref_kind)
            .flatten(),
        skill_path: entry.skill_path.clone(),
        remote_hash: if entry.skill_folder_hash.is_empty() {
            None
        } else {
            Some(if entry.source_type == "download" {
                entry.skill_folder_hash.to_ascii_lowercase()
            } else {
                entry.skill_folder_hash.clone()
            })
        },
        computed_hash: None,
        well_known_digest: entry.well_known_digest.clone(),
    }
}

pub fn normalize_local_lock_entry(entry: &LocalSkillLockEntry) -> NormalizedUpdateMetadata {
    let well_known = is_well_known_source_type(&entry.source_type);
    NormalizedUpdateMetadata {
        record_context: crate::core::InstallationRecordContext::new(
            crate::core::ContentBaselineFormat::Project,
        ),
        source: entry.source.clone(),
        source_type: entry.source_type.clone(),
        source_url: if entry.source_type == "download" {
            entry.source_url.clone().filter(|value| !value.is_empty())
        } else if well_known {
            entry
                .source_url
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        } else {
            recover_source_url(
                &entry.source,
                &entry.source_type,
                entry.source_url.as_deref(),
            )
        },
        ref_name: (entry.source_type != "download")
            .then(|| entry.ref_name.clone())
            .flatten(),
        ref_kind: (entry.source_type != "download")
            .then_some(entry.ref_kind)
            .flatten(),
        skill_path: entry.skill_path.clone(),
        remote_hash: entry.remote_hash.clone(),
        computed_hash: (!entry.computed_hash.is_empty()).then(|| {
            if entry.source_type == "download" {
                entry.computed_hash.to_ascii_lowercase()
            } else {
                entry.computed_hash.clone()
            }
        }),
        well_known_digest: entry.well_known_digest.clone(),
    }
}

pub fn derive_update_capability(metadata: &NormalizedUpdateMetadata) -> UpdateCapability {
    let mut capability = source_capability(metadata);
    let context = &metadata.record_context;
    let cannot_compare = context.source_alias.is_some() || context.scoped_hash;
    if cannot_compare || (context.has_commit && context.tracked_commit.is_none()) {
        capability.can_run_update = false;
        capability.reason = Some("unsupportedInstallationMetadata".into());
        if cannot_compare {
            capability.can_check_for_updates = false;
            capability.can_check_automatically = false;
        }
    }
    capability
}

fn source_capability(metadata: &NormalizedUpdateMetadata) -> UpdateCapability {
    if metadata.source_type == "download" {
        let can_run_update =
            crate::core::download_source::maintenance_url(metadata.source_url.as_deref()).is_some()
                && crate::core::download_source::valid_member_path(metadata.skill_path.as_deref());
        let can_check_for_updates = can_run_update && metadata.comparison_baseline().is_some();
        return UpdateCapability {
            can_check_for_updates,
            can_check_automatically: false,
            can_run_update,
            reason: if !can_run_update {
                Some("download-source".into())
            } else if !can_check_for_updates {
                Some("missing-remote-hash".into())
            } else {
                None
            },
        };
    }
    if metadata.source_type == "node_modules" {
        return UpdateCapability {
            can_check_for_updates: false,
            can_check_automatically: false,
            can_run_update: false,
            reason: Some("dependency-source".to_string()),
        };
    }
    let can_run_update = !metadata.source.is_empty() && metadata.source_type != "local";

    if !can_run_update {
        return UpdateCapability {
            can_check_for_updates: false,
            can_check_automatically: false,
            can_run_update: false,
            reason: Some("local-source".to_string()),
        };
    }

    if metadata.source_type == "well-known" {
        if metadata.source_url.is_none() {
            return UpdateCapability {
                can_check_for_updates: false,
                can_check_automatically: false,
                can_run_update: false,
                reason: Some("missing-source".to_string()),
            };
        }
        return UpdateCapability {
            can_check_for_updates: metadata.comparison_baseline().is_some()
                && metadata.source_url.is_some(),
            can_check_automatically: metadata.comparison_baseline().is_some()
                && metadata.source_url.is_some(),
            can_run_update: metadata.source_url.is_some(),
            reason: metadata
                .comparison_baseline()
                .is_none()
                .then(|| "missing-remote-hash".to_string()),
        };
    }

    if !matches!(metadata.source_type.as_str(), "github" | "gitlab" | "git") {
        return UpdateCapability {
            can_check_for_updates: false,
            can_check_automatically: false,
            can_run_update: true,
            reason: Some("unsupported-source-type".to_string()),
        };
    }

    if metadata.skill_path.as_deref().unwrap_or("").is_empty() {
        return UpdateCapability {
            can_check_for_updates: false,
            can_check_automatically: false,
            can_run_update: false,
            reason: Some("missing-skill-path".to_string()),
        };
    }

    if metadata.comparison_baseline().is_none() {
        return UpdateCapability {
            can_check_for_updates: false,
            can_check_automatically: false,
            can_run_update: true,
            reason: Some("missing-remote-hash".to_string()),
        };
    }

    UpdateCapability {
        can_check_for_updates: true,
        can_check_automatically: true,
        can_run_update: true,
        reason: None,
    }
}

fn is_well_known_source_type(source_type: &str) -> bool {
    matches!(
        source_type,
        "well-known" | "wellknown" | "direct-url" | "directurl"
    )
}
