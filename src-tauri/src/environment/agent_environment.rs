use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
#[cfg(test)]
use std::sync::Arc;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use specta::Type;

use crate::core::agent_definition::{
    AgentAdapter, AgentDefinition, AgentId, DetectionSpec, LegacyPath, LegacyPathScope, PathSpec,
    ScopeDefinition,
};
use crate::core::agent_registry::AgentRegistrySnapshot;
use crate::core::paths::PATHS;
use crate::environment::context_resolver::ResolvedContext;
use crate::environment::types::{same_environment_identity, EnvironmentRef, EnvironmentStatus};
use crate::environment::wsl::operations::path_metadata::{
    PathMetadataContent, PathMetadataFact, PathMetadataKind, PathMetadataQuery,
};
use crate::environment::wsl::{WslSession, WslWorkspace};
use crate::error::AppError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentContext {
    pub environment: EnvironmentRef,
    pub home: String,
    pub config_home: String,
    pub environment_variables: BTreeMap<String, String>,
    pub availability: EnvironmentStatus,
    pub revision: String,
    pub wsl_workspace: Option<WslWorkspace>,
}

pub(crate) fn native_environment_context(resolved: &ResolvedContext) -> EnvironmentContext {
    let environment_variables = std::env::vars().collect::<BTreeMap<_, _>>();
    let home = resolved.home.native_path.clone();
    let config_home = PATHS.config_home.to_string_lossy().to_string();
    let revision = environment_revision(
        "native",
        &(home.clone(), config_home.clone(), &environment_variables),
    );
    EnvironmentContext {
        environment: EnvironmentRef::Native,
        home,
        config_home,
        environment_variables,
        availability: EnvironmentStatus::Available,
        revision,
        wsl_workspace: None,
    }
}

pub(crate) fn wsl_environment_context(
    resolved: &ResolvedContext,
    session: WslSession,
    workspace: WslWorkspace,
) -> EnvironmentContext {
    let revision = environment_revision("wsl", &session);
    EnvironmentContext {
        environment: resolved.context.environment.clone(),
        home: session.home.clone(),
        config_home: session.config_home.clone(),
        environment_variables: session.environment.clone(),
        availability: EnvironmentStatus::Available,
        revision,
        wsl_workspace: Some(workspace),
    }
}

fn environment_revision(value_kind: &str, value: &impl Serialize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value_kind.as_bytes());
    hasher.update(
        serde_json::to_vec(value)
            .expect("environment revision inputs must serialize deterministically"),
    );
    format!("{:x}", hasher.finalize())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EveProjectTargets {
    pub has_eve: bool,
    pub subagents: Vec<String>,
}

impl EveProjectTargets {
    /// 使用 Worker 返回的目录名称构造 WSL 路径，保留实际大小写。
    pub fn install_targets(self, project_path: &str) -> Vec<crate::models::InstallTargetInfo> {
        if !self.has_eve {
            return Vec::new();
        }
        let project_path = project_path.trim_end_matches('/');
        std::iter::once(None)
            .chain(self.subagents.into_iter().map(Some))
            .map(|subagent| {
                let normalized = subagent
                    .as_deref()
                    .map(crate::core::eve::subagent_directory_name);
                let path = match &subagent {
                    Some(name) => format!("{project_path}/agent/subagents/{name}/skills"),
                    None => format!("{project_path}/agent/skills"),
                };
                crate::models::InstallTargetInfo {
                    target_id: crate::core::eve::eve_target_id(normalized.as_deref()),
                    agent: crate::core::builtin_agent_catalog::eve_agent_id(),
                    display_name: crate::core::eve::eve_target_label(subagent.as_deref()),
                    subagent,
                    path,
                }
            })
            .collect()
    }
}

pub async fn inspect_eve_project(
    workspace: &WslWorkspace,
    project_path: &str,
) -> Result<EveProjectTargets, AppError> {
    let project_path = project_path.trim_end_matches('/');
    let agent_path = format!("{project_path}/agent");
    let package_path = format!("{project_path}/package.json");
    let mut facts = workspace
        .inspect_path_metadata(vec![
            PathMetadataQuery {
                path: agent_path.clone(),
                content_limit: None,
            },
            PathMetadataQuery {
                path: package_path.clone(),
                content_limit: Some(1024 * 1024),
            },
        ])
        .await?;
    let package = facts.pop().expect("two path queries return two facts");
    let agent = facts.pop().expect("two path queries return two facts");
    if !matches!(
        agent.kind,
        PathMetadataKind::Directory | PathMetadataKind::SymlinkDirectory
    ) {
        return Ok(EveProjectTargets {
            has_eve: false,
            subagents: Vec::new(),
        });
    }
    let bytes = match package.content {
        PathMetadataContent::Bytes(bytes) => bytes,
        PathMetadataContent::Empty => Vec::new(),
        PathMetadataContent::NotRequested => {
            return Ok(EveProjectTargets {
                has_eve: false,
                subagents: Vec::new(),
            });
        }
        PathMetadataContent::Unreadable => {
            return Err(AppError::Path {
                message: format!("Eve package is not readable: {package_path}"),
            });
        }
    };
    let package: serde_json::Value = serde_json::from_slice(&bytes)?;
    let has_eve = ["dependencies", "devDependencies"]
        .into_iter()
        .any(|section| {
            package
                .get(section)
                .and_then(serde_json::Value::as_object)
                .is_some_and(|dependencies| dependencies.contains_key("eve"))
        });
    let subagents = workspace
        .list_child_directories(format!("{agent_path}/subagents"), 10_000)
        .await?;
    Ok(EveProjectTargets { has_eve, subagents })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum DetectionState {
    Detected,
    NotDetected,
    Indeterminate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum DetectionReason {
    ProjectContextRequired,
    EnvironmentUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub enum DirectoryPresenceState {
    Present,
    Missing,
    LegacyPath,
    BrokenLink,
    ConflictingEntry,
    UnsafePath,
    EnvironmentUnavailable,
    ProjectNotSelected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct ResolvedAgentScope {
    pub enabled: bool,
    pub reads_standard: bool,
    pub standard_path: Option<String>,
    pub private_path: Option<String>,
    pub read_paths: Vec<String>,
    pub standard_presence: Option<DirectoryPresenceState>,
    pub private_presence: Option<DirectoryPresenceState>,
    pub legacy_paths: Vec<ResolvedPathPresence>,
}

impl ResolvedAgentScope {
    fn disabled() -> Self {
        Self {
            enabled: false,
            reads_standard: false,
            standard_path: None,
            private_path: None,
            read_paths: Vec::new(),
            standard_presence: None,
            private_presence: None,
            legacy_paths: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct ResolvedPathPresence {
    pub path: Option<String>,
    pub presence: DirectoryPresenceState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct ResolvedAgent {
    pub definition: AgentDefinition,
    pub detection: DetectionState,
    pub detection_reason: Option<DetectionReason>,
    pub global: ResolvedAgentScope,
    pub project: ResolvedAgentScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct AgentRuntimeSnapshot {
    pub registry_revision: String,
    pub environment_revision: String,
    pub environment: EnvironmentRef,
    pub availability: EnvironmentStatus,
    pub project_path: Option<String>,
    pub agents: BTreeMap<AgentId, ResolvedAgent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathEntryKind {
    Missing,
    Directory,
    SymlinkDirectory,
    SymlinkOther,
    Other,
    BrokenLink,
    Inaccessible,
}

impl PathEntryKind {
    fn exists(self) -> bool {
        matches!(
            self,
            Self::Directory | Self::SymlinkDirectory | Self::SymlinkOther | Self::Other
        )
    }

    fn directory_exists(self) -> bool {
        matches!(self, Self::Directory | Self::SymlinkDirectory)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PathMetadata {
    entry_kind: PathEntryKind,
    eve_package: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PathQuery {
    path: String,
    inspect_eve_package: bool,
}

#[cfg(test)]
type MetadataQuery =
    Arc<dyn Fn(&[PathQuery]) -> Result<BTreeMap<String, PathMetadata>, AppError> + Send + Sync>;

enum MetadataBackend {
    Native,
    Wsl(WslWorkspace),
    Unavailable,
    #[cfg(test)]
    Custom(MetadataQuery),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RuntimeCacheKey {
    registry_revision: String,
    environment_revision: String,
    project_path: Option<String>,
}

pub struct AgentEnvironmentResolver {
    environment_context: EnvironmentContext,
    metadata_backend: MetadataBackend,
    cache: Mutex<BTreeMap<RuntimeCacheKey, AgentRuntimeSnapshot>>,
}

impl AgentEnvironmentResolver {
    pub fn from_environment(context: EnvironmentContext) -> Self {
        let metadata_backend = metadata_backend(&context);
        Self {
            environment_context: context,
            metadata_backend,
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn from_active_wsl_workspace(
        context: EnvironmentContext,
        workspace: WslWorkspace,
    ) -> Self {
        Self {
            environment_context: context,
            metadata_backend: MetadataBackend::Wsl(workspace),
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    #[cfg(test)]
    pub fn invalidate_cache(&self) {
        self.cache
            .lock()
            .expect("agent runtime cache lock poisoned")
            .clear();
    }

    #[cfg(test)]
    fn with_metadata_query(
        context: EnvironmentContext,
        query: impl Fn(&[PathQuery]) -> Result<BTreeMap<String, PathMetadata>, AppError>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        let mut resolver = Self::from_environment(context);
        resolver.metadata_backend = MetadataBackend::Custom(Arc::new(query));
        resolver
    }

    #[cfg(test)]
    fn replace_environment_context(&mut self, context: EnvironmentContext) {
        if !matches!(self.metadata_backend, MetadataBackend::Custom(_)) {
            self.metadata_backend = metadata_backend(&context);
        }
        self.environment_context = context;
    }

    pub async fn resolve_registry(
        &self,
        snapshot: &AgentRegistrySnapshot,
        project_path: Option<&str>,
    ) -> Result<AgentRuntimeSnapshot, AppError> {
        let project_path = project_path.map(|path| normalize_path(path, &self.environment_context));
        let cache_key = RuntimeCacheKey {
            registry_revision: snapshot.revision.clone(),
            environment_revision: self.environment_context.revision.clone(),
            project_path: project_path.clone(),
        };
        if let Some(cached) = self
            .cache
            .lock()
            .expect("agent runtime cache lock poisoned")
            .get(&cache_key)
            .cloned()
        {
            return Ok(cached);
        }

        let backend_available = !matches!(self.metadata_backend, MetadataBackend::Unavailable);
        let mut effective_availability = self.environment_context.availability;
        if effective_availability == EnvironmentStatus::Available && !backend_available {
            effective_availability = EnvironmentStatus::Unavailable;
        }
        let (metadata, environment_available) =
            if effective_availability == EnvironmentStatus::Available {
                let queries = self.collect_queries(snapshot, project_path.as_deref());
                match self.query_metadata(&queries).await {
                    Ok(metadata) => (metadata, true),
                    Err(AppError::EnvironmentUnavailable { .. }) => {
                        effective_availability = EnvironmentStatus::Unavailable;
                        (BTreeMap::new(), false)
                    }
                    Err(error) => return Err(error),
                }
            } else {
                (BTreeMap::new(), false)
            };

        let agents = snapshot
            .active_definitions
            .iter()
            .map(|(id, definition)| {
                let (detection, detection_reason) = self.resolve_detection(
                    definition,
                    project_path.as_deref(),
                    &metadata,
                    environment_available,
                );
                let global = self.resolve_scope(
                    &definition.global,
                    &definition.legacy_paths,
                    LegacyPathScope::Global,
                    true,
                    project_path.as_deref(),
                    &metadata,
                    environment_available,
                );
                let project = self.resolve_scope(
                    &definition.project,
                    &definition.legacy_paths,
                    LegacyPathScope::Project,
                    false,
                    project_path.as_deref(),
                    &metadata,
                    environment_available,
                );
                (
                    id.clone(),
                    ResolvedAgent {
                        definition: definition.for_platform(
                            matches!(self.environment_context.environment, EnvironmentRef::Native)
                                && cfg!(windows),
                        ),
                        detection,
                        detection_reason,
                        global,
                        project,
                    },
                )
            })
            .collect();
        let resolved = AgentRuntimeSnapshot {
            registry_revision: snapshot.revision.clone(),
            environment_revision: self.environment_context.revision.clone(),
            environment: self.environment_context.environment.clone(),
            availability: effective_availability,
            project_path,
            agents,
        };
        self.cache
            .lock()
            .expect("agent runtime cache lock poisoned")
            .insert(cache_key, resolved.clone());
        Ok(resolved)
    }

    fn collect_queries(
        &self,
        snapshot: &AgentRegistrySnapshot,
        project_path: Option<&str>,
    ) -> Vec<PathQuery> {
        let mut queries = BTreeMap::new();
        for definition in snapshot.active_definitions.values() {
            self.collect_detection_queries(definition, project_path, &mut queries);
            self.collect_scope_queries(&definition.global, true, project_path, &mut queries);
            self.collect_scope_queries(&definition.project, false, project_path, &mut queries);
            for legacy in &definition.legacy_paths {
                let matches_scope = matches!(legacy.scope, LegacyPathScope::Global)
                    || project_path.is_some() && matches!(legacy.scope, LegacyPathScope::Project);
                if matches_scope {
                    self.collect_path_spec_queries(&legacy.path, project_path, false, &mut queries);
                }
            }
        }
        queries.into_values().collect()
    }

    fn collect_detection_queries(
        &self,
        definition: &AgentDefinition,
        project_path: Option<&str>,
        queries: &mut BTreeMap<String, PathQuery>,
    ) {
        let DetectionSpec::AnyPathExists { paths } = &definition.detection;
        for path in paths {
            let inspect_eve_package = definition.adapter == AgentAdapter::Eve
                && matches!(
                    path,
                    PathSpec::Project { relative_path } if relative_path == "package.json"
                );
            self.collect_path_spec_queries(path, project_path, inspect_eve_package, queries);
        }
    }

    fn collect_scope_queries(
        &self,
        scope: &ScopeDefinition,
        is_global: bool,
        project_path: Option<&str>,
        queries: &mut BTreeMap<String, PathQuery>,
    ) {
        if !scope.enabled {
            return;
        }
        if let Some(standard_path) = self.standard_path(is_global, project_path) {
            insert_query(queries, standard_path, false, &self.environment_context);
        }
        if let Some(private_path) = &scope.private_path {
            self.collect_path_spec_queries(private_path, project_path, false, queries);
        }
    }

    fn collect_path_spec_queries(
        &self,
        spec: &PathSpec,
        project_path: Option<&str>,
        inspect_eve_package: bool,
        queries: &mut BTreeMap<String, PathQuery>,
    ) {
        match spec {
            PathSpec::Platform { windows, unix } => self.collect_path_spec_queries(
                self.platform_branch(windows, unix),
                project_path,
                inspect_eve_package,
                queries,
            ),
            PathSpec::FirstExisting {
                candidates,
                fallback,
            } => {
                for candidate in candidates {
                    self.collect_path_spec_queries(
                        candidate,
                        project_path,
                        inspect_eve_package,
                        queries,
                    );
                }
                self.collect_path_spec_queries(
                    fallback,
                    project_path,
                    inspect_eve_package,
                    queries,
                );
            }
            PathSpec::EnvironmentVariable {
                name,
                relative_path,
                fallback,
            } => {
                if let Some(base) = self
                    .environment_context
                    .environment_variables
                    .get(name)
                    .filter(|value| !value.trim().is_empty())
                {
                    let path = join_resolved(base, relative_path, &self.environment_context);
                    if absolute_path_is_compatible(&path, &self.environment_context) {
                        insert_query(
                            queries,
                            path,
                            inspect_eve_package,
                            &self.environment_context,
                        );
                    }
                } else {
                    self.collect_path_spec_queries(
                        fallback,
                        project_path,
                        inspect_eve_package,
                        queries,
                    );
                }
            }
            _ => {
                if let PathResolution::Resolved(path) = self.resolve_simple_path(spec, project_path)
                {
                    insert_query(
                        queries,
                        path,
                        inspect_eve_package,
                        &self.environment_context,
                    );
                }
            }
        }
    }

    async fn query_metadata(
        &self,
        queries: &[PathQuery],
    ) -> Result<BTreeMap<String, PathMetadata>, AppError> {
        if queries.is_empty() {
            return Ok(BTreeMap::new());
        }
        let metadata = match &self.metadata_backend {
            MetadataBackend::Native => query_native_metadata(queries),
            MetadataBackend::Wsl(workspace) => query_wsl_metadata(workspace, queries).await,
            #[cfg(test)]
            MetadataBackend::Custom(query) => query(queries),
            MetadataBackend::Unavailable => Ok(BTreeMap::new()),
        }?;
        Ok(metadata
            .into_iter()
            .map(|(path, metadata)| (path_key(&path, &self.environment_context), metadata))
            .collect())
    }

    fn resolve_detection(
        &self,
        definition: &AgentDefinition,
        project_path: Option<&str>,
        metadata: &BTreeMap<String, PathMetadata>,
        environment_available: bool,
    ) -> (DetectionState, Option<DetectionReason>) {
        let DetectionSpec::AnyPathExists { paths } = &definition.detection;
        let project_context_required = project_path.is_none()
            && !paths.is_empty()
            && paths.iter().all(|path| {
                matches!(
                    self.resolve_detection_path(path, project_path, metadata),
                    PathResolution::ProjectNotSelected
                )
            });
        if project_context_required {
            return (
                DetectionState::Indeterminate,
                Some(DetectionReason::ProjectContextRequired),
            );
        }
        if !environment_available {
            return (
                DetectionState::Indeterminate,
                Some(DetectionReason::EnvironmentUnavailable),
            );
        }
        match definition.adapter {
            AgentAdapter::Standard => {
                let mut indeterminate = false;
                let mut environment_unavailable = false;
                let mut project_context_required = false;
                for path in paths {
                    let path = match self.resolve_detection_path(path, project_path, metadata) {
                        PathResolution::Resolved(path) => path,
                        PathResolution::ProjectNotSelected => {
                            project_context_required = true;
                            continue;
                        }
                        PathResolution::Indeterminate => {
                            indeterminate = true;
                            environment_unavailable = true;
                            continue;
                        }
                        PathResolution::Unsafe => {
                            indeterminate = true;
                            continue;
                        }
                    };
                    let Some(entry) = metadata.get(&path_key(&path, &self.environment_context))
                    else {
                        indeterminate = true;
                        environment_unavailable = true;
                        continue;
                    };
                    if entry.entry_kind == PathEntryKind::Inaccessible {
                        indeterminate = true;
                        environment_unavailable = true;
                        continue;
                    }
                    if entry.entry_kind.exists() {
                        return (DetectionState::Detected, None);
                    }
                }
                if indeterminate {
                    (
                        DetectionState::Indeterminate,
                        environment_unavailable.then_some(DetectionReason::EnvironmentUnavailable),
                    )
                } else if project_context_required {
                    (
                        DetectionState::Indeterminate,
                        Some(DetectionReason::ProjectContextRequired),
                    )
                } else {
                    (DetectionState::NotDetected, None)
                }
            }
            AgentAdapter::Eve => {
                let Some(project_path) = project_path else {
                    return (
                        DetectionState::Indeterminate,
                        Some(DetectionReason::ProjectContextRequired),
                    );
                };
                let agent_path = join_resolved(project_path, "agent", &self.environment_context);
                let package_path =
                    join_resolved(project_path, "package.json", &self.environment_context);
                let agent_metadata =
                    metadata.get(&path_key(&agent_path, &self.environment_context));
                let package_metadata =
                    metadata.get(&path_key(&package_path, &self.environment_context));
                let (Some(agent_metadata), Some(package_metadata)) =
                    (agent_metadata, package_metadata)
                else {
                    return (
                        DetectionState::Indeterminate,
                        Some(DetectionReason::EnvironmentUnavailable),
                    );
                };
                if agent_metadata.entry_kind == PathEntryKind::Inaccessible
                    || package_metadata.entry_kind == PathEntryKind::Inaccessible
                {
                    return (
                        DetectionState::Indeterminate,
                        Some(DetectionReason::EnvironmentUnavailable),
                    );
                }
                if !agent_metadata.entry_kind.directory_exists() {
                    return (DetectionState::NotDetected, None);
                }
                match package_metadata.eve_package {
                    Some(true) => (DetectionState::Detected, None),
                    Some(false) => (DetectionState::NotDetected, None),
                    None if matches!(
                        package_metadata.entry_kind,
                        PathEntryKind::Other | PathEntryKind::SymlinkOther
                    ) =>
                    {
                        (
                            DetectionState::Indeterminate,
                            Some(DetectionReason::EnvironmentUnavailable),
                        )
                    }
                    None => (DetectionState::NotDetected, None),
                }
            }
        }
    }

    fn resolve_detection_path(
        &self,
        spec: &PathSpec,
        project_path: Option<&str>,
        metadata: &BTreeMap<String, PathMetadata>,
    ) -> PathResolution {
        match spec {
            PathSpec::Platform { windows, unix } => self.resolve_detection_path(
                self.platform_branch(windows, unix),
                project_path,
                metadata,
            ),
            PathSpec::FirstExisting {
                candidates,
                fallback,
            } => {
                for candidate in candidates {
                    let resolved = self.resolve_detection_path(candidate, project_path, metadata);
                    let Some(path) = resolved.path() else {
                        if matches!(resolved, PathResolution::ProjectNotSelected) {
                            continue;
                        }
                        return resolved;
                    };
                    match metadata
                        .get(&path_key(path, &self.environment_context))
                        .map(|entry| entry.entry_kind)
                    {
                        Some(kind) if kind.directory_exists() => return resolved,
                        Some(PathEntryKind::Inaccessible) | None => {
                            return PathResolution::Indeterminate;
                        }
                        Some(_) => {}
                    }
                }
                self.resolve_detection_path(fallback, project_path, metadata)
            }
            PathSpec::EnvironmentVariable {
                name,
                relative_path,
                fallback,
            } => self
                .environment_context
                .environment_variables
                .get(name)
                .filter(|value| !value.trim().is_empty())
                .map(|base| {
                    let path = join_resolved(base, relative_path, &self.environment_context);
                    if absolute_path_is_compatible(&path, &self.environment_context) {
                        PathResolution::Resolved(path)
                    } else {
                        PathResolution::Unsafe
                    }
                })
                .unwrap_or_else(|| self.resolve_detection_path(fallback, project_path, metadata)),
            _ => self.resolve_simple_path(spec, project_path),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_scope(
        &self,
        scope: &ScopeDefinition,
        legacy_paths: &[LegacyPath],
        legacy_scope: LegacyPathScope,
        is_global: bool,
        project_path: Option<&str>,
        metadata: &BTreeMap<String, PathMetadata>,
        environment_available: bool,
    ) -> ResolvedAgentScope {
        if !scope.enabled {
            return ResolvedAgentScope::disabled();
        }
        let standard_resolution = match self.standard_path(is_global, project_path) {
            Some(path) => PathResolution::Resolved(path),
            None => PathResolution::ProjectNotSelected,
        };
        let private_resolution = scope
            .private_path
            .as_ref()
            .map(|path| self.resolve_path(path, project_path, metadata));
        let standard_path = standard_resolution.path().map(ToString::to_string);
        let private_path = private_resolution
            .as_ref()
            .and_then(PathResolution::path)
            .map(ToString::to_string);
        let mut read_paths = Vec::new();
        if scope.reads_standard {
            if let Some(path) = &standard_path {
                read_paths.push(path.clone());
            }
        }
        if let Some(path) = &private_path {
            read_paths.push(path.clone());
        }
        let legacy_paths = legacy_paths
            .iter()
            .filter(|legacy| legacy.scope == legacy_scope)
            .map(|legacy| {
                let resolution = self.resolve_path(&legacy.path, project_path, metadata);
                let presence = match path_presence(
                    &resolution,
                    metadata,
                    environment_available,
                    &self.environment_context,
                ) {
                    DirectoryPresenceState::Present => DirectoryPresenceState::LegacyPath,
                    other => other,
                };
                if legacy.behavior
                    == crate::core::agent_definition::LegacyPathBehavior::ReadAndMaintain
                    && presence == DirectoryPresenceState::LegacyPath
                {
                    if let Some(path) = resolution.path() {
                        if !read_paths.iter().any(|existing| existing == path) {
                            read_paths.push(path.to_string());
                        }
                    }
                }
                ResolvedPathPresence {
                    path: resolution.path().map(ToString::to_string),
                    presence,
                }
            })
            .collect();
        ResolvedAgentScope {
            enabled: true,
            reads_standard: scope.reads_standard,
            standard_path,
            private_path,
            read_paths,
            standard_presence: Some(path_presence(
                &standard_resolution,
                metadata,
                environment_available,
                &self.environment_context,
            )),
            private_presence: private_resolution.as_ref().map(|resolution| {
                path_presence(
                    resolution,
                    metadata,
                    environment_available,
                    &self.environment_context,
                )
            }),
            legacy_paths,
        }
    }

    fn standard_path(&self, is_global: bool, project_path: Option<&str>) -> Option<String> {
        if is_global {
            Some(join_resolved(
                &self.environment_context.home,
                ".agents/skills",
                &self.environment_context,
            ))
        } else {
            project_path.map(|project_path| {
                join_resolved(project_path, ".agents/skills", &self.environment_context)
            })
        }
    }

    fn resolve_path(
        &self,
        spec: &PathSpec,
        project_path: Option<&str>,
        metadata: &BTreeMap<String, PathMetadata>,
    ) -> PathResolution {
        match spec {
            PathSpec::Platform { windows, unix } => {
                self.resolve_path(self.platform_branch(windows, unix), project_path, metadata)
            }
            PathSpec::FirstExisting {
                candidates,
                fallback,
            } => {
                for candidate in candidates {
                    let resolved = self.resolve_path(candidate, project_path, metadata);
                    let Some(path) = resolved.path() else {
                        return resolved;
                    };
                    match metadata
                        .get(&path_key(path, &self.environment_context))
                        .map(|entry| entry.entry_kind)
                    {
                        Some(kind) if kind.directory_exists() => return resolved,
                        Some(PathEntryKind::Inaccessible) | None => {
                            return PathResolution::Indeterminate;
                        }
                        Some(_) => {}
                    }
                }
                self.resolve_path(fallback, project_path, metadata)
            }
            PathSpec::EnvironmentVariable {
                name,
                relative_path,
                fallback,
            } => self
                .environment_context
                .environment_variables
                .get(name)
                .filter(|value| !value.trim().is_empty())
                .map(|base| {
                    let path = join_resolved(base, relative_path, &self.environment_context);
                    if absolute_path_is_compatible(&path, &self.environment_context) {
                        PathResolution::Resolved(path)
                    } else {
                        PathResolution::Unsafe
                    }
                })
                .unwrap_or_else(|| self.resolve_path(fallback, project_path, metadata)),
            _ => self.resolve_simple_path(spec, project_path),
        }
    }

    fn platform_branch<'a>(&self, windows: &'a PathSpec, unix: &'a PathSpec) -> &'a PathSpec {
        if matches!(self.environment_context.environment, EnvironmentRef::Native) && cfg!(windows) {
            windows
        } else {
            unix
        }
    }

    fn resolve_simple_path(&self, spec: &PathSpec, project_path: Option<&str>) -> PathResolution {
        match spec {
            PathSpec::Home { relative_path } => PathResolution::Resolved(join_resolved(
                &self.environment_context.home,
                relative_path,
                &self.environment_context,
            )),
            PathSpec::ConfigHome { relative_path } => PathResolution::Resolved(join_resolved(
                &self.environment_context.config_home,
                relative_path,
                &self.environment_context,
            )),
            PathSpec::Project { relative_path } => project_path
                .map(|project_path| {
                    PathResolution::Resolved(join_resolved(
                        project_path,
                        relative_path,
                        &self.environment_context,
                    ))
                })
                .unwrap_or(PathResolution::ProjectNotSelected),
            PathSpec::EnvironmentVariable { .. } | PathSpec::Platform { .. } => {
                unreachable!("handled by resolve_path and collect_path_spec_queries")
            }
            PathSpec::Absolute { path } => {
                if absolute_path_is_compatible(path, &self.environment_context) {
                    PathResolution::Resolved(normalize_path(path, &self.environment_context))
                } else {
                    PathResolution::Unsafe
                }
            }
            PathSpec::FirstExisting { .. } => unreachable!("handled by resolve_path"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathResolution {
    Resolved(String),
    Indeterminate,
    Unsafe,
    ProjectNotSelected,
}

impl PathResolution {
    fn path(&self) -> Option<&str> {
        match self {
            Self::Resolved(path) => Some(path),
            Self::Indeterminate | Self::Unsafe | Self::ProjectNotSelected => None,
        }
    }
}

fn metadata_backend(context: &EnvironmentContext) -> MetadataBackend {
    if context.availability != EnvironmentStatus::Available {
        return MetadataBackend::Unavailable;
    }
    match &context.environment {
        EnvironmentRef::Native => MetadataBackend::Native,
        EnvironmentRef::Wsl { distro_name } => context
            .wsl_workspace
            .as_ref()
            .filter(|workspace| {
                same_environment_identity(
                    &EnvironmentRef::Wsl {
                        distro_name: workspace.distro_name().to_string(),
                    },
                    &EnvironmentRef::Wsl {
                        distro_name: distro_name.clone(),
                    },
                )
            })
            .cloned()
            .map(MetadataBackend::Wsl)
            .unwrap_or(MetadataBackend::Unavailable),
    }
}

fn insert_query(
    queries: &mut BTreeMap<String, PathQuery>,
    path: String,
    inspect_eve_package: bool,
    context: &EnvironmentContext,
) {
    let key = path_key(&path, context);
    queries
        .entry(key)
        .and_modify(|query| query.inspect_eve_package |= inspect_eve_package)
        .or_insert(PathQuery {
            path,
            inspect_eve_package,
        });
}

fn query_native_metadata(
    queries: &[PathQuery],
) -> Result<BTreeMap<String, PathMetadata>, AppError> {
    Ok(queries
        .iter()
        .map(|query| {
            let path = Path::new(&query.path);
            let entry_kind = match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => match fs::metadata(path) {
                    Ok(target) if target.is_dir() => PathEntryKind::SymlinkDirectory,
                    Ok(_) => PathEntryKind::SymlinkOther,
                    Err(_) => PathEntryKind::BrokenLink,
                },
                Ok(metadata) if metadata.is_dir() => PathEntryKind::Directory,
                Ok(_) => PathEntryKind::Other,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    PathEntryKind::Missing
                }
                Err(_) => PathEntryKind::Inaccessible,
            };
            let eve_package = query
                .inspect_eve_package
                .then(|| read_eve_package(path))
                .flatten();
            (
                query.path.clone(),
                PathMetadata {
                    entry_kind,
                    eve_package,
                },
            )
        })
        .collect())
}

fn read_eve_package(path: &Path) -> Option<bool> {
    let file = fs::File::open(path).ok()?;
    let mut content = String::new();
    file.take(1024 * 1024).read_to_string(&mut content).ok()?;
    Some(is_eve_package(&content))
}

async fn query_wsl_metadata(
    workspace: &WslWorkspace,
    queries: &[PathQuery],
) -> Result<BTreeMap<String, PathMetadata>, AppError> {
    let facts = workspace
        .inspect_path_metadata(
            queries
                .iter()
                .map(|query| PathMetadataQuery {
                    path: query.path.clone(),
                    content_limit: query.inspect_eve_package.then_some(1024 * 1024),
                })
                .collect::<Vec<_>>(),
        )
        .await?;
    metadata_from_typed_facts(facts)
}

fn metadata_from_typed_facts(
    facts: Vec<PathMetadataFact>,
) -> Result<BTreeMap<String, PathMetadata>, AppError> {
    let mut metadata = BTreeMap::new();
    for fact in facts {
        let entry_kind = match fact.kind {
            PathMetadataKind::Missing => PathEntryKind::Missing,
            PathMetadataKind::Directory => PathEntryKind::Directory,
            PathMetadataKind::SymlinkDirectory => PathEntryKind::SymlinkDirectory,
            PathMetadataKind::SymlinkOther => PathEntryKind::SymlinkOther,
            PathMetadataKind::Other => PathEntryKind::Other,
            PathMetadataKind::BrokenLink => PathEntryKind::BrokenLink,
            PathMetadataKind::Inaccessible => PathEntryKind::Inaccessible,
        };
        let eve_package = match fact.content {
            PathMetadataContent::NotRequested | PathMetadataContent::Unreadable => None,
            PathMetadataContent::Empty => Some(false),
            PathMetadataContent::Bytes(bytes) => {
                let content =
                    std::str::from_utf8(&bytes).map_err(|_| AppError::ConfigurationCorrupted {
                        message: "WSL path metadata content is not UTF-8".to_string(),
                    })?;
                Some(is_eve_package(content))
            }
        };
        metadata.insert(
            fact.path,
            PathMetadata {
                entry_kind,
                eve_package,
            },
        );
    }
    Ok(metadata)
}

fn is_eve_package(content: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .is_some_and(|package| {
            ["dependencies", "devDependencies"]
                .into_iter()
                .any(|section| {
                    package
                        .get(section)
                        .and_then(serde_json::Value::as_object)
                        .is_some_and(|entries| entries.contains_key("eve"))
                })
        })
}

fn path_presence(
    resolution: &PathResolution,
    metadata: &BTreeMap<String, PathMetadata>,
    environment_available: bool,
    context: &EnvironmentContext,
) -> DirectoryPresenceState {
    match resolution {
        PathResolution::Indeterminate => DirectoryPresenceState::EnvironmentUnavailable,
        PathResolution::Unsafe => DirectoryPresenceState::UnsafePath,
        PathResolution::ProjectNotSelected => DirectoryPresenceState::ProjectNotSelected,
        PathResolution::Resolved(_) if !environment_available => {
            DirectoryPresenceState::EnvironmentUnavailable
        }
        PathResolution::Resolved(path) => metadata
            .get(&path_key(path, context))
            .map(|entry| match entry.entry_kind {
                PathEntryKind::Directory | PathEntryKind::SymlinkDirectory => {
                    DirectoryPresenceState::Present
                }
                PathEntryKind::Missing => DirectoryPresenceState::Missing,
                PathEntryKind::BrokenLink => DirectoryPresenceState::BrokenLink,
                PathEntryKind::Other | PathEntryKind::SymlinkOther => {
                    DirectoryPresenceState::ConflictingEntry
                }
                PathEntryKind::Inaccessible => DirectoryPresenceState::EnvironmentUnavailable,
            })
            .unwrap_or(DirectoryPresenceState::EnvironmentUnavailable),
    }
}

fn join_resolved(base: &str, child: &str, context: &EnvironmentContext) -> String {
    if child.trim_matches(['/', '\\']).is_empty() {
        normalize_path(base, context)
    } else {
        normalize_path(&join_posix(base, child), context)
    }
}

fn normalize_path(path: &str, _context: &EnvironmentContext) -> String {
    let normalized = path.replace('\\', "/");
    if normalized == "/" || is_windows_drive_root(&normalized) {
        return normalized;
    }
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn path_key(path: &str, context: &EnvironmentContext) -> String {
    let normalized = normalize_path(path, context);
    if matches!(context.environment, EnvironmentRef::Native) && cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn absolute_path_is_compatible(path: &str, context: &EnvironmentContext) -> bool {
    match context.environment {
        EnvironmentRef::Wsl { .. } => is_posix_absolute(path),
        EnvironmentRef::Native if cfg!(windows) => is_windows_absolute(path),
        EnvironmentRef::Native => is_posix_absolute(path),
    }
}

fn is_posix_absolute(path: &str) -> bool {
    path.starts_with('/') && !path.starts_with("//")
}

fn is_windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\'))
        || path.starts_with("//")
        || path.starts_with("\\\\")
}

fn is_windows_drive_root(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

fn join_posix(base: &str, child: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        child.trim_matches(['/', '\\']).replace('\\', "/")
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn wsl_eve_install_targets_use_posix_paths_and_actual_directory_names() {
        let targets = super::EveProjectTargets {
            has_eve: true,
            subagents: vec!["Research Team".into()],
        }
        .install_targets("/home/alice/My Project");
        assert_eq!(targets[0].path, "/home/alice/My Project/agent/skills");
        assert_eq!(
            targets[1].path,
            "/home/alice/My Project/agent/subagents/Research Team/skills"
        );
        assert_eq!(targets[1].target_id, "eve:research-team");
    }

    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::sync::{Arc, Mutex};

    use tempfile::tempdir;

    use super::{
        metadata_from_typed_facts, AgentEnvironmentResolver, DirectoryPresenceState,
        EnvironmentContext, PathEntryKind, PathMetadata,
    };
    use crate::core::agent_definition::{
        AgentAdapter, AgentDefinition, AgentId, AgentSource, CustomAgentDefinition, CustomPathBase,
        CustomPathSpec, CustomScopeDefinition, DetectionSpec, LegacyMigrationTarget, LegacyPath,
        LegacyPathBehavior, LegacyPathScope, PathSpec, ScopeDefinition, ScopeLocation,
    };
    use crate::core::agent_registry::AgentRegistrySnapshot;
    use crate::core::custom_agent_repository::CustomAgentRepository;
    use crate::environment::types::{EnvironmentRef, EnvironmentStatus};
    use crate::environment::wsl::operations::path_metadata::{
        PathMetadataContent, PathMetadataFact, PathMetadataKind,
    };

    fn scope(
        enabled: bool,
        reads_standard: bool,
        private_path: Option<PathSpec>,
    ) -> ScopeDefinition {
        ScopeDefinition {
            enabled,
            reads_standard,
            private_path,
        }
    }

    fn definition(
        id: &str,
        global: ScopeDefinition,
        project: ScopeDefinition,
        detection_paths: Vec<PathSpec>,
    ) -> AgentDefinition {
        AgentDefinition {
            id: AgentId::parse(id).expect("agent ID"),
            display_name: id.to_string(),
            source: AgentSource::Custom,
            aliases: Vec::new(),
            global,
            project,
            detection: DetectionSpec::AnyPathExists {
                paths: detection_paths,
            },
            legacy_paths: Vec::new(),
            adapter: AgentAdapter::Standard,
        }
    }

    fn registry(revision: &str, definitions: Vec<AgentDefinition>) -> AgentRegistrySnapshot {
        AgentRegistrySnapshot {
            revision: revision.to_string(),
            active_definitions: definitions
                .into_iter()
                .map(|definition| (definition.id.clone(), definition))
                .collect(),
        }
    }

    fn runtime_context(
        environment: EnvironmentRef,
        availability: EnvironmentStatus,
        revision: &str,
    ) -> EnvironmentContext {
        EnvironmentContext {
            environment,
            home: "/home/alice".to_string(),
            config_home: "/home/alice/.config".to_string(),
            environment_variables: BTreeMap::new(),
            availability,
            revision: revision.to_string(),
            wsl_workspace: None,
        }
    }

    fn resolver_with_present_paths(
        context: EnvironmentContext,
        present_paths: impl IntoIterator<Item = &'static str>,
    ) -> (AgentEnvironmentResolver, Arc<Mutex<Vec<Vec<String>>>>) {
        let present_paths: BTreeSet<String> =
            present_paths.into_iter().map(ToString::to_string).collect();
        let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let recorded_calls = Arc::clone(&calls);
        let resolver = AgentEnvironmentResolver::with_metadata_query(context, move |queries| {
            recorded_calls
                .lock()
                .expect("calls lock")
                .push(queries.iter().map(|query| query.path.clone()).collect());
            Ok(queries
                .iter()
                .map(|query| {
                    let entry_kind = if present_paths.contains(&query.path) {
                        PathEntryKind::Directory
                    } else {
                        PathEntryKind::Missing
                    };
                    (
                        query.path.clone(),
                        PathMetadata {
                            entry_kind,
                            eve_package: None,
                        },
                    )
                })
                .collect())
        });
        (resolver, calls)
    }

    async fn resolve_detection_with_metadata(
        detection_paths: Vec<PathSpec>,
        entry_kinds: impl IntoIterator<Item = (&'static str, PathEntryKind)>,
    ) -> (super::DetectionState, Option<super::DetectionReason>) {
        let snapshot = registry(
            "registry-1",
            vec![definition(
                "detection-agent",
                scope(false, false, None),
                scope(false, false, None),
                detection_paths,
            )],
        );
        let entry_kinds: BTreeMap<String, PathEntryKind> = entry_kinds
            .into_iter()
            .map(|(path, entry_kind)| (path.to_string(), entry_kind))
            .collect();
        let resolver = AgentEnvironmentResolver::with_metadata_query(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            move |queries| {
                Ok(queries
                    .iter()
                    .map(|query| {
                        (
                            query.path.clone(),
                            PathMetadata {
                                entry_kind: entry_kinds
                                    .get(&query.path)
                                    .copied()
                                    .unwrap_or(PathEntryKind::Missing),
                                eve_package: None,
                            },
                        )
                    })
                    .collect())
            },
        );

        let runtime = resolver.resolve_registry(&snapshot, None).await.unwrap();
        let agent = runtime
            .agents
            .get(&AgentId::parse("detection-agent").unwrap())
            .unwrap();
        (agent.detection, agent.detection_reason)
    }

    #[tokio::test]
    async fn reasonix_home_override_isolated_from_native_defaults_and_legacy() {
        let temp = tempdir().unwrap();
        let home = temp.path().join("home");
        let roaming = temp.path().join("roaming");
        fs::create_dir_all(home.join(".reasonix/skills")).unwrap();
        fs::create_dir_all(&roaming).unwrap();
        let registry = registry(
            "reasonix-paths",
            crate::core::builtin_agent_catalog::builtin_agent_definitions()
                .into_iter()
                .filter(|agent| agent.id.as_str() == "reasonix")
                .collect(),
        );
        let mut context = EnvironmentContext {
            environment: EnvironmentRef::Native,
            home: home.to_string_lossy().into_owned(),
            config_home: home.join(".config").to_string_lossy().into_owned(),
            environment_variables: [("APPDATA".into(), roaming.to_string_lossy().into_owned())]
                .into(),
            availability: EnvironmentStatus::Available,
            revision: "first".into(),
            wsl_workspace: None,
        };
        let expected = if cfg!(windows) {
            roaming.join("reasonix/skills")
        } else {
            home.join(".reasonix/skills")
        };
        let resolved = AgentEnvironmentResolver::from_environment(context.clone())
            .resolve_registry(&registry, None)
            .await
            .unwrap();
        let agent = resolved.agents.values().next().unwrap();
        assert_eq!(
            std::path::Path::new(agent.global.private_path.as_ref().unwrap()),
            expected
        );
        assert!(agent
            .global
            .read_paths
            .iter()
            .any(|path| std::path::Path::new(path) == home.join(".reasonix/skills")));
        let isolated = temp.path().join("not-yet-created");
        context.environment_variables.insert(
            "REASONIX_HOME".into(),
            isolated.to_string_lossy().into_owned(),
        );
        let resolved = AgentEnvironmentResolver::from_environment(context.clone())
            .resolve_registry(&registry, None)
            .await
            .unwrap();
        let agent = resolved.agents.values().next().unwrap();
        assert_eq!(
            std::path::Path::new(agent.global.private_path.as_ref().unwrap()),
            isolated.join("skills")
        );
        assert_eq!(agent.global.read_paths.len(), 1);
        assert_eq!(agent.detection, super::DetectionState::NotDetected);
        context.environment_variables.clear();
        let fallback = if cfg!(windows) {
            home.join("AppData/Roaming/reasonix/skills")
        } else {
            home.join(".reasonix/skills")
        };
        let resolved = AgentEnvironmentResolver::from_environment(context)
            .resolve_registry(&registry, None)
            .await
            .unwrap();
        assert_eq!(
            std::path::Path::new(
                resolved
                    .agents
                    .values()
                    .next()
                    .unwrap()
                    .global
                    .private_path
                    .as_ref()
                    .unwrap()
            ),
            fallback
        );
    }

    #[tokio::test]
    async fn reasonix_wsl_paths_use_distribution_home_and_override() {
        let registry = registry(
            "reasonix-wsl",
            crate::core::builtin_agent_catalog::builtin_agent_definitions()
                .into_iter()
                .filter(|agent| agent.id.as_str() == "reasonix")
                .collect(),
        );
        for custom_home in [None, Some("/opt/isolated-reasonix")] {
            let mut context = runtime_context(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".into(),
                },
                EnvironmentStatus::Available,
                "wsl",
            );
            context
                .environment_variables
                .insert("APPDATA".into(), "C:\\Users\\host\\AppData\\Roaming".into());
            if let Some(value) = custom_home {
                context
                    .environment_variables
                    .insert("REASONIX_HOME".into(), value.into());
            }
            let (resolver, calls) = resolver_with_present_paths(
                context,
                ["/home/alice/.reasonix", "/home/alice/.reasonix/skills"],
            );
            let resolved = resolver
                .resolve_registry(&registry, Some("/work/app"))
                .await
                .unwrap();
            let agent = resolved.agents.values().next().unwrap();
            assert_eq!(
                agent.global.read_paths,
                [format!(
                    "{}/skills",
                    custom_home.unwrap_or("/home/alice/.reasonix")
                )]
            );
            assert_eq!(
                agent.project.private_path.as_deref(),
                Some("/work/app/.reasonix/skills")
            );
            assert!(calls
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .all(|path| !path.contains("AppData")));
            if custom_home.is_some() {
                assert!(calls
                    .lock()
                    .unwrap()
                    .iter()
                    .flatten()
                    .all(|path| !path.starts_with("/home/alice/.reasonix")));
                assert_eq!(agent.detection, super::DetectionState::NotDetected);
            }
        }
    }

    #[tokio::test]
    async fn antigravity_shared_current_directory_keeps_detection_and_legacy_reads_separate() {
        let temp = tempdir().unwrap();
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(home.join(".gemini/config/skills")).unwrap();
        fs::create_dir_all(&project).unwrap();
        let definitions = crate::core::builtin_agent_catalog::builtin_agent_definitions()
            .into_iter()
            .filter(|definition| {
                matches!(definition.id.as_str(), "antigravity" | "antigravity-cli")
            })
            .collect();
        let registry = registry("antigravity-paths", definitions);
        let context = EnvironmentContext {
            environment: EnvironmentRef::Native,
            home: home.to_string_lossy().into_owned(),
            config_home: home.join(".config").to_string_lossy().into_owned(),
            environment_variables: BTreeMap::new(),
            availability: EnvironmentStatus::Available,
            revision: "first".into(),
            wsl_workspace: None,
        };
        let expected = super::join_resolved(&context.home, ".gemini/config/skills", &context);
        let resolver = AgentEnvironmentResolver::from_environment(context.clone());
        let initial = resolver
            .resolve_registry(&registry, Some(&project.to_string_lossy()))
            .await
            .unwrap();
        for agent in initial.agents.values() {
            assert_eq!(
                agent.global.private_path.as_deref(),
                Some(expected.as_str())
            );
            assert_eq!(agent.global.read_paths, std::slice::from_ref(&expected));
            assert!(!agent.global.reads_standard);
            assert!(agent.project.reads_standard);
            assert_eq!(agent.detection, super::DetectionState::NotDetected);
        }
        fs::create_dir_all(home.join(".gemini/antigravity/skills")).unwrap();
        fs::create_dir_all(home.join(".gemini/skills")).unwrap();
        let resolver = AgentEnvironmentResolver::from_environment(context);
        let resolved = resolver
            .resolve_registry(&registry, Some(&project.to_string_lossy()))
            .await
            .unwrap();
        let ide = &resolved.agents[&AgentId::parse("antigravity").unwrap()];
        let cli = &resolved.agents[&AgentId::parse("antigravity-cli").unwrap()];
        assert_eq!(ide.definition.display_name, "Antigravity IDE");
        assert_eq!(ide.detection, super::DetectionState::Detected);
        assert_eq!(cli.detection, super::DetectionState::NotDetected);
        assert_eq!(ide.global.read_paths.len(), 2);
        assert_eq!(cli.global.read_paths.len(), 2);
        assert!(ide
            .global
            .read_paths
            .iter()
            .any(|path| std::path::Path::new(path) == home.join(".gemini/antigravity/skills")));
        assert!(cli
            .global
            .read_paths
            .iter()
            .any(|path| std::path::Path::new(path) == home.join(".gemini/skills")));
        assert!(!cli
            .global
            .read_paths
            .iter()
            .any(|path| std::path::Path::new(path) == home.join(".gemini/antigravity-cli/skills")));
    }

    #[tokio::test]
    async fn resolves_scope_locations_independently_for_each_definition() {
        let definitions = vec![
            definition(
                "global-standard-project-private",
                scope(true, true, None),
                scope(true, false, Some(PathSpec::project(".private/skills"))),
                vec![PathSpec::home(".one")],
            ),
            definition(
                "global-private-project-both",
                scope(true, false, Some(PathSpec::home(".two/skills"))),
                scope(true, true, Some(PathSpec::project(".two/skills"))),
                vec![PathSpec::home(".two")],
            ),
            definition(
                "global-both-project-standard",
                scope(true, true, Some(PathSpec::home(".three/skills"))),
                scope(true, true, None),
                vec![PathSpec::home(".three")],
            ),
        ];
        let snapshot = registry("registry-1", definitions);
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        let resolved = resolver
            .resolve_registry(&snapshot, Some("/work/app"))
            .await
            .expect("resolve registry");

        let first = resolved
            .agents
            .get(&AgentId::parse("global-standard-project-private").unwrap())
            .unwrap();
        assert_eq!(first.global.read_paths, vec!["/home/alice/.agents/skills"]);
        assert_eq!(first.project.read_paths, vec!["/work/app/.private/skills"]);

        let second = resolved
            .agents
            .get(&AgentId::parse("global-private-project-both").unwrap())
            .unwrap();
        assert_eq!(second.global.read_paths, vec!["/home/alice/.two/skills"]);
        assert_eq!(
            second.project.read_paths,
            vec!["/work/app/.agents/skills", "/work/app/.two/skills"]
        );

        let third = resolved
            .agents
            .get(&AgentId::parse("global-both-project-standard").unwrap())
            .unwrap();
        assert_eq!(
            third.global.read_paths,
            vec!["/home/alice/.agents/skills", "/home/alice/.three/skills"]
        );
        assert_eq!(third.project.read_paths, vec!["/work/app/.agents/skills"]);
    }

    #[tokio::test]
    async fn disabled_scope_is_not_resolved_or_queried() {
        let snapshot = registry(
            "registry-1",
            vec![definition(
                "disabled-global",
                scope(false, true, Some(PathSpec::home("disabled/skills"))),
                scope(true, true, None),
                vec![PathSpec::home(".detected")],
            )],
        );
        let (resolver, calls) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        let resolved = resolver
            .resolve_registry(&snapshot, Some("/work/app"))
            .await
            .expect("resolve registry");
        let agent = resolved.agents.values().next().unwrap();

        assert!(!agent.global.enabled);
        assert!(agent.global.standard_path.is_none());
        assert!(agent.global.private_path.is_none());
        assert!(agent.global.read_paths.is_empty());
        assert!(!calls.lock().unwrap()[0]
            .iter()
            .any(|path| path.contains("disabled")));
    }

    #[tokio::test]
    async fn any_path_exists_is_shared_by_builtin_and_custom_definitions() {
        let snapshot = registry(
            "registry-1",
            vec![
                definition(
                    "detected",
                    scope(true, true, None),
                    scope(false, false, None),
                    vec![PathSpec::home(".missing"), PathSpec::home(".present")],
                ),
                definition(
                    "not-detected",
                    scope(true, true, None),
                    scope(false, false, None),
                    vec![PathSpec::home(".absent")],
                ),
            ],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            ["/home/alice/.present"],
        );

        let resolved = resolver
            .resolve_registry(&snapshot, None)
            .await
            .expect("resolve registry");

        assert_eq!(
            resolved.agents[&AgentId::parse("detected").unwrap()].detection,
            super::DetectionState::Detected
        );
        assert_eq!(
            resolved.agents[&AgentId::parse("not-detected").unwrap()].detection,
            super::DetectionState::NotDetected
        );
    }

    #[tokio::test]
    async fn project_only_detection_requires_project_context() {
        let registry = registry(
            "registry-1",
            vec![definition(
                "project-agent",
                scope(false, false, None),
                scope(false, false, None),
                vec![PathSpec::project(".my-agent")],
            )],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        let runtime = resolver.resolve_registry(&registry, None).await.unwrap();
        let agent = runtime
            .agents
            .get(&AgentId::parse("project-agent").unwrap())
            .unwrap();

        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert_eq!(
            agent.detection_reason,
            Some(super::DetectionReason::ProjectContextRequired)
        );
    }

    #[tokio::test]
    async fn project_only_detection_requires_project_context_when_environment_is_unavailable() {
        let registry = registry(
            "registry-1",
            vec![definition(
                "project-agent",
                scope(false, false, None),
                scope(false, false, None),
                vec![PathSpec::project(".my-agent")],
            )],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Unavailable,
                "environment-1",
            ),
            [],
        );

        let runtime = resolver.resolve_registry(&registry, None).await.unwrap();
        let agent = runtime
            .agents
            .get(&AgentId::parse("project-agent").unwrap())
            .unwrap();

        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert_eq!(
            agent.detection_reason,
            Some(super::DetectionReason::ProjectContextRequired)
        );
    }

    #[tokio::test]
    async fn persisted_project_detection_is_resolved_from_the_current_context() {
        let temporary = tempdir().expect("temporary repository directory");
        let repository = CustomAgentRepository::new(temporary.path().join("custom-agents.json"));
        let definition = CustomAgentDefinition {
            id: AgentId::parse("persisted-project-agent").unwrap(),
            display_name: "Persisted Project Agent".to_string(),
            global: CustomScopeDefinition {
                enabled: true,
                location: ScopeLocation::Standard,
                private_path: None,
            },
            project: CustomScopeDefinition {
                enabled: true,
                location: ScopeLocation::Standard,
                private_path: None,
            },
            detection_paths: vec![CustomPathSpec::based(
                CustomPathBase::Project,
                ".persisted-agent",
            )],
        };
        repository.upsert(definition).expect("persist definition");

        let persisted: serde_json::Value = serde_json::from_slice(
            &fs::read(repository.path()).expect("read persisted definition"),
        )
        .expect("parse persisted definition");
        let record = persisted["agents"][0]
            .as_object()
            .expect("persisted declaration");
        assert!(record.contains_key("detectionPaths"));
        assert!(!record.contains_key("detection"));
        assert!(!record.contains_key("detectionReason"));
        assert!(!record.contains_key("resolvedPath"));
        assert!(!persisted.to_string().contains("/work/persisted"));

        let loaded = repository.load().expect("load persisted definition");
        let runtime_definition = loaded
            .valid_records()
            .next()
            .expect("valid persisted definition")
            .0
            .normalize()
            .expect("normalize persisted definition");
        let snapshot = registry("registry-1", vec![runtime_definition]);
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            ["/work/persisted/.persisted-agent"],
        );

        let without_project = resolver
            .resolve_registry(&snapshot, None)
            .await
            .expect("resolve without project");
        let without_project_agent = without_project
            .agents
            .get(&AgentId::parse("persisted-project-agent").unwrap())
            .unwrap();
        assert_eq!(
            without_project_agent.detection,
            super::DetectionState::Indeterminate
        );
        assert_eq!(
            without_project_agent.detection_reason,
            Some(super::DetectionReason::ProjectContextRequired)
        );
        assert_eq!(
            without_project_agent.global.standard_path.as_deref(),
            Some("/home/alice/.agents/skills")
        );
        assert!(without_project_agent.project.standard_path.is_none());

        let with_project = resolver
            .resolve_registry(&snapshot, Some("/work/persisted"))
            .await
            .expect("resolve with project");
        let with_project_agent = with_project
            .agents
            .get(&AgentId::parse("persisted-project-agent").unwrap())
            .unwrap();
        assert_eq!(
            with_project_agent.detection,
            super::DetectionState::Detected
        );
        assert_eq!(with_project_agent.detection_reason, None);
        assert_eq!(
            with_project_agent.project.standard_path.as_deref(),
            Some("/work/persisted/.agents/skills")
        );
    }

    #[tokio::test]
    async fn project_only_detection_is_detected_when_project_candidate_exists() {
        let registry = registry(
            "registry-1",
            vec![definition(
                "project-agent",
                scope(false, false, None),
                scope(false, false, None),
                vec![PathSpec::project(".my-agent")],
            )],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            ["/work/app/.my-agent"],
        );

        let runtime = resolver
            .resolve_registry(&registry, Some("/work/app"))
            .await
            .unwrap();
        let agent = runtime
            .agents
            .get(&AgentId::parse("project-agent").unwrap())
            .unwrap();

        assert_eq!(agent.detection, super::DetectionState::Detected);
        assert_eq!(agent.detection_reason, None);
    }

    #[tokio::test]
    async fn mixed_project_and_home_detection_remains_indeterminate_without_project_context() {
        let registry = registry(
            "registry-1",
            vec![definition(
                "mixed-agent",
                scope(false, false, None),
                scope(false, false, None),
                vec![
                    PathSpec::project(".my-agent"),
                    PathSpec::home(".mixed-agent"),
                ],
            )],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        let runtime = resolver.resolve_registry(&registry, None).await.unwrap();
        let agent = runtime
            .agents
            .get(&AgentId::parse("mixed-agent").unwrap())
            .unwrap();

        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert_eq!(
            agent.detection_reason,
            Some(super::DetectionReason::ProjectContextRequired)
        );
    }

    #[tokio::test]
    async fn mixed_project_and_home_detection_is_detected_when_home_exists_without_project_context()
    {
        let registry = registry(
            "registry-1",
            vec![definition(
                "mixed-agent",
                scope(false, false, None),
                scope(false, false, None),
                vec![
                    PathSpec::project(".my-agent"),
                    PathSpec::home(".mixed-agent"),
                ],
            )],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            ["/home/alice/.mixed-agent"],
        );

        let runtime = resolver.resolve_registry(&registry, None).await.unwrap();
        let agent = runtime
            .agents
            .get(&AgentId::parse("mixed-agent").unwrap())
            .unwrap();

        assert_eq!(agent.detection, super::DetectionState::Detected);
        assert_eq!(agent.detection_reason, None);
    }

    #[tokio::test]
    async fn first_existing_detection_skips_project_candidates_without_project_context() {
        let registry = registry(
            "registry-1",
            vec![definition(
                "first-existing-agent",
                scope(false, false, None),
                scope(false, false, None),
                vec![PathSpec::FirstExisting {
                    candidates: vec![PathSpec::project(".my-agent")],
                    fallback: Box::new(PathSpec::home(".fallback-agent")),
                }],
            )],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        let runtime = resolver.resolve_registry(&registry, None).await.unwrap();
        let agent = runtime
            .agents
            .get(&AgentId::parse("first-existing-agent").unwrap())
            .unwrap();

        assert_eq!(agent.detection, super::DetectionState::NotDetected);
        assert_eq!(agent.detection_reason, None);
    }

    #[tokio::test]
    async fn any_path_exists_is_indeterminate_for_inaccessible_and_missing_paths() {
        let (detection, reason) = resolve_detection_with_metadata(
            vec![PathSpec::home(".inaccessible"), PathSpec::home(".missing")],
            [("/home/alice/.inaccessible", PathEntryKind::Inaccessible)],
        )
        .await;

        assert_eq!(detection, super::DetectionState::Indeterminate);
        assert_eq!(reason, Some(super::DetectionReason::EnvironmentUnavailable));
    }

    #[tokio::test]
    async fn any_path_exists_is_indeterminate_for_fail_closed_first_existing_and_missing_path() {
        let (detection, reason) = resolve_detection_with_metadata(
            vec![
                PathSpec::FirstExisting {
                    candidates: vec![PathSpec::home(".inaccessible-candidate")],
                    fallback: Box::new(PathSpec::home(".present-fallback")),
                },
                PathSpec::home(".missing"),
            ],
            [
                (
                    "/home/alice/.inaccessible-candidate",
                    PathEntryKind::Inaccessible,
                ),
                ("/home/alice/.present-fallback", PathEntryKind::Directory),
            ],
        )
        .await;

        assert_eq!(detection, super::DetectionState::Indeterminate);
        assert_eq!(reason, Some(super::DetectionReason::EnvironmentUnavailable));
    }

    #[tokio::test]
    async fn any_path_exists_is_not_detected_when_every_path_is_missing() {
        let (detection, reason) = resolve_detection_with_metadata(
            vec![
                PathSpec::home(".missing-one"),
                PathSpec::home(".missing-two"),
            ],
            [],
        )
        .await;

        assert_eq!(detection, super::DetectionState::NotDetected);
        assert_eq!(reason, None);
    }

    #[tokio::test]
    async fn any_path_exists_is_detected_for_inaccessible_and_present_paths() {
        let (detection, reason) = resolve_detection_with_metadata(
            vec![PathSpec::home(".inaccessible"), PathSpec::home(".present")],
            [
                ("/home/alice/.inaccessible", PathEntryKind::Inaccessible),
                ("/home/alice/.present", PathEntryKind::Directory),
            ],
        )
        .await;

        assert_eq!(detection, super::DetectionState::Detected);
        assert_eq!(reason, None);
    }

    #[tokio::test]
    async fn matching_absolute_paths_resolve_for_wsl_detection_and_global_private_scope() {
        let snapshot = registry(
            "registry-1",
            vec![definition(
                "absolute-agent",
                scope(
                    true,
                    false,
                    Some(PathSpec::absolute("/opt/absolute-agent/skills")),
                ),
                scope(false, false, None),
                vec![PathSpec::absolute("/opt/absolute-agent")],
            )],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                },
                EnvironmentStatus::Available,
                "environment-1",
            ),
            ["/opt/absolute-agent", "/opt/absolute-agent/skills"],
        );

        let resolved = resolver
            .resolve_registry(&snapshot, None)
            .await
            .expect("resolve registry");
        let agent = resolved.agents.values().next().unwrap();

        assert_eq!(agent.detection, super::DetectionState::Detected);
        assert_eq!(
            agent.global.private_path.as_deref(),
            Some("/opt/absolute-agent/skills")
        );
        assert_eq!(
            agent.global.private_presence,
            Some(DirectoryPresenceState::Present)
        );
    }

    #[tokio::test]
    async fn incompatible_absolute_paths_fail_closed_per_environment() {
        let snapshot = registry(
            "registry-1",
            vec![
                definition(
                    "windows-only-agent",
                    scope(
                        true,
                        false,
                        Some(PathSpec::absolute("C:/Users/alice/.agent/skills")),
                    ),
                    scope(false, false, None),
                    vec![PathSpec::absolute("C:/Users/alice/.agent")],
                ),
                definition(
                    "unc-only-agent",
                    scope(
                        true,
                        false,
                        Some(PathSpec::absolute("//server/share/agent/skills")),
                    ),
                    scope(false, false, None),
                    vec![PathSpec::absolute("//server/share/agent")],
                ),
            ],
        );
        let (resolver, calls) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Wsl {
                    distro_name: "Ubuntu".to_string(),
                },
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        let resolved = resolver
            .resolve_registry(&snapshot, None)
            .await
            .expect("resolve registry");
        let agent = &resolved.agents[&AgentId::parse("windows-only-agent").unwrap()];
        let unc_agent = &resolved.agents[&AgentId::parse("unc-only-agent").unwrap()];

        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert!(agent.global.private_path.is_none());
        assert_eq!(
            agent.global.private_presence,
            Some(DirectoryPresenceState::UnsafePath)
        );
        assert!(!calls.lock().unwrap()[0]
            .iter()
            .any(|path| path.starts_with("C:")));
        assert_eq!(unc_agent.detection, super::DetectionState::Indeterminate);
        assert!(unc_agent.global.private_path.is_none());
        assert!(!calls.lock().unwrap()[0]
            .iter()
            .any(|path| path.starts_with("//server")));
    }

    #[tokio::test]
    async fn unavailable_environment_returns_indeterminate_states_without_querying() {
        let snapshot = registry(
            "registry-1",
            vec![definition(
                "offline-agent",
                scope(true, true, Some(PathSpec::home(".offline/skills"))),
                scope(true, true, None),
                vec![PathSpec::home(".offline")],
            )],
        );
        let (resolver, calls) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Wsl {
                    distro_name: "Offline".to_string(),
                },
                EnvironmentStatus::Unavailable,
                "environment-1",
            ),
            [],
        );

        let resolved = resolver
            .resolve_registry(&snapshot, Some("/work/app"))
            .await
            .expect("resolve unavailable registry");
        let agent = resolved.agents.values().next().unwrap();

        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert_eq!(
            agent.global.standard_presence,
            Some(DirectoryPresenceState::EnvironmentUnavailable)
        );
        assert_eq!(
            agent.project.standard_presence,
            Some(DirectoryPresenceState::EnvironmentUnavailable)
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn batch_query_deduplicates_paths_across_agents_and_scopes() {
        let definitions = ["one", "two"]
            .into_iter()
            .map(|id| {
                definition(
                    id,
                    scope(true, true, None),
                    scope(true, true, None),
                    vec![PathSpec::home(".shared-detection")],
                )
            })
            .collect();
        let snapshot = registry("registry-1", definitions);
        let (resolver, calls) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        resolver
            .resolve_registry(&snapshot, Some("/work/app"))
            .await
            .expect("resolve registry");

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let paths = &calls[0];
        assert_eq!(paths.len(), paths.iter().collect::<BTreeSet<_>>().len());
        assert_eq!(
            paths
                .iter()
                .filter(|path| path.as_str() == "/home/alice/.agents/skills")
                .count(),
            1
        );
        assert_eq!(
            paths
                .iter()
                .filter(|path| path.as_str() == "/work/app/.agents/skills")
                .count(),
            1
        );
        assert_eq!(
            paths
                .iter()
                .filter(|path| path.as_str() == "/home/alice/.shared-detection")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn cache_is_reused_until_registry_or_environment_revision_changes() {
        let definition = definition(
            "cached-agent",
            scope(true, true, None),
            scope(false, false, None),
            vec![PathSpec::home(".cached")],
        );
        let first = registry("registry-1", vec![definition.clone()]);
        let second = registry("registry-2", vec![definition.clone()]);
        let (mut resolver, calls) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        resolver.resolve_registry(&first, None).await.unwrap();
        resolver.resolve_registry(&first, None).await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);

        resolver.resolve_registry(&second, None).await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 2);

        resolver.invalidate_cache();
        resolver.resolve_registry(&second, None).await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 3);

        resolver.replace_environment_context(runtime_context(
            EnvironmentRef::Native,
            EnvironmentStatus::Available,
            "environment-2",
        ));
        resolver.resolve_registry(&second, None).await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn wsl_environment_variable_path_uses_the_session_value() {
        let environment_path = PathSpec::EnvironmentVariable {
            name: "GROK_HOME".to_string(),
            relative_path: "skills".to_string(),
            fallback: Box::new(PathSpec::home(".grok/skills")),
        };
        let snapshot = registry(
            "registry-1",
            vec![definition(
                "grok",
                scope(true, true, Some(environment_path)),
                scope(false, false, None),
                vec![PathSpec::EnvironmentVariable {
                    name: "GROK_HOME".to_string(),
                    relative_path: String::new(),
                    fallback: Box::new(PathSpec::home(".grok")),
                }],
            )],
        );
        let mut context = runtime_context(
            EnvironmentRef::Wsl {
                distro_name: "Ubuntu".to_string(),
            },
            EnvironmentStatus::Available,
            "environment-1",
        );
        context
            .environment_variables
            .insert("GROK_HOME".to_string(), "/opt/grok".to_string());
        let (resolver, _) = resolver_with_present_paths(context, ["/opt/grok", "/opt/grok/skills"]);

        let resolved = resolver.resolve_registry(&snapshot, None).await.unwrap();
        let grok = &resolved.agents[&AgentId::parse("grok").unwrap()];

        assert_eq!(
            grok.global.private_path.as_deref(),
            Some("/opt/grok/skills")
        );
        assert_eq!(grok.detection, super::DetectionState::Detected);
    }

    #[tokio::test]
    async fn first_existing_uses_the_first_present_candidate_and_stable_fallback() {
        let snapshot = registry(
            "registry-1",
            vec![
                definition(
                    "candidate-agent",
                    scope(
                        true,
                        false,
                        Some(PathSpec::FirstExisting {
                            candidates: vec![
                                PathSpec::home(".old-one/skills"),
                                PathSpec::home(".old-two/skills"),
                            ],
                            fallback: Box::new(PathSpec::home(".new/skills")),
                        }),
                    ),
                    scope(false, false, None),
                    vec![PathSpec::home(".candidate")],
                ),
                definition(
                    "fallback-agent",
                    scope(
                        true,
                        false,
                        Some(PathSpec::FirstExisting {
                            candidates: vec![PathSpec::home(".missing/skills")],
                            fallback: Box::new(PathSpec::home(".fallback/skills")),
                        }),
                    ),
                    scope(false, false, None),
                    vec![PathSpec::home(".fallback-agent")],
                ),
                definition(
                    "environment-fallback-agent",
                    scope(
                        true,
                        false,
                        Some(PathSpec::EnvironmentVariable {
                            name: "MISSING_AGENT_HOME".to_string(),
                            relative_path: "skills".to_string(),
                            fallback: Box::new(PathSpec::FirstExisting {
                                candidates: vec![PathSpec::home(".env-old/skills")],
                                fallback: Box::new(PathSpec::home(".env-new/skills")),
                            }),
                        }),
                    ),
                    scope(false, false, None),
                    vec![PathSpec::home(".environment-fallback-agent")],
                ),
            ],
        );
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            ["/home/alice/.old-two/skills", "/home/alice/.env-old/skills"],
        );

        let resolved = resolver.resolve_registry(&snapshot, None).await.unwrap();

        assert_eq!(
            resolved.agents[&AgentId::parse("candidate-agent").unwrap()]
                .global
                .private_path
                .as_deref(),
            Some("/home/alice/.old-two/skills")
        );
        assert_eq!(
            resolved.agents[&AgentId::parse("fallback-agent").unwrap()]
                .global
                .private_path
                .as_deref(),
            Some("/home/alice/.fallback/skills")
        );
        assert_eq!(
            resolved.agents[&AgentId::parse("environment-fallback-agent").unwrap()]
                .global
                .private_path
                .as_deref(),
            Some("/home/alice/.env-old/skills")
        );
    }

    #[tokio::test]
    async fn reports_present_legacy_paths_without_using_them_as_current_read_paths() {
        let mut legacy_agent = definition(
            "legacy-agent",
            scope(true, true, None),
            scope(false, false, None),
            vec![PathSpec::home(".legacy-agent")],
        );
        legacy_agent.legacy_paths.push(LegacyPath {
            scope: LegacyPathScope::Global,
            path: PathSpec::home(".legacy-agent/old-skills"),
            behavior: LegacyPathBehavior::OfferMigration,
            migration_target: LegacyMigrationTarget::StandardCanonical,
        });
        let snapshot = registry("registry-1", vec![legacy_agent]);
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            ["/home/alice/.legacy-agent/old-skills"],
        );

        let resolved = resolver.resolve_registry(&snapshot, None).await.unwrap();
        let global = &resolved.agents[&AgentId::parse("legacy-agent").unwrap()].global;

        assert_eq!(global.read_paths, vec!["/home/alice/.agents/skills"]);
        assert_eq!(global.legacy_paths.len(), 1);
        assert_eq!(
            global.legacy_paths[0].path.as_deref(),
            Some("/home/alice/.legacy-agent/old-skills")
        );
        assert_eq!(
            global.legacy_paths[0].presence,
            DirectoryPresenceState::LegacyPath
        );
    }

    #[tokio::test]
    async fn first_existing_skips_a_conflicting_file_candidate() {
        let snapshot = registry(
            "registry-1",
            vec![definition(
                "first-directory-agent",
                scope(
                    true,
                    false,
                    Some(PathSpec::FirstExisting {
                        candidates: vec![
                            PathSpec::home(".file-candidate"),
                            PathSpec::home(".directory-candidate"),
                        ],
                        fallback: Box::new(PathSpec::home(".fallback-candidate")),
                    }),
                ),
                scope(false, false, None),
                vec![PathSpec::home(".first-directory-agent")],
            )],
        );
        let resolver = AgentEnvironmentResolver::with_metadata_query(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            |queries| {
                Ok(queries
                    .iter()
                    .map(|query| {
                        let entry_kind = match query.path.as_str() {
                            "/home/alice/.file-candidate" => PathEntryKind::Other,
                            "/home/alice/.directory-candidate" => PathEntryKind::Directory,
                            _ => PathEntryKind::Missing,
                        };
                        (
                            query.path.clone(),
                            PathMetadata {
                                entry_kind,
                                eve_package: None,
                            },
                        )
                    })
                    .collect())
            },
        );

        let resolved = resolver.resolve_registry(&snapshot, None).await.unwrap();

        assert_eq!(
            resolved.agents[&AgentId::parse("first-directory-agent").unwrap()]
                .global
                .private_path
                .as_deref(),
            Some("/home/alice/.directory-candidate")
        );
    }

    #[tokio::test]
    async fn first_existing_stops_on_inaccessible_or_unknown_candidates() {
        let snapshot = registry(
            "registry-1",
            vec![
                definition(
                    "inaccessible-candidate-agent",
                    scope(
                        true,
                        false,
                        Some(PathSpec::FirstExisting {
                            candidates: vec![
                                PathSpec::home(".inaccessible-candidate"),
                                PathSpec::home(".later-directory"),
                            ],
                            fallback: Box::new(PathSpec::home(".fallback-directory")),
                        }),
                    ),
                    scope(false, false, None),
                    vec![PathSpec::home(".inaccessible-agent")],
                ),
                definition(
                    "unknown-candidate-agent",
                    scope(
                        true,
                        false,
                        Some(PathSpec::FirstExisting {
                            candidates: vec![
                                PathSpec::home(".unknown-candidate"),
                                PathSpec::home(".later-directory"),
                            ],
                            fallback: Box::new(PathSpec::home(".fallback-directory")),
                        }),
                    ),
                    scope(false, false, None),
                    vec![PathSpec::home(".unknown-agent")],
                ),
            ],
        );
        let resolver = AgentEnvironmentResolver::with_metadata_query(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            |queries| {
                Ok(queries
                    .iter()
                    .filter_map(|query| {
                        if query.path == "/home/alice/.unknown-candidate" {
                            return None;
                        }
                        let entry_kind = match query.path.as_str() {
                            "/home/alice/.inaccessible-candidate" => PathEntryKind::Inaccessible,
                            "/home/alice/.later-directory" | "/home/alice/.fallback-directory" => {
                                PathEntryKind::Directory
                            }
                            _ => PathEntryKind::Missing,
                        };
                        Some((
                            query.path.clone(),
                            PathMetadata {
                                entry_kind,
                                eve_package: None,
                            },
                        ))
                    })
                    .collect())
            },
        );

        let resolved = resolver.resolve_registry(&snapshot, None).await.unwrap();
        let inaccessible =
            &resolved.agents[&AgentId::parse("inaccessible-candidate-agent").unwrap()].global;
        let unknown = &resolved.agents[&AgentId::parse("unknown-candidate-agent").unwrap()].global;

        assert!(inaccessible.private_path.is_none());
        assert!(inaccessible.read_paths.is_empty());
        assert_eq!(
            inaccessible.private_presence,
            Some(DirectoryPresenceState::EnvironmentUnavailable)
        );
        assert!(unknown.private_path.is_none());
        assert!(unknown.read_paths.is_empty());
        assert_eq!(
            unknown.private_presence,
            Some(DirectoryPresenceState::EnvironmentUnavailable)
        );
    }

    #[tokio::test]
    async fn environment_unavailable_during_batch_becomes_indeterminate_snapshot() {
        let environment = EnvironmentRef::Wsl {
            distro_name: "Ubuntu".to_string(),
        };
        let snapshot = registry(
            "registry-1",
            vec![definition(
                "disconnecting-agent",
                scope(true, true, None),
                scope(false, false, None),
                vec![PathSpec::home(".disconnecting")],
            )],
        );
        let resolver = AgentEnvironmentResolver::with_metadata_query(
            runtime_context(
                environment.clone(),
                EnvironmentStatus::Available,
                "environment-1",
            ),
            move |_| {
                Err(crate::error::AppError::EnvironmentUnavailable {
                    environment: environment.clone(),
                    message: "disconnected".to_string(),
                })
            },
        );

        let resolved = resolver.resolve_registry(&snapshot, None).await.unwrap();
        let agent = &resolved.agents[&AgentId::parse("disconnecting-agent").unwrap()];

        assert_eq!(resolved.availability, EnvironmentStatus::Unavailable);
        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert_eq!(
            agent.detection_reason,
            Some(super::DetectionReason::EnvironmentUnavailable)
        );
        assert_eq!(
            agent.global.standard_presence,
            Some(DirectoryPresenceState::EnvironmentUnavailable)
        );
    }

    #[tokio::test]
    async fn eve_detection_requires_project_context() {
        let mut eve = definition(
            "eve",
            scope(false, false, None),
            scope(true, false, Some(PathSpec::project("agent/skills"))),
            vec![PathSpec::home("unused")],
        );
        eve.source = AgentSource::Builtin;
        eve.detection = DetectionSpec::AnyPathExists {
            paths: vec![
                PathSpec::project("agent"),
                PathSpec::project("package.json"),
            ],
        };
        eve.adapter = AgentAdapter::Eve;
        let snapshot = registry("registry-1", vec![eve]);
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            [],
        );

        let resolved = resolver.resolve_registry(&snapshot, None).await.unwrap();
        let agent = &resolved.agents[&AgentId::parse("eve").unwrap()];

        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert_eq!(
            agent.detection_reason,
            Some(super::DetectionReason::ProjectContextRequired)
        );
    }

    #[tokio::test]
    async fn eve_detection_requires_project_context_when_environment_is_unavailable() {
        let mut eve = definition(
            "eve",
            scope(false, false, None),
            scope(true, false, Some(PathSpec::project("agent/skills"))),
            vec![PathSpec::home("unused")],
        );
        eve.source = AgentSource::Builtin;
        eve.detection = DetectionSpec::AnyPathExists {
            paths: vec![
                PathSpec::project("agent"),
                PathSpec::project("package.json"),
            ],
        };
        eve.adapter = AgentAdapter::Eve;
        let snapshot = registry("registry-1", vec![eve]);
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Unavailable,
                "environment-1",
            ),
            [],
        );

        let resolved = resolver.resolve_registry(&snapshot, None).await.unwrap();
        let agent = &resolved.agents[&AgentId::parse("eve").unwrap()];

        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert_eq!(
            agent.detection_reason,
            Some(super::DetectionReason::ProjectContextRequired)
        );
    }

    #[tokio::test]
    async fn eve_detection_with_project_context_reports_environment_unavailable() {
        let mut eve = definition(
            "eve",
            scope(false, false, None),
            scope(true, false, Some(PathSpec::project("agent/skills"))),
            vec![PathSpec::home("unused")],
        );
        eve.source = AgentSource::Builtin;
        eve.detection = DetectionSpec::AnyPathExists {
            paths: vec![
                PathSpec::project("agent"),
                PathSpec::project("package.json"),
            ],
        };
        eve.adapter = AgentAdapter::Eve;
        let snapshot = registry("registry-1", vec![eve]);
        let (resolver, _) = resolver_with_present_paths(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Unavailable,
                "environment-1",
            ),
            [],
        );

        let resolved = resolver
            .resolve_registry(&snapshot, Some("/work/app"))
            .await
            .unwrap();
        let agent = &resolved.agents[&AgentId::parse("eve").unwrap()];

        assert_eq!(agent.detection, super::DetectionState::Indeterminate);
        assert_eq!(
            agent.detection_reason,
            Some(super::DetectionReason::EnvironmentUnavailable)
        );
    }

    #[tokio::test]
    async fn eve_adapter_reuses_the_batch_for_project_package_detection() {
        let mut eve = definition(
            "eve",
            scope(false, false, None),
            scope(true, false, Some(PathSpec::project("agent/skills"))),
            vec![PathSpec::home("unused")],
        );
        eve.source = AgentSource::Builtin;
        eve.detection = DetectionSpec::AnyPathExists {
            paths: vec![
                PathSpec::project("agent"),
                PathSpec::project("package.json"),
            ],
        };
        eve.adapter = AgentAdapter::Eve;
        let snapshot = registry("registry-1", vec![eve]);
        let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let recorded_calls = Arc::clone(&calls);
        let resolver = AgentEnvironmentResolver::with_metadata_query(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            move |queries| {
                recorded_calls
                    .lock()
                    .unwrap()
                    .push(queries.iter().map(|query| query.path.clone()).collect());
                Ok(queries
                    .iter()
                    .map(|query| {
                        let metadata = if query.path == "/work/app/package.json" {
                            PathMetadata {
                                entry_kind: PathEntryKind::Other,
                                eve_package: Some(true),
                            }
                        } else if query.path == "/work/app/agent" {
                            PathMetadata {
                                entry_kind: PathEntryKind::Directory,
                                eve_package: None,
                            }
                        } else {
                            PathMetadata {
                                entry_kind: PathEntryKind::Missing,
                                eve_package: None,
                            }
                        };
                        (query.path.clone(), metadata)
                    })
                    .collect())
            },
        );

        let resolved = resolver
            .resolve_registry(&snapshot, Some("/work/app"))
            .await
            .unwrap();

        assert_eq!(
            resolved.agents[&AgentId::parse("eve").unwrap()].detection,
            super::DetectionState::Detected
        );
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(calls.lock().unwrap()[0]
            .iter()
            .any(|path| path == "/work/app/package.json"));
    }

    #[tokio::test]
    async fn eve_requires_agent_directory_or_directory_symlink() {
        let mut eve = definition(
            "eve",
            scope(false, false, None),
            scope(true, false, Some(PathSpec::project("agent/skills"))),
            vec![PathSpec::home("unused")],
        );
        eve.source = AgentSource::Builtin;
        eve.detection = DetectionSpec::AnyPathExists {
            paths: vec![
                PathSpec::project("agent"),
                PathSpec::project("package.json"),
            ],
        };
        eve.adapter = AgentAdapter::Eve;
        let snapshot = registry("registry-1", vec![eve]);
        let resolver = AgentEnvironmentResolver::with_metadata_query(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            |queries| {
                Ok(queries
                    .iter()
                    .map(|query| {
                        let metadata = if query.path.ends_with("/package.json") {
                            PathMetadata {
                                entry_kind: PathEntryKind::Other,
                                eve_package: Some(true),
                            }
                        } else if query.path == "/work/file/agent" {
                            PathMetadata {
                                entry_kind: PathEntryKind::Other,
                                eve_package: None,
                            }
                        } else if query.path == "/work/file-link/agent" {
                            PathMetadata {
                                entry_kind: PathEntryKind::SymlinkOther,
                                eve_package: None,
                            }
                        } else if query.path == "/work/directory-link/agent" {
                            PathMetadata {
                                entry_kind: PathEntryKind::SymlinkDirectory,
                                eve_package: None,
                            }
                        } else {
                            PathMetadata {
                                entry_kind: PathEntryKind::Missing,
                                eve_package: None,
                            }
                        };
                        (query.path.clone(), metadata)
                    })
                    .collect())
            },
        );

        let file = resolver
            .resolve_registry(&snapshot, Some("/work/file"))
            .await
            .unwrap();
        let file_link = resolver
            .resolve_registry(&snapshot, Some("/work/file-link"))
            .await
            .unwrap();
        let directory_link = resolver
            .resolve_registry(&snapshot, Some("/work/directory-link"))
            .await
            .unwrap();

        assert_eq!(
            file.agents[&AgentId::parse("eve").unwrap()].detection,
            super::DetectionState::NotDetected
        );
        assert_eq!(
            file_link.agents[&AgentId::parse("eve").unwrap()].detection,
            super::DetectionState::NotDetected
        );
        assert_eq!(
            directory_link.agents[&AgentId::parse("eve").unwrap()].detection,
            super::DetectionState::Detected
        );
    }

    #[tokio::test]
    async fn eve_package_inspection_distinguishes_empty_from_unreadable() {
        let mut eve = definition(
            "eve",
            scope(false, false, None),
            scope(true, false, Some(PathSpec::project("agent/skills"))),
            vec![PathSpec::home("unused")],
        );
        eve.source = AgentSource::Builtin;
        eve.detection = DetectionSpec::AnyPathExists {
            paths: vec![
                PathSpec::project("agent"),
                PathSpec::project("package.json"),
            ],
        };
        eve.adapter = AgentAdapter::Eve;
        let other = definition(
            "other-agent",
            scope(true, true, None),
            scope(false, false, None),
            vec![PathSpec::home(".other-agent")],
        );
        let snapshot = registry("registry-1", vec![eve, other]);
        let resolver = AgentEnvironmentResolver::with_metadata_query(
            runtime_context(
                EnvironmentRef::Native,
                EnvironmentStatus::Available,
                "environment-1",
            ),
            |queries| {
                Ok(queries
                    .iter()
                    .map(|query| {
                        let metadata = if query.path.ends_with("/agent")
                            || query.path == "/home/alice/.other-agent"
                        {
                            PathMetadata {
                                entry_kind: PathEntryKind::Directory,
                                eve_package: None,
                            }
                        } else if query.path == "/work/empty/package.json" {
                            PathMetadata {
                                entry_kind: PathEntryKind::Other,
                                eve_package: Some(false),
                            }
                        } else if query.path == "/work/unreadable/package.json" {
                            PathMetadata {
                                entry_kind: PathEntryKind::Other,
                                eve_package: None,
                            }
                        } else {
                            PathMetadata {
                                entry_kind: PathEntryKind::Missing,
                                eve_package: None,
                            }
                        };
                        (query.path.clone(), metadata)
                    })
                    .collect())
            },
        );

        let empty = resolver
            .resolve_registry(&snapshot, Some("/work/empty"))
            .await
            .unwrap();
        let unreadable = resolver
            .resolve_registry(&snapshot, Some("/work/unreadable"))
            .await
            .unwrap();

        assert_eq!(
            empty.agents[&AgentId::parse("eve").unwrap()].detection,
            super::DetectionState::NotDetected
        );
        assert_eq!(
            unreadable.agents[&AgentId::parse("eve").unwrap()].detection,
            super::DetectionState::Indeterminate
        );
        assert_eq!(
            empty.agents[&AgentId::parse("other-agent").unwrap()].detection,
            super::DetectionState::Detected
        );
        assert_eq!(
            unreadable.agents[&AgentId::parse("other-agent").unwrap()].detection,
            super::DetectionState::Detected
        );
    }

    #[test]
    fn worker_metadata_facts_keep_content_and_path_states_distinct() {
        let metadata = metadata_from_typed_facts(vec![
            PathMetadataFact {
                path: "/work/package.json".to_string(),
                kind: PathMetadataKind::Other,
                content: PathMetadataContent::Empty,
                truncated: false,
            },
            PathMetadataFact {
                path: "/home/alice/.other-agent".to_string(),
                kind: PathMetadataKind::Directory,
                content: PathMetadataContent::NotRequested,
                truncated: false,
            },
            PathMetadataFact {
                path: "/home/alice/.blocked".to_string(),
                kind: PathMetadataKind::Inaccessible,
                content: PathMetadataContent::Unreadable,
                truncated: false,
            },
        ])
        .expect("project Worker facts");

        assert_eq!(metadata["/work/package.json"].eve_package, Some(false));
        assert_eq!(
            metadata["/home/alice/.other-agent"].entry_kind,
            PathEntryKind::Directory
        );
        assert_eq!(
            metadata["/home/alice/.blocked"].entry_kind,
            PathEntryKind::Inaccessible
        );
        assert_eq!(metadata["/home/alice/.blocked"].eve_package, None);
    }
}
