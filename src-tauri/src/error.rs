// src-tauri/src/error.rs
use std::fmt;

use serde::{Deserialize, Serialize};
use specta::Type;
use thiserror::Error;

use crate::core::agent_definition::AgentId;
use crate::environment::types::{EnvironmentRef, SkillLocationRef};

/// 可以单独跳过的 Skill。对外保留已有的 capability 错误码。
#[derive(Clone, Copy)]
pub(crate) enum SkillBlockReason {
    IncompleteSubmodules,
    ProtectedInstallRecord,
}

impl SkillBlockReason {
    fn code(self) -> &'static str {
        match self {
            Self::IncompleteSubmodules => environment_protocol::SOURCE_SUBMODULES_INCOMPLETE,
            Self::ProtectedInstallRecord => "installedSkillContentWrite",
        }
    }

    pub(crate) fn error(self) -> AppError {
        AppError::CapabilityUnavailable {
            capability: self.code().into(),
            path: None,
        }
    }

    pub(crate) fn matches(self, error: &AppError) -> bool {
        matches!(error, AppError::CapabilityUnavailable { capability, .. } if capability == self.code())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum SkillPlacementTargetKind {
    File,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum WslIntegrationBusyReason {
    Mutation,
    Lifecycle,
    InstallWizard,
    WslOperation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum AgentSelectionInvalidReason {
    DuplicateOption,
    OptionUnavailable,
    PlacementConflict,
    OptionMissing,
    ResultNotAllowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum SourceAcquisitionFailureReason {
    NotFound,
    AuthenticationRequired,
    Timeout,
    Network,
    LimitExceeded,
    InvalidContent,
    DirectoryLinksUnsupported,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum DirectDownloadFailureReason {
    NotFound,
    AuthenticationRequired,
    Timeout,
    Network,
    DownloadTooLarge,
    ArchiveTooLarge,
    TooManyEntries,
    UnsafeArchive,
    InvalidContent,
    EmptyContent,
}

impl DirectDownloadFailureReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotFound => "notFound",
            Self::AuthenticationRequired => "authenticationRequired",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::DownloadTooLarge => "downloadTooLarge",
            Self::ArchiveTooLarge => "archiveTooLarge",
            Self::TooManyEntries => "tooManyEntries",
            Self::UnsafeArchive => "unsafeArchive",
            Self::InvalidContent => "invalidContent",
            Self::EmptyContent => "emptyContent",
        }
    }
}

impl SourceAcquisitionFailureReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotFound => "notFound",
            Self::AuthenticationRequired => "authenticationRequired",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::LimitExceeded => "limitExceeded",
            Self::InvalidContent => "invalidContent",
            Self::DirectoryLinksUnsupported => "directoryLinksUnsupported",
            Self::Unavailable => "unavailable",
        }
    }
}

impl AgentSelectionInvalidReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::DuplicateOption => "duplicateOption",
            Self::OptionUnavailable => "optionUnavailable",
            Self::PlacementConflict => "placementConflict",
            Self::OptionMissing => "optionMissing",
            Self::ResultNotAllowed => "resultNotAllowed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(transparent)]
pub struct RecoveryResourceId(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryResourceIdError;

impl RecoveryResourceId {
    pub fn parse(value: impl Into<String>) -> Result<Self, RecoveryResourceIdError> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        valid.then_some(Self(value)).ok_or(RecoveryResourceIdError)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RecoveryResourceIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid recovery resource ID")
    }
}

impl std::error::Error for RecoveryResourceIdError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[specta(tag = "kind", rename_all = "camelCase")]
pub enum LockConflictTarget {
    Skill {
        #[serde(rename = "skillName")]
        skill_name: String,
    },
    RootField {
        field: String,
    },
}

impl std::fmt::Display for LockConflictTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Skill { skill_name } => {
                write!(
                    formatter,
                    "Skill lock entry changed externally: {skill_name}"
                )
            }
            Self::RootField { field } => {
                write!(
                    formatter,
                    "Skill lock root field changed externally: {field}"
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Type)]
#[serde(tag = "kind", content = "data", rename_all = "camelCase")]
#[specta(tag = "kind", content = "data", rename_all = "camelCase")]
pub enum AppError {
    #[error("IO error: {message}")]
    Io { message: String },

    #[error("YAML error: {message}")]
    Yaml { message: String },

    #[error("JSON error: {message}")]
    Json { message: String },

    #[error("Invalid SKILL.md: {message}")]
    InvalidSkillMd { message: String },

    #[error("Path error: {message}")]
    Path { message: String },

    #[error("Invalid source: {value}")]
    InvalidSource { value: String },

    #[error("Upstream Skill '{expected_name}' is now named '{actual_name}'")]
    UpstreamSkillNameChanged {
        #[serde(rename = "expectedName")]
        #[specta(rename = "expectedName")]
        expected_name: String,
        #[serde(rename = "actualName")]
        #[specta(rename = "actualName")]
        actual_name: String,
    },

    #[error("Upstream Skill '{skill_name}' has multiple matching locations")]
    UpstreamSkillAmbiguous {
        #[serde(rename = "skillName")]
        #[specta(rename = "skillName")]
        skill_name: String,
    },

    #[error("Upstream Skill '{skill_name}' no longer exists")]
    UpstreamSkillDeleted {
        #[serde(rename = "skillName")]
        #[specta(rename = "skillName")]
        skill_name: String,
    },

    #[error("Source acquisition failed during Well-known and direct download attempts")]
    SourceAcquisitionFailed {
        #[serde(rename = "wellKnownReason")]
        well_known_reason: SourceAcquisitionFailureReason,
        #[serde(rename = "downloadReason")]
        download_reason: SourceAcquisitionFailureReason,
    },

    #[error("Well-known source acquisition failed: {reason:?}")]
    WellKnownSourceFailed {
        reason: SourceAcquisitionFailureReason,
    },

    #[error("No Well-known skills found for scoped path {scope_path} on {root_url}")]
    WellKnownScopeNotFound {
        #[serde(rename = "scopePath")]
        scope_path: String,
        #[serde(rename = "rootUrl")]
        root_url: String,
    },

    #[error("Direct download failed: {reason:?}")]
    DirectDownloadFailed { reason: DirectDownloadFailureReason },

    #[error("download source rate limit is active")]
    DownloadRateLimited { retry_at_epoch_ms: Option<u64> },

    #[error("Skills '{skill_name}' and '{other_name}' share the directory '{directory}'")]
    SkillDirectoryConflict {
        #[serde(rename = "skillName")]
        #[specta(rename = "skillName")]
        skill_name: String,
        #[serde(rename = "otherName")]
        #[specta(rename = "otherName")]
        other_name: String,
        directory: String,
        existing: bool,
    },

    #[error("Direct download cannot replace an existing target: {target}")]
    DirectDownloadConflict { target: String },

    #[error("Invalid proxy settings: {code}")]
    InvalidProxySettings { code: String },

    #[error("Discovery request failed: {reason}")]
    DiscoveryRequestFailed { reason: String },

    #[error("Git clone failed: {message}")]
    GitCloneFailed { message: String },

    #[error("Git authentication failed: {message}")]
    GitAuthFailed { message: String },

    #[error("Git repository not found: {repo}")]
    GitRepoNotFound { repo: String },

    #[error("Git ref not found: {ref_name}")]
    GitRefNotFound {
        #[serde(rename = "refName")]
        ref_name: String,
    },

    #[error("Git commit is unavailable: {commit}")]
    GitCommitUnavailable { commit: String },

    #[error("Git operation timed out after {timeout_secs} seconds")]
    GitTimeout {
        #[serde(rename = "timeoutSecs")]
        timeout_secs: u32,
    },

    #[error("Git network error: {message}")]
    GitNetworkError { message: String },

    /// GitHub API 调用失败,带机器可读的 reason 让前端可以区分文案。
    /// reason 当前取值: `rate-limited` / `network-error` / `auth` / `http-<code>`。
    #[expect(
        dead_code,
        reason = "retained for backward-compatible IPC error decoding"
    )]
    #[error("GitHub API error ({reason}): {message}")]
    GitHubApiError { reason: String, message: String },

    #[error("Path not found: {path}")]
    PathNotFound { path: String },

    #[error("Direct download redirect to {host} requires confirmation")]
    DirectDownloadRedirectConfirmationRequired { host: String },

    #[error("No skills found")]
    NoSkillsFound,

    #[error("Another Skill operation is already running")]
    MutationBusy,

    #[error("The install wizard is active")]
    InstallWizardActive,

    #[error("The install wizard session is unavailable")]
    InstallWizardSessionUnavailable,

    #[error("The application is terminating")]
    ApplicationTerminating,

    #[error("WSL integration cannot change while {reason:?} is active")]
    WslIntegrationBusy { reason: WslIntegrationBusyReason },

    #[error("Skill operation was cancelled")]
    MutationCancelled,

    #[error("WSL environment discovery failed: {message}")]
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    EnvironmentDiscoveryFailed { message: String },

    #[error("WSL command timed out")]
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    WslCommandTimedOut,

    #[error("WSL {stream} exceeded the {limit}-byte limit")]
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    WslOutputLimitExceeded { stream: String, limit: u32 },

    #[error("WSL command failed with exit code {exit_code:?}: {stderr}")]
    #[allow(
        dead_code,
        reason = "保留已发布的 AppError IPC 形状；WSL 业务 shell 已由 typed Worker request 替代"
    )]
    WslCommandFailed {
        #[serde(rename = "exitCode")]
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error("Environment is unavailable: {message}")]
    EnvironmentUnavailable {
        environment: EnvironmentRef,
        message: String,
    },

    #[error("Path cannot be mapped into the target environment: {path}")]
    StorageMappingUnsupported {
        path: String,
        environment: EnvironmentRef,
    },

    #[error("Native project migration failed: {message}")]
    ProjectMigrationFailed { message: String },

    #[error("The Environment home directory cannot be added as a Project")]
    ProjectMatchesEnvironmentHome,

    #[error("{target}")]
    LockConflict { target: LockConflictTarget },

    #[error("Invalid agent: {agent}")]
    InvalidAgent { agent: String },

    #[error("Invalid Agent selection: {reason:?}")]
    AgentSelectionInvalid { reason: AgentSelectionInvalidReason },

    #[error("Configuration is read-only because it uses an unsupported schema")]
    ConfigurationReadOnly,

    #[error("Validation failed: {message}")]
    Validation {
        field: Option<String>,
        message: String,
    },

    #[error("The resource is referenced by Skill Library applications")]
    LibraryReferenceConflict { usages: Vec<SkillLocationRef> },

    #[error(
        "Skill placement target for '{skill_name}' contains an unsupported entry: {target_path}"
    )]
    SkillPlacementTargetConflict {
        #[serde(rename = "skillName")]
        #[specta(rename = "skillName")]
        skill_name: String,
        #[serde(rename = "agentIds")]
        #[specta(rename = "agentIds")]
        agent_ids: Vec<AgentId>,
        #[serde(rename = "targetPath")]
        #[specta(rename = "targetPath")]
        target_path: String,
        #[serde(rename = "targetKind")]
        #[specta(rename = "targetKind")]
        target_kind: SkillPlacementTargetKind,
    },

    #[error("Storage is unsupported: {path}")]
    StorageUnsupported { path: String },

    #[error("Required capability is unavailable: {capability}")]
    CapabilityUnavailable {
        capability: String,
        path: Option<String>,
    },

    #[error("Unsafe path {path}: {reason}")]
    UnsafePath { path: String, reason: String },

    #[error("Source link escapes or cannot be resolved safely: {path}")]
    UnsafeSourceLink { path: String },

    #[error("Source and target resolve to the same physical project")]
    SelfCopy,

    #[error("Payload session expired: {session_id}")]
    PayloadSessionExpired { session_id: String },

    #[error("Payload storage requires cleanup before new acquisition")]
    PayloadStorageRequiresCleanup { environment: EnvironmentRef },

    #[error("Context preview is stale")]
    StaleContext,

    #[error("Agent Registry preview is stale")]
    StaleRegistry,

    #[error("Environment preview is stale")]
    StaleEnvironment,

    #[error("Payload preview is stale")]
    StalePayload,

    #[error("Target preview is stale")]
    StaleTarget,

    #[error("Execution failed: {message}")]
    ExecutionFailed { message: String },

    #[error("Restore failed: {message}")]
    RestoreFailed { message: String },

    #[error("Recovery is required: {message}")]
    RecoveryRequired {
        recovery_resource_id: RecoveryResourceId,
        message: String,
    },

    #[error("Skill Library recovery is incomplete: {message}")]
    LibraryRecoveryIncomplete {
        environment: EnvironmentRef,
        message: String,
    },

    #[error("Configuration is corrupted: {message}")]
    ConfigurationCorrupted { message: String },

    #[error("Configuration write could not be confirmed; reload the document before continuing")]
    ConfigurationWriteUnconfirmed,

    #[error(
        "Agent runtime changed before mutation (registry {expected_registry_revision} -> {actual_registry_revision}, environment {expected_environment_revision} -> {actual_environment_revision})"
    )]
    StaleAgentRuntime {
        expected_registry_revision: String,
        actual_registry_revision: String,
        expected_environment_revision: String,
        actual_environment_revision: String,
    },

    #[error("{message}")]
    Custom { message: String },
}

// From 实现
impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        Self::Io {
            message: e.to_string(),
        }
    }
}

impl From<serde_yaml::Error> for AppError {
    fn from(e: serde_yaml::Error) -> Self {
        Self::Yaml {
            message: e.to_string(),
        }
    }
}

impl From<serde_json::Error> for AppError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json {
            message: e.to_string(),
        }
    }
}

impl From<String> for AppError {
    fn from(message: String) -> Self {
        Self::Custom { message }
    }
}

impl From<&str> for AppError {
    fn from(message: &str) -> Self {
        Self::Custom {
            message: message.to_string(),
        }
    }
}

impl From<reqwest::Error> for AppError {
    fn from(e: reqwest::Error) -> Self {
        Self::GitNetworkError {
            message: e.to_string(),
        }
    }
}
