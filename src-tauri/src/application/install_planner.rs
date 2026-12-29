use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::application::agent_selection::{
    build_agent_selection_catalog, resolve_agent_selection_submission, AgentSelectionCatalog,
    AgentSelectionResolution, DirectoryContentKind, DirectoryPlacementId,
    InstallAgentSelectionSnapshot, ResolvedAgentSelection,
};
use crate::application::install::{
    InstallFuture, InstallPlanner, InstallPreview, InstallPreviewOutcome, InstallRequest,
    InstallSkillPreview, RebuiltInstall,
};
use crate::application::installed_skill_resolver::{
    InstalledSkillResolver, ResolvedInstalledSkill, SkillDirectoryName,
};
#[cfg(test)]
use crate::application::library_candidates::EmptyLibraryCandidateSource;
use crate::application::library_candidates::{LibraryCandidateSnapshot, LibraryCandidateSource};
use crate::application::mutation::plan::{stable_digest, PreparedEntryAction, PreviewToken};
use crate::application::mutation::planning::{
    assemble_plan, issue_preview_token, MutationPlanDraft, MutationUnitDraft,
    PreparedMutationEntries, PreviewTokenDraft,
};
use crate::application::mutation::result::OperationErrorCode;
use crate::application::payload_session::{PayloadSessionManager, PinnedPayloadLease};
use crate::application::planning_facts::{ScopePlanningSnapshot, ScopePlanningSnapshotSource};
use crate::application::scope_skill_planning::{
    DirectContentIdentity, DirectPlacementChange, DirectSkillChangeRequest, LibraryElectionState,
    PreparedDirectVersion, ScopeSkillPlacementSet, ScopeSkillPlanner,
};
use crate::application::skill_changes::ValidatedSkillPayload;
use crate::application::skill_paths::SkillPathObserver;
use crate::core::lossless_lock::LockSchema;
use crate::core::skill_payload::{validate_manifest_for_target, TargetPathProfile};
use crate::environment::content_manifest::ContentManifestReader;
use crate::environment::planning::{ResolvedTargetFact, TargetEntryKind, TargetFactResolver};
use crate::environment::runtime::ExecutionBackend;
use crate::environment::types::same_environment_identity;
use crate::error::{AppError, SkillBlockReason};
use crate::models::InstallMode;
#[cfg(test)]
use crate::models::InstallTargetInfo;
use crate::storage::lock_plan::{LockEntryMutation, LockExpectedState, PreparedLockMutation};
use serde_json::{json, Value};

pub struct ConcreteInstallPlanner<F, T> {
    facts: F,
    targets: T,
    payloads: Arc<PayloadSessionManager>,
    now: Arc<dyn Fn() -> String + Send + Sync>,
    library_candidates: Arc<dyn LibraryCandidateSource>,
}

impl<F, T> ConcreteInstallPlanner<F, T> {
    pub fn new(
        facts: F,
        targets: T,
        payloads: Arc<PayloadSessionManager>,
        now: impl Fn() -> String + Send + Sync + 'static,
        library_candidates: Arc<dyn LibraryCandidateSource>,
    ) -> Self {
        Self {
            facts,
            targets,
            payloads,
            now: Arc::new(now),
            library_candidates,
        }
    }
}

impl<F, T> InstallPlanner for ConcreteInstallPlanner<F, T>
where
    F: ScopePlanningSnapshotSource,
    T: TargetFactResolver + ContentManifestReader,
{
    fn preview<'a>(
        &'a self,
        request: &'a InstallRequest,
        payloads: Vec<PinnedPayloadLease>,
    ) -> InstallFuture<'a, Result<InstallPreviewOutcome, AppError>> {
        Box::pin(async move {
            let (facts, payloads) = self.validate_inputs(request, payloads).await?;
            match self.plan(request, facts, payloads).await? {
                BuiltInstallOutcome::Ready(built) => Ok(InstallPreviewOutcome::Ready {
                    preview: built.into_preview(),
                }),
                BuiltInstallOutcome::SelectionStale(snapshot) => {
                    Ok(InstallPreviewOutcome::SelectionStale { snapshot })
                }
            }
        })
    }

    fn rebuild<'a>(
        &'a self,
        request: &'a InstallRequest,
        payloads: Vec<PinnedPayloadLease>,
    ) -> InstallFuture<'a, Result<RebuiltInstall, AppError>> {
        Box::pin(async move {
            let (facts, payloads) = self.validate_inputs(request, payloads).await?;
            self.require_redirect_confirmation(request, &payloads)?;
            match self.plan(request, facts, payloads).await? {
                BuiltInstallOutcome::Ready(built) => built.into_execution(),
                BuiltInstallOutcome::SelectionStale(_) => Err(AppError::StaleTarget),
            }
        })
    }
}

struct BuiltInstall {
    token: PreviewToken,
    items: Vec<InstallDecision>,
}

struct InstallDecision {
    preview: InstallSkillPreview,
    task: Result<MutationUnitDraft, AppError>,
    payload: PinnedPayloadLease,
    eve_payload: Option<PinnedPayloadLease>,
}

impl BuiltInstall {
    fn into_preview(self) -> InstallPreview {
        InstallPreview {
            token: self.token,
            skills: self.items.into_iter().map(|item| item.preview).collect(),
        }
    }

    fn into_execution(self) -> Result<RebuiltInstall, AppError> {
        let mut blocked = BTreeMap::new();
        let mut units = Vec::new();
        let mut payloads = BTreeMap::new();
        for (index, item) in self.items.into_iter().enumerate() {
            match item.task {
                Ok(unit) => {
                    units.push(unit);
                    for lease in std::iter::once(item.payload).chain(item.eve_payload) {
                        payloads.insert(lease.manifest().payload_id().clone(), lease);
                    }
                }
                Err(error) => {
                    blocked.insert(index, (item.preview.skill_name, error));
                }
            }
        }
        if units.is_empty() {
            return Err(blocked
                .into_values()
                .next()
                .map_or(AppError::StaleTarget, |(_, error)| error));
        }
        Ok(RebuiltInstall {
            token: self.token,
            plan: assemble_plan(MutationPlanDraft {
                kind: crate::core::mutation::MutationKind::Install,
                payloads,
                units,
            }),
            blocked,
        })
    }
}

enum BuiltInstallOutcome {
    Ready(BuiltInstall),
    SelectionStale(InstallAgentSelectionSnapshot),
}

struct SkillSeed {
    payload: ValidatedSkillPayload,
    eve_payload: Option<PinnedPayloadLease>,
    placements: Vec<InstallSkillPlacement>,
    other_legacy_owner: Option<String>,
}

struct InstallSkillPlacement {
    id: DirectoryPlacementId,
    fact: ResolvedTargetFact,
    content: DirectoryContentKind,
    direct: bool,
}

struct PendingInstallOption {
    id: DirectoryPlacementId,
    content: DirectoryContentKind,
    direct: bool,
}

impl<F, T> ConcreteInstallPlanner<F, T>
where
    F: ScopePlanningSnapshotSource,
    T: TargetFactResolver + ContentManifestReader,
{
    async fn validate_inputs(
        &self,
        request: &InstallRequest,
        payloads: Vec<PinnedPayloadLease>,
    ) -> Result<(ScopePlanningSnapshot, Vec<ValidatedSkillPayload>), AppError> {
        let facts = self.facts.snapshot(&request.context).await?;
        let payloads = validate_install_payloads(request, payloads).await?;
        validate_facts(request, &facts, &payloads)?;
        Ok((facts, payloads))
    }

    fn require_redirect_confirmation(
        &self,
        request: &InstallRequest,
        payloads: &[ValidatedSkillPayload],
    ) -> Result<(), AppError> {
        let uses_direct_download = payloads
            .iter()
            .any(|payload| payload.source().update.source_type == "download");
        if uses_direct_download && !request.acknowledge_redirect {
            let redirected_download_host = self
                .payloads
                .source_snapshot(&request.discovery_session)?
                .descriptor()
                .redirected_download_host
                .clone();
            if let Some(host) = redirected_download_host {
                return Err(AppError::DirectDownloadRedirectConfirmationRequired { host });
            }
        }
        Ok(())
    }

    async fn plan(
        &self,
        request: &InstallRequest,
        facts: ScopePlanningSnapshot,
        payloads: Vec<ValidatedSkillPayload>,
    ) -> Result<BuiltInstallOutcome, AppError> {
        let catalog = build_agent_selection_catalog(
            &request.context,
            &facts.agent_runtime,
            &facts.eve_targets,
            &facts.resolved_context.skill_root,
            &self.targets,
        )
        .await?;
        let selection =
            match resolve_agent_selection_submission(&catalog, &request.agent_selection)? {
                AgentSelectionResolution::Ready(selection) => selection,
                AgentSelectionResolution::Stale => {
                    return Ok(BuiltInstallOutcome::SelectionStale(
                        InstallAgentSelectionSnapshot {
                            selection: catalog.snapshot().clone(),
                            selection_history_warning: None,
                        },
                    ));
                }
            };
        let mut seeds = self.prepare_skills(&facts, payloads, &selection).await?;
        let directory_names = seeds
            .iter()
            .map(|seed| SkillDirectoryName::try_from(seed.payload.name()))
            .collect::<Result<Vec<_>, _>>()?;
        let library_candidate_sets = self
            .library_candidates
            .load_candidate_sets(&request.context, &directory_names)
            .await?;
        if library_candidate_sets.len() != seeds.len() {
            return Err(AppError::StaleTarget);
        }
        self.observe_placements(
            request,
            &facts,
            &catalog,
            &selection,
            &mut seeds,
            &directory_names,
        )
        .await?;
        self.verify_directories(&facts, &catalog, &seeds, &library_candidate_sets)
            .await?;
        validate_payload_targets(&seeds).await?;
        let installed = seeds
            .iter()
            .zip(&library_candidate_sets)
            .map(|(seed, libraries)| {
                let name = seed.payload.name();
                InstalledSkillResolver::resolve(name, &facts.lock_document)?.at_observed_targets(
                    &facts.lock_document,
                    seed.placements.iter().map(|entry| &entry.fact),
                    seed.other_legacy_owner.as_ref(),
                    |fact| {
                        libraries
                            .candidates()
                            .recognized()
                            .iter()
                            .any(|candidate| candidate.matches_target(fact))
                    },
                )
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        let candidate_digests = library_candidate_sets
            .iter()
            .map(library_snapshot_digest)
            .collect::<Result<Vec<_>, AppError>>()?;
        let observed_state_digest = stable_digest(&(
            facts.lock_document.version()?,
            installed
                .iter()
                .map(|skill| skill.records(&facts.lock_document))
                .collect::<Vec<_>>(),
            seeds
                .iter()
                .flat_map(|seed| {
                    seed.placements
                        .iter()
                        .map(|entry| (&entry.fact.key, &entry.fact.fingerprint))
                })
                .collect::<Vec<_>>(),
            candidate_digests,
        ))?;

        let mut items = Vec::with_capacity(seeds.len());
        for ((seed, libraries), installed) in seeds
            .into_iter()
            .zip(&library_candidate_sets)
            .zip(installed)
        {
            items.push(
                self.decide(request, &facts, &catalog, seed, libraries, installed)
                    .await?,
            );
        }
        let blocked = items
            .iter()
            .filter_map(|item| {
                item.task
                    .as_ref()
                    .err()
                    .map(|e| (&item.preview.skill_name, e))
            })
            .collect::<Vec<_>>();
        let token = issue_preview_token(PreviewTokenDraft {
            kind: crate::core::mutation::MutationKind::Install,
            request,
            revisions: facts.revisions,
            observed_state_digest: stable_digest(&(observed_state_digest, blocked))?,
            planner_contract_version: 4,
        })?;
        Ok(BuiltInstallOutcome::Ready(BuiltInstall { token, items }))
    }

    async fn prepare_skills(
        &self,
        facts: &ScopePlanningSnapshot,
        payloads: Vec<ValidatedSkillPayload>,
        selection: &ResolvedAgentSelection,
    ) -> Result<Vec<SkillSeed>, AppError> {
        let has_eve_targets = selection
            .selected_options()
            .iter()
            .any(|option| option.placement.content.uses_eve_payload());
        let collection = SkillPathObserver::resolve_installed_collection(
            &facts.resolved_context,
            &facts.revisions.environment,
        )?;
        let mut seeds = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let eve_payload = if has_eve_targets {
                let derived = crate::core::eve::derive_eve_skill_payload(payload.payload())?;
                Some(
                    self.payloads
                        .pin_derived_payload(payload.lease(), "eve", derived)
                        .await?,
                )
            } else {
                None
            };
            seeds.push(SkillSeed {
                payload,
                eve_payload,
                placements: Vec::new(),
                other_legacy_owner: None,
            });
        }
        let prepared_targets = SkillPathObserver::resolve_install_targets(
            &self.targets,
            &collection,
            seeds
                .iter()
                .map(|seed| seed.payload.name().to_string())
                .collect(),
            facts.lock_document.skills().keys().cloned(),
            None,
        )
        .await?;
        if prepared_targets.len() != seeds.len() {
            return Err(AppError::StaleTarget);
        }
        for (seed, target) in seeds.iter_mut().zip(prepared_targets) {
            if target.skill_name != seed.payload.name() {
                return Err(AppError::StaleTarget);
            }
            seed.other_legacy_owner = target.other_legacy_owner;
            seed.placements.push(InstallSkillPlacement {
                id: DirectoryPlacementId::Standard,
                fact: target.target,
                content: DirectoryContentKind::Original,
                direct: true,
            });
        }
        Ok(seeds)
    }

    async fn observe_placements(
        &self,
        request: &InstallRequest,
        facts: &ScopePlanningSnapshot,
        catalog: &AgentSelectionCatalog,
        selection: &ResolvedAgentSelection,
        seeds: &mut [SkillSeed],
        directory_names: &[SkillDirectoryName],
    ) -> Result<(), AppError> {
        let selected = selection
            .selected_options()
            .iter()
            .map(|option| &option.public.id)
            .collect::<BTreeSet<_>>();
        let mut option_batches = Vec::with_capacity(seeds.len());
        let mut option_destinations = Vec::new();
        let mut single_files = Vec::new();
        let mut legacy = crate::application::skill_paths::LegacyDirectories::default();
        for (seed, install_dir_name) in seeds.iter().zip(directory_names) {
            let name = seed.payload.name();
            let options = catalog
                .options()
                .map(|option| {
                    if option.placement.content.uses_eve_payload()
                        && (selected.contains(&option.public.id)
                            || option.adapter_target_ids.iter().any(|id| id == "eve:root")
                            || facts.lock_document.skills().contains_key(name))
                    {
                        single_files.extend(
                            crate::application::scope_skill_placements::eve_single_files(
                                &option.placement.root,
                                name,
                                install_dir_name.as_ref(),
                            ),
                        );
                    }
                    let owner = crate::application::scope_skill_placements::legacy_owner(
                        name,
                        &option.placement.id,
                        catalog,
                        &facts.lock_document,
                    )?;
                    legacy.add(
                        option_destinations.len(),
                        &option.placement.root,
                        name,
                        owner,
                    );
                    option_destinations
                        .push(option.placement.root.join_child(install_dir_name.as_ref()));
                    Ok(PendingInstallOption {
                        id: DirectoryPlacementId::Option(option.public.id.clone()),
                        content: option.placement.content.clone(),
                        direct: selected.contains(&option.public.id),
                    })
                })
                .collect::<Result<Vec<_>, AppError>>()?;
            option_batches.push(options);
        }
        let directory_count = option_destinations.len();
        option_destinations.extend(single_files);
        let mut option_facts = if option_destinations.is_empty() {
            Vec::new()
        } else {
            self.targets
                .resolve(&request.context, &option_destinations, None)
                .await?
        };
        if option_facts.len() != option_destinations.len() {
            return Err(AppError::StaleTarget);
        }
        for file in option_facts.drain(directory_count..) {
            crate::application::scope_skill_placements::reject_eve_single_file(&file)?;
        }
        let legacy = legacy
            .select(&self.targets, &mut option_facts, None)
            .await?;
        let mut option_facts = option_facts.into_iter();
        for (seed, options) in seeds.iter_mut().zip(option_batches) {
            if seed.other_legacy_owner.is_none() {
                seed.other_legacy_owner = legacy.other_owners.get(seed.payload.name()).cloned();
            }
            seed.placements.extend(options.into_iter().map(|option| {
                InstallSkillPlacement {
                    id: option.id,
                    fact: option_facts
                        .next()
                        .expect("validated option fact count matches planned options"),
                    content: option.content,
                    direct: option.direct,
                }
            }));
        }
        Ok(())
    }

    async fn verify_directories(
        &self,
        facts: &ScopePlanningSnapshot,
        catalog: &AgentSelectionCatalog,
        seeds: &[SkillSeed],
        libraries: &[LibraryCandidateSnapshot],
    ) -> Result<(), AppError> {
        crate::application::scope_skill_placements::verify_skill_directories(
            &self.targets,
            catalog,
            &facts.lock_document,
            crate::application::scope_skill_placements::NameCheck::Exact,
            seeds
                .iter()
                .zip(libraries)
                .flat_map(|(seed, libraries)| {
                    seed.placements
                        .iter()
                        .filter(move |placement| {
                            !libraries
                                .candidates()
                                .recognized()
                                .iter()
                                .any(|candidate| candidate.matches_target(&placement.fact))
                        })
                        .map(move |placement| (seed.payload.name(), &placement.id, &placement.fact))
                })
                .collect::<Vec<_>>(),
        )
        .await
        .map(|_| ())
    }

    async fn decide(
        &self,
        request: &InstallRequest,
        facts: &ScopePlanningSnapshot,
        catalog: &AgentSelectionCatalog,
        seed: SkillSeed,
        libraries: &LibraryCandidateSnapshot,
        installed: ResolvedInstalledSkill,
    ) -> Result<InstallDecision, AppError> {
        let payload = &seed.payload;
        let metadata = payload.planning_metadata();
        let overwrite_targets = seed
            .placements
            .iter()
            .filter(|placement| {
                placement.direct && placement.fact.entry_kind != TargetEntryKind::Missing
            })
            .map(|placement| placement.fact.destination.native_path.clone())
            .collect::<Vec<_>>();
        let replaces_dependency = facts
            .lock_document
            .entry_snapshot(&installed.lock_key)
            .value()
            .is_some_and(|record| {
                record["sourceType"] == "node_modules" || record.get("via").is_some()
            });
        let conflict = overwrite_targets.first().or_else(|| {
            installed
                .lock_entry_exists
                .then_some(&facts.resolved_context.lock.native_path)
        });
        let task = if let Some(target) = conflict.filter(|_| metadata.source_type == "download") {
            Err(AppError::DirectDownloadConflict {
                target: target.clone(),
            })
        } else {
            let placements = ScopeSkillPlacementSet::new(
                request.context.clone(),
                seed.placements
                    .iter()
                    .map(|placement| (placement.id.clone(), placement.fact.clone()))
                    .collect(),
            )
            .protect_dependency_content(&metadata.skill_name, facts, &self.targets)
            .await?;
            let (entries, install_mode) =
                plan_install_entries(request, catalog, &seed, placements, libraries)?;
            // 未勾选的已有副本会原位保留，记录也要保留其子 Agent。
            let eve_subagents = seed
                .placements
                .iter()
                .filter(|placement| {
                    placement.direct || placement.fact.entry_kind != TargetEntryKind::Missing
                })
                .filter_map(|placement| placement.content.eve_subagent())
                .map(crate::core::eve::lock_subagent_value)
                .collect();
            build_unit(
                request,
                facts,
                (payload, installed),
                &eve_subagents,
                entries,
                install_mode.unwrap_or_else(|| request.agent_selection.requested_mode.clone()),
                (self.now)(),
            )
        };
        let blocking_reasons = match &task {
            Ok(_) => vec![],
            Err(AppError::DirectDownloadConflict { .. }) => vec![OperationErrorCode::Validation],
            Err(error) if SkillBlockReason::ProtectedInstallRecord.matches(error) => {
                vec![OperationErrorCode::CapabilityUnavailable]
            }
            Err(error) => return Err(error.clone()),
        };
        Ok(InstallDecision {
            preview: InstallSkillPreview {
                replaces_dependency,
                skill_name: metadata.skill_name.clone(),
                payload: payload.handle().clone(),
                overwrite_targets,
                blocking_reasons,
                fallback_forecasts: Vec::new(),
                overrides_library: !libraries.candidates().ordered().is_empty(),
            },
            task,
            payload: seed.payload.into_lease(),
            eve_payload: seed.eve_payload,
        })
    }
}

fn library_snapshot_digest(snapshot: &LibraryCandidateSnapshot) -> Result<String, AppError> {
    let recognized = snapshot
        .candidates()
        .recognized()
        .iter()
        .map(|candidate| {
            (
                candidate.library_id(),
                candidate.member_name(),
                candidate.locator(),
            )
        })
        .collect::<Vec<_>>();
    let ordered = snapshot
        .candidates()
        .ordered()
        .iter()
        .map(|candidate| {
            (
                candidate.library_id(),
                candidate.member_name(),
                candidate.locator(),
            )
        })
        .collect::<Vec<_>>();
    stable_digest(&(
        snapshot.evidence_digest(),
        snapshot.selected_agent_ids(),
        recognized,
        ordered,
    ))
}

fn plan_install_entries(
    request: &InstallRequest,
    catalog: &AgentSelectionCatalog,
    seed: &SkillSeed,
    placements: ScopeSkillPlacementSet,
    snapshot: &LibraryCandidateSnapshot,
) -> Result<(PreparedMutationEntries, Option<InstallMode>), AppError> {
    let payload = &seed.payload;
    let original_payload_id = payload.manifest().payload_id().clone();
    let mut direct_changes = BTreeMap::new();
    for placement in &seed.placements {
        let change = if placement.direct {
            let payload_id = if placement.content.uses_eve_payload() {
                seed.eve_payload
                    .as_ref()
                    .ok_or(AppError::StalePayload)?
                    .manifest()
                    .payload_id()
                    .clone()
            } else {
                original_payload_id.clone()
            };
            DirectPlacementChange::Set(PreparedDirectVersion::new(
                DirectContentIdentity::Payload(payload_id.clone()),
                PreparedEntryAction::Replace {
                    payload_id,
                    requested_mode: if placement.id == DirectoryPlacementId::Standard
                        || placement.content.uses_eve_payload()
                    {
                        InstallMode::Copy
                    } else {
                        request.agent_selection.requested_mode.clone()
                    },
                },
            ))
        } else {
            DirectPlacementChange::Preserve
        };
        direct_changes.insert(placement.id.clone(), change);
    }
    let skill = SkillDirectoryName::try_from(payload.planning_metadata().skill_name.as_str())?;
    let plan = ScopeSkillPlanner::plan_direct_change(DirectSkillChangeRequest {
        skill,
        catalog,
        placements,
        libraries: LibraryElectionState {
            candidates: snapshot.candidates(),
            selected_agent_ids: snapshot.selected_agent_ids(),
        },
        direct_changes,
    })
    .map_err(|error| error.into_app_error())?;
    Ok((plan.compile_entries(), plan.ordinary_install_mode(catalog)?))
}

async fn validate_install_payloads(
    request: &InstallRequest,
    payloads: Vec<PinnedPayloadLease>,
) -> Result<Vec<ValidatedSkillPayload>, AppError> {
    if payloads.len() != request.payloads.len() || payloads.len() != request.skills.len() {
        return Err(AppError::StalePayload);
    }
    let mut validated = Vec::with_capacity(payloads.len());
    for (index, lease) in payloads.into_iter().enumerate() {
        validated.push(
            ValidatedSkillPayload::validate(
                request.payloads[index].clone(),
                &request.discovery_session,
                &request.context.environment,
                &request.skills[index],
                lease,
            )
            .await?,
        );
    }
    Ok(validated)
}

fn validate_facts(
    request: &InstallRequest,
    facts: &ScopePlanningSnapshot,
    payloads: &[ValidatedSkillPayload],
) -> Result<(), AppError> {
    if facts.resolved_context.context != request.context
        || !same_environment_identity(
            &facts.agent_runtime.environment,
            &request.context.environment,
        )
        || facts.agent_runtime.registry_revision != facts.revisions.registry
        || facts.agent_runtime.environment_revision != facts.revisions.environment
        || payloads.len() != request.skills.len()
        || payloads.iter().enumerate().any(|(index, payload)| {
            payload.planning_metadata().validate().is_err()
                || payload.planning_metadata().skill_name != request.skills[index]
                || payload.handle().payload_id != request.payloads[index].payload_id
                || payload.manifest().payload_root_hash != request.payloads[index].manifest_hash
        })
    {
        return Err(AppError::StaleContext);
    }
    Ok(())
}

async fn validate_payload_targets(seeds: &[SkillSeed]) -> Result<(), AppError> {
    for seed in seeds {
        let canonical = seed.payload.payload();
        let eve = match &seed.eve_payload {
            Some(payload) => Some(payload.load_payload().await?),
            None => None,
        };
        for placement in seed.placements.iter().filter(|placement| placement.direct) {
            let payload = if placement.content.uses_eve_payload() {
                eve.as_ref().ok_or(AppError::StalePayload)?
            } else {
                canonical
            };
            let profile = match placement.fact.key.backend {
                ExecutionBackend::NativeWindows => TargetPathProfile::native_windows(),
                ExecutionBackend::NativeUnix | ExecutionBackend::WslPosix { .. } => {
                    TargetPathProfile::native_unix()
                }
            };
            validate_manifest_for_target(payload, &placement.fact.destination, &profile)?;
        }
    }
    Ok(())
}

fn build_unit(
    request: &InstallRequest,
    facts: &ScopePlanningSnapshot,
    (payload, installed): (&ValidatedSkillPayload, ResolvedInstalledSkill),
    eve_subagents: &BTreeSet<String>,
    entries: PreparedMutationEntries,
    install_mode: InstallMode,
    now: String,
) -> Result<MutationUnitDraft, AppError> {
    let metadata = payload.planning_metadata();
    let lock_mutation = (metadata.source_type != "download"
        || crate::core::download_source::maintenance_url(metadata.source_url.as_deref()).is_some())
    .then(|| {
        lock_mutation(
            facts,
            metadata,
            payload.lease().git_commit.as_deref(),
            installed,
            eve_subagents,
            &install_mode,
            now,
        )
    })
    .transpose()?;
    if !eve_subagents.is_empty() {
        crate::application::scope_skill_placements::require_eve_installation_record(
            lock_mutation
                .as_ref()
                .and_then(PreparedLockMutation::replacement),
        )?;
    }
    Ok(MutationUnitDraft {
        id: format!("install:{}", metadata.install_dir_name),
        skill_name: metadata.skill_name.clone(),
        source: None,
        target: request.context.clone(),
        expected_revisions: facts.revisions.clone(),
        entries,
        lock_mutation,
    })
}

fn lock_mutation(
    facts: &ScopePlanningSnapshot,
    metadata: &crate::application::payload_session::PayloadPlanningMetadata,
    git_commit: Option<&str>,
    resolved: ResolvedInstalledSkill,
    eve_subagents: &BTreeSet<String>,
    install_mode: &InstallMode,
    now: String,
) -> Result<PreparedLockMutation, AppError> {
    if resolved.install_dir_name != metadata.install_dir_name {
        return Err(AppError::ConfigurationCorrupted {
            message: format!(
                "Skill '{}' install directory does not match its resolved identity",
                metadata.skill_name
            ),
        });
    }
    let affected_keys = if resolved.requires_lock_key_migration() {
        vec![resolved.lock_key.clone(), resolved.skill_name.clone()]
    } else {
        vec![resolved.lock_key.clone()]
    };
    let expected = LockExpectedState::capture(
        &facts.lock_document,
        &affected_keys,
        std::iter::empty::<&str>(),
    );
    let existing = facts
        .lock_document
        .entry_snapshot(&resolved.lock_key)
        .value()
        .cloned();
    let installed_at = existing
        .as_ref()
        .and_then(|entry| entry.get("installedAt"))
        .and_then(Value::as_str);
    let mut replacement = crate::application::collection_records::encode_installation_record(
        facts,
        metadata,
        git_commit,
        installed_at,
        &now,
    )?;
    facts
        .lock_document
        .require_content_writable(&resolved.lock_key, Some(&replacement))?;
    if facts.lock_schema == LockSchema::Project
        && eve_subagents.iter().any(|target| !target.is_empty())
    {
        replacement["subagents"] = json!(eve_subagents);
    }
    if *install_mode == InstallMode::Copy {
        replacement["installMode"] = json!("copy");
    }
    Ok(PreparedLockMutation {
        target: facts.resolved_context.lock.clone(),
        legacy_target: facts.resolved_context.legacy_project_lock(),
        schema: facts.lock_schema,
        entry: if resolved.requires_lock_key_migration() {
            LockEntryMutation::MoveAndReplace {
                from: resolved.lock_key,
                to: resolved.skill_name,
                replacement,
            }
        } else {
            LockEntryMutation::Replace {
                key: resolved.lock_key,
                replacement,
            }
        },
        root_replacements: BTreeMap::new(),
        expected,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::*;
    use crate::application::agent_selection::test_submission_for_agents;
    use crate::application::install::{InstallPlanner, InstallRequest};
    use crate::application::mutation::plan::RuntimeRevisions;
    use crate::application::payload_session::{
        DiscoverySourceDescriptor, DiscoverySourceLocation, PayloadPlanningMetadata,
        PayloadSessionLimits, PayloadSessionManager, RetainedDiscoverySource,
        WellKnownPlanningMetadata,
    };
    use crate::core::agent_definition::{
        AgentAdapter, AgentDefinition, AgentId, AgentSource, DetectionSpec, PathSpec,
        ScopeDefinition,
    };
    use crate::core::lossless_lock::{LockSchema, LosslessLockDocument};
    use crate::core::mutation::MutationKind;
    use crate::core::skill_payload::build_skill_payload;
    use crate::environment::agent_environment::{
        AgentRuntimeSnapshot, DetectionState, ResolvedAgent, ResolvedAgentScope,
    };
    use crate::environment::context_resolver::ResolvedContext;
    use crate::environment::planning::RuntimeTargetFactResolver;
    use crate::environment::runtime::ContextSnapshotRevision;
    use crate::environment::types::{
        EnvironmentRef, EnvironmentStatus, ResourceLocator, SkillLocation, SkillLocationRef,
    };
    use crate::environment::wsl::WslRuntime;
    use crate::models::InstallMode;

    struct Facts(ScopePlanningSnapshot);

    impl ScopePlanningSnapshotSource for Facts {
        fn snapshot<'a>(
            &'a self,
            _context: &'a SkillLocationRef,
        ) -> crate::application::install::InstallFuture<
            'a,
            Result<ScopePlanningSnapshot, crate::error::AppError>,
        > {
            Box::pin(async move { Ok(self.0.clone()) })
        }
    }

    struct FixedCandidates(crate::application::library_candidates::LibraryCandidateSnapshot);

    impl crate::application::library_candidates::LibraryCandidateSource for FixedCandidates {
        fn load_candidates<'a>(
            &'a self,
            _context: &'a SkillLocationRef,
            _skill: &'a crate::application::installed_skill_resolver::SkillDirectoryName,
        ) -> crate::application::library_candidates::LibraryCandidateFuture<
            'a,
            Result<crate::application::library_candidates::LibraryCandidateSnapshot, AppError>,
        > {
            Box::pin(async move { Ok(self.0.clone()) })
        }
    }

    struct CountingCandidates {
        snapshot: crate::application::library_candidates::LibraryCandidateSnapshot,
        single_calls: Arc<AtomicUsize>,
        batch_calls: Arc<AtomicUsize>,
    }

    impl crate::application::library_candidates::LibraryCandidateSource for CountingCandidates {
        fn load_candidates<'a>(
            &'a self,
            _context: &'a SkillLocationRef,
            _skill: &'a SkillDirectoryName,
        ) -> crate::application::library_candidates::LibraryCandidateFuture<
            'a,
            Result<crate::application::library_candidates::LibraryCandidateSnapshot, AppError>,
        > {
            self.single_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(self.snapshot.clone()) })
        }

        fn load_candidate_sets<'a>(
            &'a self,
            _context: &'a SkillLocationRef,
            skills: &'a [SkillDirectoryName],
        ) -> crate::application::library_candidates::LibraryCandidateFuture<
            'a,
            Result<Vec<crate::application::library_candidates::LibraryCandidateSnapshot>, AppError>,
        > {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(vec![self.snapshot.clone(); skills.len()]) })
        }
    }

    #[derive(Clone)]
    struct CountingTargets {
        inner: RuntimeTargetFactResolver,
        option_root: std::path::PathBuf,
        option_resolve_calls: Arc<AtomicUsize>,
    }

    impl TargetFactResolver for CountingTargets {
        fn read_skill_metadata<'a>(
            &'a self,
            documents: &'a [ResourceLocator],
        ) -> crate::environment::planning::TargetFactFuture<
            'a,
            Result<Vec<crate::environment::inspection::RawSkillMetadata>, AppError>,
        > {
            self.inner.read_skill_metadata(documents)
        }

        fn resolve<'a>(
            &'a self,
            context: &'a SkillLocationRef,
            logical_destinations: &'a [ResourceLocator],
            cancellation: Option<crate::core::mutation::CancellationSignal>,
        ) -> crate::environment::planning::TargetFactFuture<
            'a,
            Result<Vec<ResolvedTargetFact>, AppError>,
        > {
            if !logical_destinations.is_empty()
                && logical_destinations.iter().all(|destination| {
                    std::path::Path::new(&destination.native_path).parent()
                        == Some(self.option_root.as_path())
                })
            {
                self.option_resolve_calls.fetch_add(1, Ordering::SeqCst);
            }
            self.inner
                .resolve(context, logical_destinations, cancellation)
        }
    }

    impl ContentManifestReader for CountingTargets {
        fn read<'a>(
            &'a self,
            target: &'a crate::environment::content_manifest::ContentManifestTarget,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::environment::content_manifest::ContentManifest,
                            AppError,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            self.inner.read(target)
        }
    }

    struct MultiSkillInstallFixture {
        _temp: tempfile::TempDir,
        planner: ConcreteInstallPlanner<Facts, CountingTargets>,
        request: InstallRequest,
        manager: Arc<PayloadSessionManager>,
        handles: Vec<crate::application::payload_session::AcquiredPayloadHandle>,
        canonical_root: std::path::PathBuf,
        private_root: std::path::PathBuf,
        payload_id: String,
        single_candidate_calls: Arc<AtomicUsize>,
        batch_candidate_calls: Arc<AtomicUsize>,
        option_resolve_calls: Arc<AtomicUsize>,
    }

    impl MultiSkillInstallFixture {
        async fn new() -> Self {
            let temp = tempdir().unwrap();
            let physical_root = fs::canonicalize(temp.path()).unwrap();
            let canonical_root = physical_root.join(".agents/skills");
            let private_root = physical_root.join(".custom/skills");
            fs::create_dir_all(&canonical_root).unwrap();
            let manager = Arc::new(PayloadSessionManager::in_memory(
                PayloadSessionLimits {
                    ttl_ms: 60_000,
                    max_sessions: 4,
                    max_bytes: 1_000_000,
                },
                || 1_000,
            ));
            let discovery = manager
                .discover(EnvironmentRef::Native, "source-fingerprint")
                .await
                .unwrap();
            let mut handles = Vec::new();
            for (name, computed_hash) in [
                ("demo", "cli-computed-hash"),
                ("other", "cli-other-computed-hash"),
            ] {
                handles.push(
                    acquire_local_payload(&manager, &discovery, temp.path(), name, computed_hash)
                        .await,
                );
            }
            let context = SkillLocationRef {
                environment: EnvironmentRef::Native,
                scope: SkillLocation::Global,
            };
            let facts = ScopePlanningSnapshot {
                resolved_context: ResolvedContext {
                    context: context.clone(),
                    project: None,
                    home: locator(&physical_root),
                    skill_root: locator(&canonical_root),
                    lock: locator(&physical_root.join(".agents/.skill-lock.json")),
                },
                agent_runtime: runtime(private_root.to_string_lossy().as_ref()),
                revisions: RuntimeRevisions {
                    registry: "registry-1".to_string(),
                    environment: "environment-1".to_string(),
                    context: ContextSnapshotRevision::parse("context-v1-install").unwrap(),
                },
                lock_schema: LockSchema::Global,
                lock_document: LosslessLockDocument::empty(LockSchema::Global),
                eve_targets: Vec::new(),
            };
            let target_resolver = RuntimeTargetFactResolver::new(Arc::new(WslRuntime::default()));
            let agent_selection = test_submission_for_agents(
                &context,
                &facts.agent_runtime,
                &facts.eve_targets,
                &facts.resolved_context.skill_root,
                &target_resolver,
                &["custom-private"],
                InstallMode::Symlink,
            )
            .await;
            let option_resolve_calls = Arc::new(AtomicUsize::new(0));
            let target_resolver = CountingTargets {
                inner: target_resolver,
                option_root: private_root.clone(),
                option_resolve_calls: Arc::clone(&option_resolve_calls),
            };
            let single_candidate_calls = Arc::new(AtomicUsize::new(0));
            let batch_candidate_calls = Arc::new(AtomicUsize::new(0));
            let empty_candidates =
                crate::application::library_candidates::LibraryCandidateSnapshot::new(
                    "empty-library-candidates",
                    Vec::new(),
                    crate::application::library_candidates::LibraryCandidateSet::empty(),
                )
                .unwrap();
            let planner = ConcreteInstallPlanner::new(
                Facts(facts),
                target_resolver,
                Arc::clone(&manager),
                || "2026-07-18T00:00:00.000Z".to_string(),
                Arc::new(CountingCandidates {
                    snapshot: empty_candidates,
                    single_calls: Arc::clone(&single_candidate_calls),
                    batch_calls: Arc::clone(&batch_candidate_calls),
                }),
            );
            let request = InstallRequest {
                context,
                source: "owner/repo".to_string(),
                discovery_session: discovery,
                payloads: handles.clone(),
                skills: vec!["demo".to_string(), "other".to_string()],
                agent_selection,
                acknowledge_redirect: true,
            };
            let payload_id = handles[0].payload_id.clone();
            Self {
                _temp: temp,
                planner,
                request,
                manager,
                handles,
                canonical_root,
                private_root,
                payload_id,
                single_candidate_calls,
                batch_candidate_calls,
                option_resolve_calls,
            }
        }

        async fn leases(&self) -> Vec<PinnedPayloadLease> {
            let mut leases = Vec::with_capacity(self.handles.len());
            for handle in &self.handles {
                leases.push(self.manager.pin_verified(handle).await.unwrap());
            }
            leases
        }
    }

    async fn acquire_local_payload(
        manager: &Arc<PayloadSessionManager>,
        discovery: &crate::application::payload_session::DiscoverySessionHandle,
        root: &std::path::Path,
        name: &str,
        computed_hash: &str,
    ) -> crate::application::payload_session::AcquiredPayloadHandle {
        let source = root.join("source").join(name);
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name}\n---\nbody"),
        )
        .unwrap();
        let payload = build_skill_payload(&source).unwrap();
        manager
            .acquire_payload_with_metadata(
                discovery,
                &format!("skills/{name}"),
                payload,
                PayloadPlanningMetadata {
                    skill_name: name.to_string(),
                    install_dir_name: name.to_string(),
                    source: "/tmp/local-skills".to_string(),
                    source_type: "local".to_string(),
                    source_url: None,
                    ref_name: None,
                    ref_kind: None,
                    skill_path: format!("skills/{name}"),
                    plugin_name: None,
                    computed_hash: computed_hash.to_string(),
                    portable_hash: "portable-content".into(),
                    upstream_revision: None,
                    well_known: None,
                },
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn planner_records_copy_preference_only_for_copy_installations() {
        for mode in [InstallMode::Copy, InstallMode::Symlink] {
            let mut fixture = MultiSkillInstallFixture::new().await;
            fixture.request.agent_selection.requested_mode = mode.clone();
            let RebuiltInstall { plan, .. } = fixture
                .planner
                .rebuild(&fixture.request, fixture.leases().await)
                .await
                .unwrap();
            let replacement = plan.units[0]
                .lock_mutation
                .as_ref()
                .unwrap()
                .replacement()
                .unwrap();
            if mode == InstallMode::Copy {
                assert_eq!(replacement.get("installMode"), Some(&json!("copy")));
            } else {
                assert!(replacement.get("installMode").is_none());
            }
        }
    }

    #[tokio::test]
    async fn clearing_a_record_conflict_requires_a_new_batch_confirmation() {
        let mut fixture = MultiSkillInstallFixture::new().await;
        fixture.planner.facts.0.lock_document = LosslessLockDocument::parse(
            br#"{"version":3,"skills":{"demo":{"source":"old/repo","sourceType":"github","computedHashScope":"skill-file"}}}"#,
        ).unwrap();
        let InstallPreviewOutcome::Ready { preview } = fixture
            .planner
            .preview(&fixture.request, fixture.leases().await)
            .await
            .unwrap()
        else {
            panic!("expected mixed preview")
        };
        assert!(!preview.skills[0].blocking_reasons.is_empty());
        assert!(preview.skills[1].blocking_reasons.is_empty());
        let mixed = fixture
            .planner
            .rebuild(&fixture.request, fixture.leases().await)
            .await
            .unwrap();
        assert_eq!(mixed.token, preview.token);
        assert_eq!(mixed.plan.units.len(), 1);
        assert_eq!(mixed.plan.units[0].skill_name, "other");
        assert_eq!(mixed.plan.payloads.len(), 1);
        fixture.planner.facts.0.lock_document = LosslessLockDocument::empty(LockSchema::Global);
        let rebuilt = fixture
            .planner
            .rebuild(&fixture.request, fixture.leases().await)
            .await
            .unwrap();
        assert_eq!(rebuilt.plan.units.len(), 2);
        assert!(matches!(
            crate::application::mutation::planning::validate_exact_preview(
                &preview.token,
                &rebuilt.token
            ),
            Err(AppError::StaleContext)
        ));
    }

    #[tokio::test]
    async fn planner_builds_canonical_private_and_lock_as_one_unit() {
        let fixture = MultiSkillInstallFixture::new().await;
        let preview = fixture
            .planner
            .preview(&fixture.request, fixture.leases().await)
            .await
            .unwrap();
        let RebuiltInstall { token, plan, .. } = fixture
            .planner
            .rebuild(&fixture.request, fixture.leases().await)
            .await
            .unwrap();
        let InstallPreviewOutcome::Ready { preview } = preview else {
            panic!("expected ready preview");
        };
        assert_eq!(preview.token, token);
        assert_eq!(plan.kind, MutationKind::Install);
        assert_eq!(preview.skills.len(), 2);
        assert_eq!(plan.payloads.len(), 2);
        assert_eq!(plan.units.len(), 2);
        let unit = &plan.units[0];
        let canonical = unit.primary_entry.as_ref().unwrap();
        assert_eq!(
            canonical.destination.native_path,
            fixture.canonical_root.join("demo").to_string_lossy()
        );
        assert!(canonical.reader_agent_ids.is_empty());
        assert_eq!(unit.additional_entries.len(), 1);
        assert_eq!(
            unit.additional_entries[0].destination.native_path,
            fixture.private_root.join("demo").to_string_lossy()
        );
        assert!(matches!(
            unit.additional_entries[0].action,
            crate::application::mutation::plan::PreparedEntryAction::Replace {
                requested_mode: InstallMode::Symlink,
                ..
            }
        ));
        let lock = unit.lock_mutation.as_ref().unwrap();
        assert_eq!(lock.skill_name(), "demo");
        assert_eq!(
            lock.replacement().unwrap()["skillFolderHash"],
            "portable-content"
        );
        assert_ne!(fixture.payload_id, "cli-computed-hash");
    }

    #[tokio::test]
    async fn multi_skill_planner_batches_candidates_and_option_targets() {
        let fixture = MultiSkillInstallFixture::new().await;

        fixture
            .planner
            .preview(&fixture.request, fixture.leases().await)
            .await
            .unwrap();

        assert_eq!(fixture.single_candidate_calls.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.batch_candidate_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.option_resolve_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn installation_refuses_a_private_copy_with_another_declared_name() {
        let mut fixture = MultiSkillInstallFixture::new().await;
        let original = fixture.canonical_root.join("demo");
        let private = fixture.private_root.join("demo");
        for (path, name) in [(&original, "demo"), (&private, "DEMO")] {
            fs::create_dir_all(path).unwrap();
            fs::write(
                path.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: sample\n---\n"),
            )
            .unwrap();
        }
        let facts = &fixture.planner.facts.0;
        fixture.request.agent_selection = test_submission_for_agents(
            &fixture.request.context,
            &facts.agent_runtime,
            &facts.eve_targets,
            &facts.resolved_context.skill_root,
            &fixture.planner.targets,
            &["custom-private"],
            InstallMode::Symlink,
        )
        .await;
        assert!(
            matches!(fixture.planner.preview(&fixture.request, fixture.leases().await).await,
            Err(AppError::SkillDirectoryConflict {skill_name,other_name,directory, existing:true}) if skill_name == "demo" && other_name == "DEMO" && directory == "demo")
        );
        assert!(fs::read_to_string(private.join("SKILL.md"))
            .unwrap()
            .contains("name: DEMO"));
    }

    #[tokio::test]
    async fn install_without_an_applied_library_rejects_an_external_file_target() {
        let temp = tempdir().unwrap();
        let physical_root = fs::canonicalize(temp.path()).unwrap();
        let canonical_root = physical_root.join(".agents/skills");
        fs::create_dir_all(&canonical_root).unwrap();
        let external_target = canonical_root.join("demo");
        fs::write(&external_target, b"external content").unwrap();
        let source = physical_root.join("source/demo");
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("SKILL.md"),
            b"---\nname: demo\ndescription: Demo\n---\nbody",
        )
        .unwrap();
        let payload = build_skill_payload(&source).unwrap();
        let manager = Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000_000,
            },
            || 1_000,
        ));
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-fingerprint")
            .await
            .unwrap();
        let handle = manager
            .acquire_payload_with_metadata(
                &discovery,
                "skills/demo",
                payload,
                PayloadPlanningMetadata {
                    skill_name: "demo".to_string(),
                    install_dir_name: "demo".to_string(),
                    source: "owner/repo".to_string(),
                    source_type: "github".to_string(),
                    source_url: Some("https://github.com/owner/repo.git".to_string()),
                    ref_name: Some("main".to_string()),
                    ref_kind: None,
                    skill_path: "skills/demo".to_string(),
                    plugin_name: None,
                    computed_hash: "computed-hash".to_string(),
                    portable_hash: "portable-content".into(),
                    upstream_revision: Some("remote-hash".to_string()),
                    well_known: None,
                },
            )
            .await
            .unwrap();
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Global,
        };
        let facts = ScopePlanningSnapshot {
            resolved_context: ResolvedContext {
                context: context.clone(),
                project: None,
                home: locator(&physical_root),
                skill_root: locator(&canonical_root),
                lock: locator(&physical_root.join(".agents/.skill-lock.json")),
            },
            agent_runtime: runtime(
                physical_root
                    .join(".custom/skills")
                    .to_string_lossy()
                    .as_ref(),
            ),
            revisions: RuntimeRevisions {
                registry: "registry-1".to_string(),
                environment: "environment-1".to_string(),
                context: ContextSnapshotRevision::parse("context-v1-no-library-file").unwrap(),
            },
            lock_schema: LockSchema::Global,
            lock_document: LosslessLockDocument::empty(LockSchema::Global),
            eve_targets: Vec::new(),
        };
        let target_resolver = RuntimeTargetFactResolver::new(Arc::new(WslRuntime::default()));
        let agent_selection = test_submission_for_agents(
            &context,
            &facts.agent_runtime,
            &facts.eve_targets,
            &facts.resolved_context.skill_root,
            &target_resolver,
            &[],
            InstallMode::Copy,
        )
        .await;
        let planner = ConcreteInstallPlanner::new(
            Facts(facts),
            target_resolver,
            Arc::clone(&manager),
            || "2026-08-30T00:00:00.000Z".to_string(),
            Arc::new(EmptyLibraryCandidateSource),
        );
        let request = InstallRequest {
            context,
            source: "owner/repo".to_string(),
            discovery_session: discovery,
            payloads: vec![handle.clone()],
            skills: vec!["demo".to_string()],
            agent_selection,
            acknowledge_redirect: true,
        };

        assert!(matches!(
            planner
                .preview(
                    &request,
                    vec![manager.pin_verified(&handle).await.unwrap()],
                )
                .await,
            Err(AppError::SkillPlacementTargetConflict {
                skill_name,
                target_kind: crate::error::SkillPlacementTargetKind::File,
                ..
            }) if skill_name == "demo"
        ));

        let result = planner
            .rebuild(&request, vec![manager.pin_verified(&handle).await.unwrap()])
            .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("external content must not produce an install plan"),
        };

        assert!(matches!(
            error,
            AppError::SkillPlacementTargetConflict {
                skill_name,
                agent_ids,
                target_path,
                target_kind,
            } if skill_name == "demo"
                && agent_ids.is_empty()
                && target_path == external_target.to_string_lossy()
                && target_kind == crate::error::SkillPlacementTargetKind::File
        ));
    }

    #[tokio::test]
    async fn direct_download_requires_consent_and_records_only_maintainable_sources() {
        for source_url in [
            "https://example.com/SKILL.md",
            "https://example.com/SKILL.md?token=temporary",
        ] {
            for redirected in [false, true] {
                verify_download_install_policy(source_url, redirected).await;
            }
        }
    }

    async fn verify_download_install_policy(source_url: &str, redirected: bool) {
        let temp = tempdir().unwrap();
        let physical_root = fs::canonicalize(temp.path()).unwrap();
        let canonical_root = physical_root.join(".agents/skills");
        fs::create_dir_all(&canonical_root).unwrap();
        let source = temp.path().join("source/demo");
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("SKILL.md"),
            b"---\nname: demo\ndescription: Demo\n---\nbody",
        )
        .unwrap();
        let payload = build_skill_payload(&source).unwrap();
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
                "download-fingerprint",
                RetainedDiscoverySource::new(
                    DiscoverySourceLocation::Native {
                        root: source.clone(),
                        ref_revision: None,
                    },
                    DiscoverySourceDescriptor {
                        source: source_url.to_string(),
                        source_type: "download".to_string(),
                        source_url: Some(source_url.to_string()),
                        ref_name: None,
                        ref_kind: None,
                        redirected_download_host: redirected.then(|| "cdn.example.net".to_string()),
                    },
                    BTreeMap::new(),
                    (),
                ),
            )
            .await
            .unwrap();
        let handle = manager
            .acquire_payload_with_metadata(
                &discovery,
                "SKILL.md",
                payload,
                PayloadPlanningMetadata {
                    skill_name: "demo".to_string(),
                    install_dir_name: "demo".to_string(),
                    source: source_url.to_string(),
                    source_type: "download".to_string(),
                    source_url: Some(source_url.to_string()),
                    ref_name: None,
                    ref_kind: None,
                    skill_path: "SKILL.md".to_string(),
                    plugin_name: None,
                    computed_hash: "a".repeat(64),
                    portable_hash: "portable-content".into(),
                    upstream_revision: None,
                    well_known: None,
                },
            )
            .await
            .unwrap();
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Global,
        };
        let facts = ScopePlanningSnapshot {
            resolved_context: ResolvedContext {
                context: context.clone(),
                project: None,
                home: locator(&physical_root),
                skill_root: locator(&canonical_root),
                lock: locator(&physical_root.join(".agents/.skill-lock.json")),
            },
            agent_runtime: runtime(
                physical_root
                    .join(".custom/skills")
                    .to_string_lossy()
                    .as_ref(),
            ),
            revisions: RuntimeRevisions {
                registry: "registry-1".to_string(),
                environment: "environment-1".to_string(),
                context: ContextSnapshotRevision::parse("context-v1-download").unwrap(),
            },
            lock_schema: LockSchema::Global,
            lock_document: LosslessLockDocument::empty(LockSchema::Global),
            eve_targets: Vec::new(),
        };
        let target_resolver = RuntimeTargetFactResolver::new(Arc::new(WslRuntime::default()));
        let agent_selection = test_submission_for_agents(
            &context,
            &facts.agent_runtime,
            &facts.eve_targets,
            &facts.resolved_context.skill_root,
            &target_resolver,
            &[],
            InstallMode::Copy,
        )
        .await;
        let planner = ConcreteInstallPlanner::new(
            Facts(facts),
            target_resolver,
            Arc::clone(&manager),
            || "2026-08-13T00:00:00.000Z".to_string(),
            Arc::new(EmptyLibraryCandidateSource),
        );
        let request = InstallRequest {
            context,
            source: source_url.to_string(),
            discovery_session: discovery,
            payloads: vec![handle.clone()],
            skills: vec!["demo".to_string()],
            agent_selection,
            acknowledge_redirect: false,
        };

        let unacknowledged = planner
            .rebuild(&request, vec![manager.pin_verified(&handle).await.unwrap()])
            .await;
        if redirected {
            assert!(
                matches!(unacknowledged, Err(AppError::DirectDownloadRedirectConfirmationRequired { host }) if host == "cdn.example.net")
            );
        } else {
            assert!(unacknowledged.is_ok());
        }
        let request = InstallRequest {
            acknowledge_redirect: true,
            ..request
        };

        let RebuiltInstall { plan, .. } = planner
            .rebuild(&request, vec![manager.pin_verified(&handle).await.unwrap()])
            .await
            .unwrap();
        if source_url.contains('?') {
            assert!(plan.units[0].lock_mutation.is_none());
        } else {
            let recorded = plan.units[0]
                .lock_mutation
                .as_ref()
                .unwrap()
                .replacement()
                .unwrap();
            assert_eq!(recorded["sourceType"], "download");
            assert_eq!(recorded["sourceUrl"], source_url);
            assert_eq!(recorded["skillFolderHash"], "portable-content");
        }

        fs::create_dir_all(canonical_root.join("demo")).unwrap();
        let conflict_preview = planner
            .preview(&request, vec![manager.pin_verified(&handle).await.unwrap()])
            .await
            .unwrap();
        let InstallPreviewOutcome::Ready { preview } = conflict_preview else {
            panic!("expected ready conflict preview");
        };
        assert_eq!(preview.skills[0].overwrite_targets.len(), 1);
        assert_eq!(
            preview.skills[0].blocking_reasons,
            vec![crate::application::mutation::result::OperationErrorCode::Validation]
        );

        let conflict = planner
            .rebuild(&request, vec![manager.pin_verified(&handle).await.unwrap()])
            .await;
        assert!(matches!(
            conflict,
            Err(AppError::DirectDownloadConflict { .. })
        ));
    }

    #[tokio::test]
    async fn eve_targets_use_a_derived_payload_without_changing_canonical_lock_hashes() {
        let temp = tempdir().unwrap();
        let project = temp.path().join("project");
        let canonical_root = project.join(".agents/skills");
        let source = temp.path().join("source/demo");
        fs::create_dir_all(source.join("scripts")).unwrap();
        fs::create_dir_all(&canonical_root).unwrap();
        fs::write(
            source.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo\nallowed-tools: Bash\n---\n# Demo\n",
        )
        .unwrap();
        fs::write(source.join("scripts/run.sh"), "#!/bin/sh\necho demo\n").unwrap();
        let payload = build_skill_payload(&source).unwrap();
        let original_payload_id = payload.payload_id.clone();
        let manager = Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000_000,
            },
            || 1_000,
        ));
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-fingerprint")
            .await
            .unwrap();
        let handle = manager
            .acquire_payload_with_metadata(
                &discovery,
                "skills/demo",
                payload,
                PayloadPlanningMetadata {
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
                },
            )
            .await
            .unwrap();
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Project {
                project_id: "project-1".to_string(),
            },
        };
        let facts = ScopePlanningSnapshot {
            resolved_context: ResolvedContext {
                context: context.clone(),
                project: Some(crate::environment::types::RegisteredProject {
                    id: "project-1".to_string(),
                    native_path: project.to_string_lossy().into_owned(),
                    display_name: None,
                    order: None,
                    suppress_cross_storage_warning: false,
                }),
                home: locator(temp.path()),
                skill_root: locator(&canonical_root),
                lock: locator(&project.join("skills-lock.json")),
            },
            agent_runtime: eve_runtime(project.to_string_lossy().as_ref()),
            revisions: RuntimeRevisions {
                registry: "registry-1".to_string(),
                environment: "environment-1".to_string(),
                context: ContextSnapshotRevision::parse("context-v1-eve").unwrap(),
            },
            lock_schema: LockSchema::Project,
            lock_document: LosslessLockDocument::empty(LockSchema::Project),
            eve_targets: vec![InstallTargetInfo {
                target_id: "eve:root".to_string(),
                agent: AgentId::parse("eve").unwrap(),
                display_name: "Eve (root)".to_string(),
                subagent: None,
                path: project.join("agent/skills").to_string_lossy().into_owned(),
            }],
        };
        let target_resolver = RuntimeTargetFactResolver::new(Arc::new(WslRuntime::default()));
        let agent_selection = test_submission_for_agents(
            &context,
            &facts.agent_runtime,
            &facts.eve_targets,
            &facts.resolved_context.skill_root,
            &target_resolver,
            &["eve"],
            InstallMode::Symlink,
        )
        .await;
        let planner = ConcreteInstallPlanner::new(
            Facts(facts),
            target_resolver,
            Arc::clone(&manager),
            || "2026-07-18T00:00:00.000Z".to_string(),
            Arc::new(EmptyLibraryCandidateSource),
        );
        let request = InstallRequest {
            context,
            source: "owner/repo".to_string(),
            discovery_session: discovery,
            payloads: vec![handle.clone()],
            skills: vec!["demo".to_string()],
            agent_selection,
            acknowledge_redirect: true,
        };

        let preview = planner
            .preview(&request, vec![manager.pin_verified(&handle).await.unwrap()])
            .await
            .unwrap();
        let RebuiltInstall { token, plan, .. } = planner
            .rebuild(&request, vec![manager.pin_verified(&handle).await.unwrap()])
            .await
            .unwrap();

        let InstallPreviewOutcome::Ready { preview } = preview else {
            panic!("expected ready preview");
        };
        assert_eq!(preview.token, token);
        assert_eq!(plan.payloads.len(), 2);
        let unit = &plan.units[0];
        assert_eq!(
            unit.lock_mutation
                .as_ref()
                .and_then(PreparedLockMutation::replacement)
                .and_then(|entry| entry.get("subagents")),
            None
        );
        let canonical = unit.primary_entry.as_ref().unwrap();
        let eve = &unit.additional_entries[0];
        let PreparedEntryAction::Replace {
            payload_id: canonical_id,
            ..
        } = &canonical.action
        else {
            panic!("canonical install must replace")
        };
        let PreparedEntryAction::Replace {
            payload_id: eve_id, ..
        } = &eve.action
        else {
            panic!("Eve install must replace")
        };
        assert_eq!(canonical_id, &original_payload_id);
        assert_ne!(eve_id, canonical_id);
        let original_payload = plan
            .payloads
            .get(canonical_id)
            .unwrap()
            .load_payload()
            .await
            .unwrap();
        let eve_payload = plan
            .payloads
            .get(eve_id)
            .unwrap()
            .load_payload()
            .await
            .unwrap();
        assert!(payload_skill_md(&original_payload).contains("name: demo"));
        assert!(payload_skill_md(&eve_payload).contains("name: demo"));
        assert!(payload_skill_md(&original_payload).contains("allowed-tools: Bash"));
        assert!(!payload_skill_md(&eve_payload).contains("allowed-tools:"));
        let lock = unit.lock_mutation.as_ref().unwrap();
        assert_eq!(
            lock.replacement().unwrap()["computedHash"],
            "portable-content"
        );
        assert_eq!(
            lock.replacement().unwrap()["remoteHash"],
            "canonical-tree-hash"
        );
    }

    #[test]
    fn eve_lock_placement_matches_cli_root_and_named_target_semantics() {
        let temp = tempdir().unwrap();
        let project = temp.path().join("project");
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Project {
                project_id: "project-1".to_string(),
            },
        };
        let facts = ScopePlanningSnapshot {
            resolved_context: ResolvedContext {
                context: context.clone(),
                project: None,
                home: locator(temp.path()),
                skill_root: locator(&project.join(".agents/skills")),
                lock: locator(&project.join("skills-lock.json")),
            },
            agent_runtime: eve_runtime(project.to_string_lossy().as_ref()),
            revisions: RuntimeRevisions {
                registry: "registry-1".to_string(),
                environment: "environment-1".to_string(),
                context: ContextSnapshotRevision::parse("context-v1-eve").unwrap(),
            },
            lock_schema: LockSchema::Project,
            lock_document: LosslessLockDocument::empty(LockSchema::Project),
            eve_targets: Vec::new(),
        };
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
            computed_hash: "computed".to_string(),
            portable_hash: "portable-content".into(),
            upstream_revision: Some("remote".to_string()),
            well_known: None,
        };
        let no_targets = BTreeSet::new();
        let no_targets_mutation = lock_mutation(
            &facts,
            &metadata,
            None,
            InstalledSkillResolver::resolve(&metadata.skill_name, &facts.lock_document).unwrap(),
            &no_targets,
            &InstallMode::Symlink,
            "now".to_string(),
        )
        .unwrap();
        let no_targets = no_targets_mutation.replacement().unwrap();
        assert!(!no_targets.as_object().unwrap().contains_key("subagents"));

        let root_only = BTreeSet::from(["".to_string()]);
        let root_only_mutation = lock_mutation(
            &facts,
            &metadata,
            None,
            InstalledSkillResolver::resolve(&metadata.skill_name, &facts.lock_document).unwrap(),
            &root_only,
            &InstallMode::Symlink,
            "now".to_string(),
        )
        .unwrap();
        let root_only = root_only_mutation.replacement().unwrap();
        assert!(!root_only.as_object().unwrap().contains_key("subagents"));

        let named_and_root = BTreeSet::from(["".to_string(), "builder".to_string()]);
        let named_and_root_mutation = lock_mutation(
            &facts,
            &metadata,
            None,
            InstalledSkillResolver::resolve(&metadata.skill_name, &facts.lock_document).unwrap(),
            &named_and_root,
            &InstallMode::Symlink,
            "now".to_string(),
        )
        .unwrap();
        let named_and_root = named_and_root_mutation.replacement().unwrap();
        assert_eq!(named_and_root["subagents"], json!(["", "builder"]));
    }

    #[tokio::test]
    async fn direct_install_keeps_unselected_private_library_links() {
        let temp = tempdir().unwrap();
        let physical_root = temp.path().to_path_buf();
        let canonical_root = physical_root.join(".agents/skills");
        fs::create_dir_all(&canonical_root).unwrap();
        let source = physical_root.join("source/demo");
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("SKILL.md"),
            b"---\nname: demo\ndescription: Demo\n---\nbody",
        )
        .unwrap();
        let payload = build_skill_payload(&source).unwrap();
        let manager = Arc::new(PayloadSessionManager::in_memory(
            PayloadSessionLimits {
                ttl_ms: 60_000,
                max_sessions: 4,
                max_bytes: 1_000_000,
            },
            || 1_000,
        ));
        let discovery = manager
            .discover(EnvironmentRef::Native, "source-fingerprint")
            .await
            .unwrap();
        let handle = manager
            .acquire_payload_with_metadata(
                &discovery,
                "skills/demo",
                payload,
                PayloadPlanningMetadata {
                    skill_name: "demo".to_string(),
                    install_dir_name: "demo".to_string(),
                    source: "owner/repo".to_string(),
                    source_type: "github".to_string(),
                    source_url: Some("https://github.com/owner/repo.git".to_string()),
                    ref_name: Some("main".to_string()),
                    ref_kind: None,
                    skill_path: "skills/demo".to_string(),
                    plugin_name: None,
                    computed_hash: "computed-hash".to_string(),
                    portable_hash: "portable-content".into(),
                    upstream_revision: Some("remote-hash".to_string()),
                    well_known: None,
                },
            )
            .await
            .unwrap();
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Global,
        };
        let private_root = physical_root.join(".custom/skills");
        let facts = ScopePlanningSnapshot {
            resolved_context: ResolvedContext {
                context: context.clone(),
                project: None,
                home: locator(&physical_root),
                skill_root: locator(&canonical_root),
                lock: locator(&physical_root.join(".agents/.skill-lock.json")),
            },
            agent_runtime: runtime(private_root.to_string_lossy().as_ref()),
            revisions: RuntimeRevisions {
                registry: "registry-1".to_string(),
                environment: "environment-1".to_string(),
                context: ContextSnapshotRevision::parse("context-v1-library-election").unwrap(),
            },
            lock_schema: LockSchema::Global,
            lock_document: LosslessLockDocument::empty(LockSchema::Global),
            eve_targets: Vec::new(),
        };
        let target_resolver = RuntimeTargetFactResolver::new(Arc::new(WslRuntime::default()));
        let library_target = physical_root.join("libraries/lib-1/skills/demo");
        fs::create_dir_all(&library_target).unwrap();
        fs::create_dir_all(&private_root).unwrap();
        create_directory_link(&library_target, &private_root.join("demo"));
        let agent_selection = test_submission_for_agents(
            &context,
            &facts.agent_runtime,
            &facts.eve_targets,
            &facts.resolved_context.skill_root,
            &target_resolver,
            &[],
            InstallMode::Symlink,
        )
        .await;
        let candidate = crate::application::library_candidates::LibraryVersionCandidate::new(
            crate::application::skill_libraries::LibraryId::parse("lib-1"),
            "demo",
            locator(&library_target),
            target_resolver
                .resolve_environment(&EnvironmentRef::Native, &[locator(&library_target)], None)
                .await
                .unwrap()
                .remove(0)
                .key,
        );
        let library_candidates =
            crate::application::library_candidates::LibraryCandidateSnapshot::new(
                "library-evidence-1",
                vec![AgentId::parse("custom-private").unwrap()],
                crate::application::library_candidates::LibraryCandidateSet::new(
                    vec![candidate.clone()],
                    vec![candidate],
                )
                .unwrap(),
            )
            .unwrap();
        let planner = ConcreteInstallPlanner::new(
            Facts(facts),
            target_resolver,
            Arc::clone(&manager),
            || "2026-08-30T00:00:00.000Z".to_string(),
            Arc::new(FixedCandidates(library_candidates)),
        );
        let request = InstallRequest {
            context,
            source: "owner/repo".to_string(),
            discovery_session: discovery,
            payloads: vec![handle.clone()],
            skills: vec!["demo".to_string()],
            agent_selection,
            acknowledge_redirect: true,
        };

        let RebuiltInstall { plan, .. } = planner
            .rebuild(&request, vec![manager.pin_verified(&handle).await.unwrap()])
            .await
            .unwrap();

        let expected_private = fs::canonicalize(&private_root)
            .expect("canonical private root")
            .join("demo");
        let private = plan.units[0]
            .additional_entries
            .iter()
            .find(|entry| std::path::Path::new(&entry.destination.native_path) == expected_private)
            .expect("library-eligible private placement");
        assert_eq!(private.action, PreparedEntryAction::Keep);
    }

    #[test]
    fn well_known_lock_keeps_the_cli_base_url_in_both_schemas() {
        let temp = tempdir().unwrap();
        let context = SkillLocationRef {
            environment: EnvironmentRef::Native,
            scope: SkillLocation::Global,
        };
        let facts = ScopePlanningSnapshot {
            resolved_context: ResolvedContext {
                context: context.clone(),
                project: None,
                home: locator(temp.path()),
                skill_root: locator(&temp.path().join(".agents/skills")),
                lock: locator(&temp.path().join(".agents/.skill-lock.json")),
            },
            agent_runtime: runtime(temp.path().to_string_lossy().as_ref()),
            revisions: RuntimeRevisions {
                registry: "registry-1".to_string(),
                environment: "environment-1".to_string(),
                context: ContextSnapshotRevision::parse("context-well-known").unwrap(),
            },
            lock_schema: LockSchema::Global,
            lock_document: LosslessLockDocument::empty(LockSchema::Global),
            eve_targets: Vec::new(),
        };
        let metadata = PayloadPlanningMetadata {
            skill_name: "demo".to_string(),
            install_dir_name: "demo".to_string(),
            source: "skills.example.com".to_string(),
            source_type: "well-known".to_string(),
            source_url: Some("https://skills.example.com/catalog".to_string()),
            ref_name: None,
            ref_kind: None,
            skill_path: "demo".to_string(),
            plugin_name: None,
            computed_hash: "computed".to_string(),
            portable_hash: "portable-content".into(),
            upstream_revision: None,
            well_known: Some(WellKnownPlanningMetadata {
                artifact_url: "https://cdn.example.com/demo.tar.gz".to_string(),
                digest: format!("sha256:{}", "a".repeat(64)),
            }),
        };
        let eve_subagents = BTreeSet::new();

        let global = lock_mutation(
            &facts,
            &metadata,
            None,
            InstalledSkillResolver::resolve(&metadata.skill_name, &facts.lock_document).unwrap(),
            &eve_subagents,
            &InstallMode::Symlink,
            "now".to_string(),
        )
        .unwrap()
        .replacement()
        .unwrap()
        .clone();
        assert_eq!(
            global["sourceBaseUrl"],
            "https://skills.example.com/catalog"
        );
        assert_eq!(global["sourceUrl"], "https://cdn.example.com/demo.tar.gz");

        let mut project_facts = facts;
        project_facts.lock_schema = LockSchema::Project;
        project_facts.lock_document = LosslessLockDocument::empty(LockSchema::Project);
        let project = lock_mutation(
            &project_facts,
            &metadata,
            None,
            InstalledSkillResolver::resolve(&metadata.skill_name, &project_facts.lock_document)
                .unwrap(),
            &eve_subagents,
            &InstallMode::Symlink,
            "now".to_string(),
        )
        .unwrap()
        .replacement()
        .unwrap()
        .clone();
        assert_eq!(project["sourceUrl"], "https://skills.example.com/catalog");
    }

    fn payload_skill_md(payload: &crate::core::skill_payload::SkillPayload) -> &str {
        let entry = payload
            .entries
            .iter()
            .find(|entry| entry.relative_path == "SKILL.md")
            .unwrap();
        std::str::from_utf8(
            payload
                .blobs
                .get(entry.blob_id.as_deref().unwrap())
                .unwrap(),
        )
        .unwrap()
    }

    fn locator(path: &std::path::Path) -> ResourceLocator {
        ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string_lossy().into_owned(),
        }
    }

    fn create_directory_link(target: &std::path::Path, link: &std::path::Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        junction::create(target, link).unwrap();
    }

    fn runtime(private_root: &str) -> AgentRuntimeSnapshot {
        let id = AgentId::parse("custom-private").unwrap();
        let scope = ResolvedAgentScope {
            enabled: true,
            reads_standard: false,
            standard_path: None,
            private_path: Some(private_root.to_string()),
            read_paths: Vec::new(),
            standard_presence: None,
            private_presence: None,
            legacy_paths: Vec::new(),
        };
        AgentRuntimeSnapshot {
            registry_revision: "registry-1".to_string(),
            environment_revision: "environment-1".to_string(),
            environment: EnvironmentRef::Native,
            availability: EnvironmentStatus::Available,
            project_path: None,
            agents: BTreeMap::from([(
                id.clone(),
                ResolvedAgent {
                    definition: AgentDefinition {
                        id,
                        display_name: "Custom Private".to_string(),
                        source: AgentSource::Custom,
                        aliases: Vec::new(),
                        global: ScopeDefinition {
                            enabled: true,
                            reads_standard: false,
                            private_path: Some(PathSpec::home(".custom/skills")),
                        },
                        project: ScopeDefinition {
                            enabled: false,
                            reads_standard: false,
                            private_path: None,
                        },
                        detection: DetectionSpec::AnyPathExists {
                            paths: vec![PathSpec::home(".custom")],
                        },
                        legacy_paths: Vec::new(),
                        adapter: AgentAdapter::Standard,
                    },
                    detection: DetectionState::Detected,
                    detection_reason: None,
                    global: scope.clone(),
                    project: scope,
                },
            )]),
        }
    }

    fn eve_runtime(project_path: &str) -> AgentRuntimeSnapshot {
        let id = AgentId::parse("eve").unwrap();
        let disabled = ResolvedAgentScope {
            enabled: false,
            reads_standard: false,
            standard_path: None,
            private_path: None,
            read_paths: Vec::new(),
            standard_presence: None,
            private_presence: None,
            legacy_paths: Vec::new(),
        };
        let project = ResolvedAgentScope {
            enabled: true,
            reads_standard: false,
            standard_path: None,
            private_path: None,
            read_paths: Vec::new(),
            standard_presence: None,
            private_presence: None,
            legacy_paths: Vec::new(),
        };
        AgentRuntimeSnapshot {
            registry_revision: "registry-1".to_string(),
            environment_revision: "environment-1".to_string(),
            environment: EnvironmentRef::Native,
            availability: EnvironmentStatus::Available,
            project_path: Some(project_path.to_string()),
            agents: BTreeMap::from([(
                id.clone(),
                ResolvedAgent {
                    definition: AgentDefinition {
                        id,
                        display_name: "Eve".to_string(),
                        source: AgentSource::Builtin,
                        aliases: Vec::new(),
                        global: ScopeDefinition {
                            enabled: false,
                            reads_standard: false,
                            private_path: None,
                        },
                        project: ScopeDefinition {
                            enabled: true,
                            reads_standard: false,
                            private_path: None,
                        },
                        detection: DetectionSpec::AnyPathExists {
                            paths: vec![
                                PathSpec::project("agent"),
                                PathSpec::project("package.json"),
                            ],
                        },
                        legacy_paths: Vec::new(),
                        adapter: AgentAdapter::Eve,
                    },
                    detection: DetectionState::Detected,
                    detection_reason: None,
                    global: disabled,
                    project,
                },
            )]),
        }
    }
}
