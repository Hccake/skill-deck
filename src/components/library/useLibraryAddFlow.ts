import { reconcileSelection, sourceWithSkill, type CandidateSelection } from '@/lib/source-discovery/source-selection';
import { useCallback, useMemo, useState } from 'react';
import type {
  AppError,
  EnvironmentRef,
  LibraryAddPreview,
  LibraryAddSkillResult,
  LibraryId,
  LibraryMembershipOutcome,
} from '@/bindings';
import {
  useSourceDiscovery,
  type SourceDiscoveryOutcome,
} from '@/hooks/useSourceDiscovery';
import type {
  LibraryWorkspaceInput,
  LibraryWorkspaceResult,
} from '@/lib/libraries/workspace';
import type { AddPreviewId, LibraryAddSession } from '@/lib/libraries/add';
import type { SearchSkill } from '@/components/skills/skill-search/SkillSearch';
import type { SourceSkillCandidate } from '@/components/source-discovery/SourceSkillSelectionPanel';

export interface LibraryAddTarget {
  environment: EnvironmentRef;
  environmentName: string;
  libraryId: LibraryId;
  libraryName: string;
}

export type LibraryAddPhase =
  | 'source'
  | 'selection'
  | 'preparing'
  | 'review'
  | 'executing'
  | 'result';

type ExecuteLibraryCommand = (
  command: LibraryWorkspaceInput,
) => Promise<LibraryWorkspaceResult>;

type PreparedAdd =
  | { id: AddPreviewId; preview: Omit<LibraryAddPreview, 'token'>; status: 'ready' }
  | { id: AddPreviewId; preview: null; status: 'retry' | 'expired' };

function review(add: LibraryAddSession | null): PreparedAdd | null {
  if (add?.status === 'retry' || add?.status === 'expired') return { id: add.id, preview: null, status: add.status };
  if (add?.status !== 'ready') return null;
  const { skills, membership, redirectedDownloadHost } = add.preview;
  return { id: add.id, preview: { skills, membership, redirectedDownloadHost }, status: 'ready' };
}

interface UseLibraryAddFlowOptions {
  target: LibraryAddTarget;
  existingSkillNames: ReadonlySet<string>;
  execute: ExecuteLibraryCommand;
  onClose: () => void;
}

export function useLibraryAddFlow({
  target,
  existingSkillNames: originalMembers,
  execute,
  onClose,
}: UseLibraryAddFlowOptions) {
  const discovery = useSourceDiscovery(target.environment);
  const {
    result: discoveryResult,
    selection: discoverySelection,
    discover: discoverSource,
    retry: retrySource,
    reset: resetDiscovery,
  } = discovery;
  const [phase, setPhase] = useState<LibraryAddPhase>('source');
  const [sourceInput, setSourceInputState] = useState('');
  const [selectionQuery, setSelectionQuery] = useState('');
  // 弹窗打开时的成员快照不会包含本轮已成功添加的项。
  const [addedNames, setAddedNames] = useState<string[]>([]);
  const existingSkillNames = useMemo(() => new Set([...originalMembers, ...addedNames]), [originalMembers, addedNames]);
  const [selection, setSelection] = useState<CandidateSelection>({ items: [], edited: false });
  const selectedCandidateIds = useMemo(() => selection.items
    .filter(skill => !existingSkillNames.has(skill.name))
    .map(skill => skill.relativePath), [selection.items, existingSkillNames]);
  const setSelectedCandidateIds = useCallback((ids: string[]) => {
    const paths = new Set(ids);
    const items = discoveryResult?.skills.filter(skill => paths.has(skill.relativePath)) ?? [];
    setSelection({ items, edited: true });
  }, [discoveryResult]);
  const [prepared, setPrepared] = useState<PreparedAdd | null>(null);
  const [redirectAcknowledged, setRedirectAcknowledged] = useState(false);
  const [results, setResults] = useState<LibraryAddSkillResult[]>([]);
  const [membershipOutcome, setMembershipOutcome] = useState<LibraryMembershipOutcome | null>(null);
  const [flowError, setFlowError] = useState<AppError | null>(null);
  const [flowIssue, setFlowIssue] = useState<'writeBlocked' | 'previewMissing' | 'unconfirmed' | null>(null);

  const candidates = useMemo<SourceSkillCandidate[]>(() => (
    discoveryResult?.skills.map((skill) => {
      const exists = existingSkillNames.has(skill.name);
      return {
        candidateId: skill.relativePath,
        name: skill.name,
        description: skill.description,
        relativePath: skill.relativePath,
        groupName: skill.pluginName,
        selectable: !exists,
        statusLabel: exists ? 'alreadyInLibrary' : undefined,
      };
    }) ?? []
  ), [discoveryResult, existingSkillNames]);

  const selectableCount = useMemo(
    () => candidates.reduce((count, candidate) => count + Number(candidate.selectable), 0),
    [candidates],
  );

  const agentIntentIgnored = Boolean(
    discoverySelection
    && (
      discoverySelection.agentSelectionIntent.wildcardRequested
      || discoverySelection.agentSelectionIntent.explicitAgentIds.length > 0
    )
  );

  const setSourceInput = useCallback((value: string) => {
    setSourceInputState(value);
    setSelectionQuery('');
    setSelection({ items: [], edited: false });
    setPrepared(null);
    setRedirectAcknowledged(false);
    setResults([]);
    setMembershipOutcome(null);
    setFlowError(null);
    setFlowIssue(null);
    setPhase('source');
    resetDiscovery();
  }, [resetDiscovery]);

  const acceptDiscovery = useCallback((outcome: SourceDiscoveryOutcome | null) => {
    if (!outcome) return false;
    const available = outcome.result.skills.filter(skill => !existingSkillNames.has(skill.name));
    setSelection(previous => reconcileSelection(available, outcome.selection, previous));
    setPrepared(null);
    setRedirectAcknowledged(false);
    setSelectionQuery('');
    setFlowError(null);
    setFlowIssue(null);
    setPhase('selection');
    return true;
  }, [existingSkillNames]);

  const readSource = useCallback(async () => {
    if (!sourceInput.trim()) return false;
    return acceptDiscovery(await discoverSource(sourceInput));
  }, [acceptDiscovery, discoverSource, sourceInput]);

  const retryDiscovery = useCallback(async () => (
    acceptDiscovery(await retrySource())
  ), [acceptDiscovery, retrySource]);

  const selectSearchResult = useCallback(async (skill: SearchSkill) => {
    const nextSource = sourceWithSkill(skill.source, skill.name);
    setSourceInput(nextSource);
    return acceptDiscovery(await discoverSource(nextSource));
  }, [acceptDiscovery, discoverSource, setSourceInput]);

  const prepare = useCallback(async () => {
    const result = discoveryResult;
    const selected = new Set(selectedCandidateIds);
    if (!result || selected.size === 0) return;
    setPhase('preparing');
    setFlowError(null);
    setFlowIssue(null);
    const outcome = await execute({
      kind: 'addSkills',
      libraryId: target.libraryId,
      discovery: result,
      skillPaths: result.skills
        .filter((skill) => selected.has(skill.relativePath))
        .map((skill) => skill.relativePath),
    });
    if (outcome.status === 'failed') {
      setFlowError(outcome.error);
      setPhase(outcome.error.kind === 'stalePayload' ? 'source' : 'selection');
      return;
    }
    if (outcome.status === 'notRun') {
      setFlowIssue(outcome.reason === 'superseded' ? 'previewMissing' : 'writeBlocked');
      setPhase('selection');
      return;
    }
    const current = review(outcome.snapshot.add);
    if (!current?.preview) {
      setFlowIssue('previewMissing');
      setPhase('selection');
      return;
    }
    setPrepared(current);
    setRedirectAcknowledged(false);
    setPhase('review');
  }, [discoveryResult, execute, selectedCandidateIds, target.libraryId]);

  const refresh = useCallback(async (id: AddPreviewId) => {
    setPhase('preparing');
    setRedirectAcknowledged(false);
    setFlowIssue(null);
    setFlowError(null);
    const refreshed = await execute({ kind: 'retryAddPreview', id });
    if (refreshed.status === 'notRun') {
      setPrepared(null);
      setFlowIssue(refreshed.reason === 'superseded' ? 'previewMissing' : 'writeBlocked');
      setPhase('selection');
      return;
    }
    setPrepared(review(refreshed.snapshot.add));
    if (refreshed.status === 'failed') {
      setFlowError(refreshed.error);
      if (refreshed.error.kind === 'stalePayload') {
        setPrepared(null);
        setPhase('source');
        return;
      }
    }
    setPhase('review');
  }, [execute]);

  const executePrepared = useCallback(async () => {
    if (!prepared?.preview) return;
    setPhase('executing');
    setFlowError(null);
    setFlowIssue(null);
    const outcome = await execute({
      kind: 'confirmAddSkills',
      id: prepared.id,
      acknowledgeRedirect: redirectAcknowledged,
    });
    if (outcome.status === 'notRun') {
      setFlowIssue(outcome.reason === 'superseded' ? 'previewMissing' : 'writeBlocked');
      if (outcome.reason === 'superseded') setPrepared(null);
      setPhase(outcome.reason === 'superseded' ? 'selection' : 'review');
      return;
    }
    setRedirectAcknowledged(false);
    setPrepared(review(outcome.snapshot.add));
    if (outcome.status === 'failed') {
      if (outcome.snapshot.add?.status === 'retry') {
        if (outcome.error.kind === 'staleContext') {
          await refresh(outcome.snapshot.add.id);
        } else {
          setFlowError(outcome.error);
          setPhase('review');
        }
        return;
      }
      setFlowError(outcome.error);
      if (outcome.error.kind === 'stalePayload') {
        setPhase('source');
        return;
      }
      // 没有拿到提交回执时，先读取原目标，不自动重发写入。
      await execute({ kind: 'load', preferredLibraryId: target.libraryId });
      setFlowIssue('unconfirmed');
      setPhase('review');
      return;
    }
    const { lastAddResults, membershipOutcomes, add, catalogError } = outcome.snapshot;
    const added = lastAddResults.filter(item => item.status === 'succeeded');
    if (added.length) setAddedNames(current => [...new Set([...current, ...added.map(item => item.skillName)])]);
    setResults(lastAddResults);
    setMembershipOutcome(membershipOutcomes[target.libraryId] ?? null);
    setFlowError(add?.status === 'retry' || add?.status === 'expired' ? add.error : catalogError);
    setPhase('result');
  }, [execute, prepared, redirectAcknowledged, refresh, target.libraryId]);

  const retryFailed = useCallback(async () => {
    if (!prepared) return;
    if (prepared.status === 'expired') {
      setPhase('source');
      return;
    }
    if (prepared.status === 'retry') {
      await refresh(prepared.id);
      return;
    }
    setRedirectAcknowledged(false);
    setPhase('review');
  }, [prepared, refresh]);

  const discard = useCallback(async () => {
    if (prepared) await execute({ kind: 'discardAddSkills', id: prepared.id });
    setPrepared(null);
  }, [execute, prepared]);

  const back = useCallback(async () => {
    if (phase === 'review') {
      await discard();
      setRedirectAcknowledged(false);
      setFlowError(null);
      setFlowIssue(null);
      setPhase('selection');
    } else if (phase === 'selection') {
      setFlowError(null);
      setFlowIssue(null);
      setPhase('source');
    }
  }, [discard, phase]);

  const close = useCallback(async () => {
    if (phase === 'preparing' || phase === 'executing') return;
    resetDiscovery();
    await discard();
    onClose();
  }, [discard, onClose, phase, resetDiscovery]);

  return {
    phase,
    sourceInput,
    selectionQuery,
    selectedCandidateIds,
    selectionNotice: selection.notice,
    candidates,
    selectableCount,
    prepared,
    redirectAcknowledged,
    results,
    membershipOutcome,
    flowError,
    flowIssue,
    discovery,
    agentIntentIgnored,
    setSourceInput,
    setSelectionQuery,
    setSelectedCandidateIds,
    setRedirectAcknowledged,
    readSource,
    retryDiscovery,
    selectSearchResult,
    prepare,
    executePrepared,
    retryFailed,
    back,
    close,
  };
}

export type LibraryAddFlow = ReturnType<typeof useLibraryAddFlow>;
export type { ExecuteLibraryCommand };
