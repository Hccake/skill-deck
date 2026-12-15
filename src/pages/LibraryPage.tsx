import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type Dispatch,
  type SetStateAction,
} from 'react';
import {
  BookOpen,
  Check,
  ArrowUpCircle,
  CircleAlert,
  Library,
  Plus,
  RefreshCw,
  Search,
  X,
} from 'lucide-react';
import { useSearchParams } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { DownloadSourceRoute } from '@/components/source-discovery/DownloadSourceRoute';
import { SourcePathChange } from '@/components/skills/SourcePathChange';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { ScrollArea } from '@/components/ui/scroll-area';
import { TooltipProvider } from '@/components/ui/tooltip';
import { OverflowTooltip } from '@/components/ui/overflow-tooltip';
import { SkillsWorkspace } from '@/components/skills/SkillsWorkspace';
import { useLayoutStore } from '@/stores/layout';
import { useSkillListKeyboard } from '@/hooks/useSkillListKeyboard';
import {
  LibraryCompactItem,
  LibraryAddDialog,
  DeleteLibraryDialog,
  LibrarySidebar,
  LibrarySkillCard,
  LibrarySkillDetailPanel,
  LibraryUsageLine,
  MembershipImpactSummary,
  MembershipOutcomeSummary,
} from '@/components/library';
import { useLibraryWorkspace } from '@/hooks/useLibraryWorkspace';
import { useBusinessWriteBlocked } from '@/hooks/useBusinessWriteBlocked';
import { useWorkspaceContextStore } from '@/stores/workspace-context';
import { useEnvironmentStore } from '@/stores/environment';
import { environmentKey } from '@/lib/context';
import { environmentDisplayName } from '@/lib/environments/presentation';
import { cn } from '@/lib/utils';
import { formatAppError } from '@/utils/format-app-error';
import { membershipNeedsAttention } from '@/lib/libraries/membership';
import { readLibrarySkillContent } from '@/hooks/useTauriApi';
import { useDialogReturnFocus } from '@/hooks/useDialogReturnFocus';
import { useLibraryUpdateWorkflow } from '@/workflows/library-update';
import { libraryUpdateDisplayStatuses } from '@/lib/libraries/update-progress';
import {
  formatLibraryUpdateSummaryItems,
  summarizeLibraryUpdates,
} from '@/lib/libraries/update-summary';
import type {
  AppError,
  EnvironmentRef,
  SkillLibraryDetail,
  LibraryId,
  SkillLibrarySummary,
} from '@/bindings';
import type {
  ExecuteLibraryCommand,
  LibraryAddTarget,
} from '@/components/library/useLibraryAddFlow';
import {
  captureLibraryDeletion,
  type LibraryDeletionRequest,
} from '@/workflows/library-deletion';

function useLibraryViewState<T>(
  key: string,
  initialValue: T,
): [T, Dispatch<SetStateAction<T>>] {
  const [stored, setStored] = useState(() => ({ key, value: initialValue }));
  const value = stored.key === key ? stored.value : initialValue;
  const setValue = useCallback<Dispatch<SetStateAction<T>>>((next) => {
    setStored((current) => {
      const currentValue = current.key === key ? current.value : initialValue;
      return {
        key,
        value: typeof next === 'function'
          ? (next as (previous: T) => T)(currentValue)
          : next,
      };
    });
  }, [initialValue, key]);
  return [value, setValue];
}

function useLibraryContent(
  environment: EnvironmentRef,
  workspace: ReturnType<typeof useLibraryWorkspace>,
  localViewKey: string,
) {
  const detailOpen = useLayoutStore((state) => state.libraryDetailOpen);
  const setDetailOpen = useLayoutStore((state) => state.setLibraryDetailOpen);
  const [selectedSkillName, setSelectedSkillName] = useLibraryViewState<string | null>(
    localViewKey,
    null,
  );
  const [skillContent, setSkillContent] = useLibraryViewState<string | null>(localViewKey, null);
  const [loadingContent, setLoadingContent] = useLibraryViewState(localViewKey, false);
  const [contentError, setContentError] = useLibraryViewState(localViewKey, false);

  const contentRequestId = useRef(0);
  const contentRevision = useRef<{ view: string; name: string; hash: string | undefined } | null>(null);

  useEffect(() => {
    contentRequestId.current += 1;
  }, [localViewKey]);

  const openSkillContent = useCallback(async (skillName: string, reload = false) => {
    const libraryId = workspace.selectedLibraryId;
    if (!libraryId) return;
    if (!reload && selectedSkillName === skillName && (skillContent !== null || loadingContent)) return;
    contentRevision.current = { view: localViewKey, name: skillName,
      hash: workspace.detail?.skills.find(skill => skill.name === skillName)?.contentHash };
    const requestId = ++contentRequestId.current;
    setDetailOpen(true);
    setSelectedSkillName(skillName);
    if (selectedSkillName !== skillName) setSkillContent(null);
    setLoadingContent(true);
    setContentError(false);
    try {
      const content = await readLibrarySkillContent(environment, libraryId, skillName);
      if (requestId === contentRequestId.current) setSkillContent(content);
    } catch {
      if (requestId === contentRequestId.current) setContentError(true);
    } finally {
      if (requestId === contentRequestId.current) setLoadingContent(false);
    }
  }, [environment, workspace.selectedLibraryId, workspace.detail, localViewKey, selectedSkillName, skillContent, loadingContent, setSelectedSkillName, setSkillContent, setContentError, setDetailOpen, setLoadingContent]);

  const closeDetail = () => {
    contentRequestId.current += 1;
    setSelectedSkillName(null);
    setSkillContent(null);
    setLoadingContent(false);
    setContentError(false);
    setDetailOpen(false);
  };

  const selectedSkill = useMemo(() => {
    if (!selectedSkillName || !workspace.detail) return null;
    return workspace.detail.skills.find((s) => s.name === selectedSkillName) ?? null;
  }, [selectedSkillName, workspace.detail]);

  const selectedContentHash = selectedSkill?.contentHash;
  useEffect(() => {
    const previous = contentRevision.current;
    if (selectedSkillName && selectedContentHash !== undefined && previous
      && previous.view === localViewKey && previous.name === selectedSkillName
      && previous.hash !== selectedContentHash) {
      void openSkillContent(selectedSkillName, true);
    }
  }, [localViewKey, selectedSkillName, selectedContentHash, openSkillContent]);

  return {
    detailOpen, selectedSkillName, setSelectedSkillName, selectedSkill,
    skillContent, loadingContent, contentError, openSkillContent, closeDetail,
  };
}

function useLibraryUpdateSummary(detail: SkillLibraryDetail | null) {
  const { t } = useTranslation();
  const rawChecks = useLibraryUpdateWorkflow((state) => state.checks);
  const checkSources = useLibraryUpdateWorkflow((state) => state.sources);
  const updateError = useLibraryUpdateWorkflow((state) => state.hasError);
  const checkUpdates = useLibraryUpdateWorkflow((state) => state.check);
  const checks = useMemo(() => {
    const fingerprints = new Map(detail?.skills.map((skill) => [skill.name, skill.comparisonFingerprint]));
    return Object.fromEntries(Object.entries(rawChecks).filter(([name, check]) =>
      fingerprints.has(name) && fingerprints.get(name) === check.comparisonFingerprint));
  }, [rawChecks, detail]);

  const [coverageRevision, refreshCheckCoverage] = useState(0);
  useEffect(() => {
    const now = Date.now();
    const deadlines = checkSources.map(source => source.expiresAtEpochMs).filter((deadline): deadline is number => deadline != null && deadline > now);
    if (!deadlines.length) return;
    const timer = setTimeout(() => refreshCheckCoverage(version => version + 1), Math.min(...deadlines) - now + 1);
    return () => clearTimeout(timer);
  }, [checkSources, coverageRevision]);
  const updateSummaryItems = formatLibraryUpdateSummaryItems(
    summarizeLibraryUpdates(checks, updateError, detail?.skills ?? [], checkSources), t,
  );
  const updateSummary = updateSummaryItems.map((item) => item.text).join(' · ');
  const firstWarningSummaryIndex = updateSummaryItems.findIndex((item) => item.tone === 'warning');

  // 检查完成且没有发现更新时，按钮就地换成 ✓，800ms 后恢复——与 Skills 页同一反馈。
  const [checkDone, setCheckDone] = useState(false);
  const hideCheckDoneTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => () => {
    if (hideCheckDoneTimerRef.current) clearTimeout(hideCheckDoneTimerRef.current);
  }, []);

  const handleCheckUpdates = useCallback(async () => {
    await checkUpdates();
    const state = useLibraryUpdateWorkflow.getState();
    const checkedSkills = Object.values(state.checks);
    if (state.hasError) return;
    const summary = summarizeLibraryUpdates(state.checks, state.hasError, detail?.skills ?? [], state.sources);
    if (!summary.coverageComplete || !checkedSkills.length || checkedSkills.some((check) => check.status !== 'upToDate')) return;
    if (hideCheckDoneTimerRef.current) clearTimeout(hideCheckDoneTimerRef.current);
    setCheckDone(true);
    hideCheckDoneTimerRef.current = setTimeout(() => {
      setCheckDone(false);
      hideCheckDoneTimerRef.current = null;
    }, 800);
  }, [checkUpdates, detail]);

  // 次要维护操作成组，样式与 Skills 页区域头一致：低调的 ghost，hover 才转主色。
  return { checks, updateSummaryItems, updateSummary, firstWarningSummaryIndex, checkDone, handleCheckUpdates };
}

export function LibraryPage() {
  const { t } = useTranslation();
  const detailDialogFocus = useDialogReturnFocus();
  const cancelUpdateRef = useRef<HTMLButtonElement>(null);
  const updateTriggerRef = useRef<string | null>(null);
  const [searchParams, setSearchParams] = useSearchParams();
  const requestedLibraryId = searchParams.get('library');
  const requestedSkillName = searchParams.get('skill');
  const environment = useWorkspaceContextStore((state) => state.selectedContext.environment);
  const environments = useEnvironmentStore((state) => state.environments);
  const workspace = useLibraryWorkspace(environment);
  const localViewKey = `${environmentKey(environment)}:${workspace.selectedLibraryId ?? ''}`;

  // 选择先提交到 Workspace，下面的路由协调 effect 再同步实际选中项。
  const selectLibrary = useCallback((libraryId: LibraryId) => {
    return workspace.execute({ kind: 'select', libraryId });
  }, [workspace]);
  const writeBlocked = useBusinessWriteBlocked();
  const { checks, updateSummaryItems, updateSummary, firstWarningSummaryIndex, checkDone, handleCheckUpdates } =
    useLibraryUpdateSummary(workspace.detail);
  const updatePhase = useLibraryUpdateWorkflow((state) => state.phase);
  const reacquiring = useLibraryUpdateWorkflow((state) => state.intent === 'reacquire');
  const updateAppError = useLibraryUpdateWorkflow((state) => state.error);
  const pendingUpdate = useLibraryUpdateWorkflow((state) => state.pending);
  const downloadRedirects = pendingUpdate?.downloadRedirects ?? [];
  const unmappedDownloadHosts = pendingUpdate?.redirectedDownloadHosts.filter(host => !downloadRedirects.some(item => item.redirect.actualHost === host)) ?? [];
  const lastResults = useLibraryUpdateWorkflow((state) => state.lastResults);
  const activateUpdate = useLibraryUpdateWorkflow((state) => state.activate);
  const prepareUpdates = useLibraryUpdateWorkflow((state) => state.prepare);
  const confirmUpdates = useLibraryUpdateWorkflow((state) => state.confirm);
  const cancelUpdates = useLibraryUpdateWorkflow((state) => state.cancel);
  const resetUpdates = useLibraryUpdateWorkflow((state) => state.reset);
  const startUpdates = useCallback((names: string[], returnTarget: string, intent: 'update' | 'reacquire' = 'update') => {
    updateTriggerRef.current = returnTarget;
    return prepareUpdates(names, intent);
  }, [prepareUpdates]);

  const [nameDialog, setNameDialog] = useState<{ mode: 'create' | 'rename'; id?: LibraryId } | null>(null);
  const [name, setName] = useState('');
  const [nameError, setNameError] = useState<AppError | null>(null);
  const [addRequest, setAddRequest] = useState<{
    target: LibraryAddTarget;
    existingSkillNames: ReadonlySet<string>;
    execute: ExecuteLibraryCommand;
  } | null>(null);
  // 读取来源、移除成员和删除库的失败原因不同，不能共用一句通用文案。
  const [pageError, setPageError] = useLibraryViewState<{
    scope: 'remove'; error: AppError;
  } | null>(localViewKey, null);
  const [removeSkillName, setRemoveSkillName] = useLibraryViewState<string | null>(
    localViewKey,
    null,
  );
  const [deleteRequest, setDeleteRequest] = useState<LibraryDeletionRequest | null>(null);
  const [query, setQuery] = useLibraryViewState(localViewKey, '');
  const {
    detailOpen, selectedSkillName, setSelectedSkillName, selectedSkill,
    skillContent, loadingContent, contentError, openSkillContent, closeDetail,
  } = useLibraryContent(environment, workspace, localViewKey);
  const keyboard = useSkillListKeyboard({ compact: detailOpen, selectedKey: selectedSkillName, contextKey: localViewKey });
  const addTriggerRef = useRef<HTMLButtonElement | null>(null);
  const committedRouteKeyRef = useRef<string | null>(null);
  const routeSyncKey = `${environmentKey(environment)}:${requestedLibraryId ?? ''}`;

  useEffect(() => {
    if (
      committedRouteKeyRef.current === routeSyncKey
      && workspace.selectedLibraryId === requestedLibraryId
    ) return undefined;
    let ignored = false;
    void workspace.execute({ kind: 'load' }).then(async (result) => {
      if (result.status !== 'succeeded') return;
      let loaded = result.snapshot;
      if (
        !ignored
        && requestedLibraryId
        && loaded.catalog?.libraries.some((library) => library.id === requestedLibraryId)
        && loaded.selectedLibraryId !== requestedLibraryId
      ) {
        const selected = await workspace.execute({ kind: 'select', libraryId: requestedLibraryId });
        if (selected.status === 'succeeded') loaded = selected.snapshot;
      }
      if (!ignored) {
        const selectedLibraryId = loaded.selectedLibraryId ?? null;
        const committedKey = `${environmentKey(environment)}:${selectedLibraryId ?? ''}`;
        committedRouteKeyRef.current = committedKey;
        if (requestedLibraryId !== selectedLibraryId) {
          setSearchParams((current) => {
            const next = new URLSearchParams(current);
            if (selectedLibraryId) next.set('library', selectedLibraryId);
            else next.delete('library');
            return next;
          }, { replace: true });
        }
      }
    });
    return () => { ignored = true; };
  }, [environment, requestedLibraryId]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (workspace.phase !== 'ready' || workspace.catalog === null) return;
    if (committedRouteKeyRef.current !== routeSyncKey) return;
    if (requestedLibraryId === workspace.selectedLibraryId) return;
    const nextRouteKey = `${environmentKey(environment)}:${workspace.selectedLibraryId ?? ''}`;
    committedRouteKeyRef.current = nextRouteKey;
    setSearchParams((current) => {
      const next = new URLSearchParams(current);
      if (workspace.selectedLibraryId) next.set('library', workspace.selectedLibraryId);
      else next.delete('library');
      return next;
    }, { replace: true });
  }, [environment, requestedLibraryId, routeSyncKey, setSearchParams, workspace.catalog, workspace.phase, workspace.selectedLibraryId]);

  useEffect(() => {
    activateUpdate(environment, workspace.selectedLibraryId);
  }, [activateUpdate, environment, workspace.selectedLibraryId]);

  useEffect(() => () => resetUpdates(), [resetUpdates]);

  const updateBusy = updatePhase === 'checking'
    || updatePhase === 'preparing'
    || updatePhase === 'executing';
  const busy = writeBlocked || workspace.phase === 'writing' || updateBusy;
  const removePreview = workspace.pendingRetire?.libraryId === workspace.selectedLibraryId
    && workspace.pendingRetire.skillName === removeSkillName
    ? workspace.pendingRetire.preview
    : null;
  const membershipLibraryId = workspace.detail?.id === workspace.selectedLibraryId
    ? workspace.selectedLibraryId
    : null;
  const recordedMembership = membershipLibraryId
    ? workspace.membershipOutcomes[membershipLibraryId]
    : undefined;
  const pendingUsages = membershipLibraryId
    ? workspace.detail?.usages.filter((usage) => usage.state === 'pendingAdjustment') ?? []
    : [];
  const membershipOutcome = membershipNeedsAttention(recordedMembership)
    ? recordedMembership
    : pendingUsages.length > 0 ? {
      scopes: pendingUsages.map((usage) => ({ context: usage.context, state: 'pending' as const, error: null })),
      cleanup: [],
      snapshotError: null,
    } : null;

  const submitName = async () => {
    if (!nameDialog || !name.trim()) return;
    setNameError(null);
    let result;
    if (nameDialog.mode === 'create') {
      result = await workspace.execute({ kind: 'create', name });
    } else if (nameDialog.id) {
      result = await workspace.execute({ kind: 'rename', libraryId: nameDialog.id, name });
    } else return;
    if (result.status === 'failed') {
      setNameError(result.error);
      return;
    }
    if (result.status === 'notRun') return;
    setNameDialog(null);
    setName('');
  };

  const openAddDialog = (trigger: HTMLButtonElement) => {
    const detail = workspace.detail;
    if (!detail || !workspace.selectedLibraryId || busy) return;
    addTriggerRef.current = trigger;
    const environmentEntry = environments.find(
      (entry) => environmentKey(entry.environment) === environmentKey(environment),
    );
    const environmentName = environmentEntry
      ? environmentDisplayName(environmentEntry, t)
      : environment.kind === 'wsl'
        ? t('context.environmentWslName', { environment: environment.distro_name })
        : t('libraries.addFlow.environment.native');
    setAddRequest({
      target: {
        environment,
        environmentName,
        libraryId: workspace.selectedLibraryId,
        libraryName: detail.name,
      },
      existingSkillNames: new Set(detail.skills.map((skill) => skill.name)),
      execute: workspace.execute,
    });
  };

  useEffect(() => {
    if (!requestedSkillName || workspace.detailPhase !== 'ready'
      || workspace.selectedLibraryId !== requestedLibraryId
      || workspace.detail?.id !== requestedLibraryId) return;
    if (workspace.detail.skills.some((skill) => skill.name === requestedSkillName)) {
      void openSkillContent(requestedSkillName);
    }
    setSearchParams((current) => {
      const next = new URLSearchParams(current);
      next.delete('skill');
      return next;
    }, { replace: true });
  }, [requestedSkillName, requestedLibraryId, workspace.detailPhase, workspace.selectedLibraryId, workspace.detail, openSkillContent, setSearchParams]);

  const applyUpdates = async () => {
    const response = await confirmUpdates();
    if (response) {
      const libraryId = response.library?.id ?? workspace.selectedLibraryId;
      if (libraryId) await workspace.execute({ kind: 'select', libraryId });
    }
  };

  const submitSkillRemoval = async () => {
    const libraryId = workspace.selectedLibraryId;
    const requestedSkillName = removeSkillName;
    const removePreview = workspace.pendingRetire?.preview;
    if (!libraryId || !requestedSkillName || !removePreview) return;
    setPageError(null);
    const result = await workspace.execute({ kind: 'confirmRetire' });
    if (result.status === 'failed') {
      if (result.error.kind === 'staleContext') {
        const refreshed = await workspace.execute({
          kind: 'prepareRetire',
          libraryId,
          skillName: requestedSkillName,
        });
        if (refreshed.status === 'failed') {
          setPageError({ scope: 'remove', error: refreshed.error });
        }
      } else {
        setPageError({ scope: 'remove', error: result.error });
      }
      return;
    }
    if (result.status === 'notRun') return;
    setRemoveSkillName(null);
    if (selectedSkillName === requestedSkillName) {
      setSelectedSkillName(null);
    }
  };

  const openSkillRemoval = async (skillName: string) => {
    const libraryId = workspace.selectedLibraryId;
    if (!libraryId || busy) return;
    setRemoveSkillName(skillName);
    setPageError(null);
    const result = await workspace.execute({
      kind: 'prepareRetire',
      libraryId,
      skillName,
    });
    if (result.status === 'failed') {
      setPageError({ scope: 'remove', error: result.error });
    }
  };

  const retryMembership = async (libraryId: string | null) => {
    if (!libraryId || libraryId !== workspace.selectedLibraryId || busy) return;
    setPageError(null);
    const result = await workspace.execute({
      kind: 'resumeMembership',
      libraryId,
    });
    if (result.status === 'failed') {
      setPageError({ scope: 'remove', error: result.error });
    }
  };

  const visibleSkills = useMemo(() => {
    const normalized = query.trim().toLocaleLowerCase();
    return workspace.detail?.skills.filter((skill) => !normalized || [skill.name, skill.description, skill.source]
      .some((value) => value.toLocaleLowerCase().includes(normalized))) ?? [];
  }, [workspace.detail?.skills, query]);

  const availableUpdates = useMemo(() => (
    Object.values(checks)
      .filter((check) => check.status === 'updateAvailable' && visibleSkills.some((skill) => skill.name === check.name))
      .map((check) => check.name)
  ), [checks, visibleSkills]);

  // 批次内的成员共享当前阶段，卡片据此显示进度条；与 Skills 页同一模型。
  const memberUpdateStatuses = useMemo(
    () => libraryUpdateDisplayStatuses(updatePhase, pendingUpdate?.request.skillNames ?? [], Object.fromEntries(Object.entries(lastResults).map(([name, result]) => [name, result.status]))),
    [updatePhase, pendingUpdate, lastResults],
  );

  const compact = detailOpen;

  const libraryActions = (
    <div className="flex items-center gap-0.5">
      {availableUpdates.length > 0 ? (
        <OverflowTooltip content={t('libraries.updateCount', { count: availableUpdates.length })}>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              className="library-secondary-action h-7 cursor-pointer gap-1.5 px-2 text-xs font-medium text-muted-foreground transition-colors hover:bg-primary/10 hover:text-primary"
              onClick={() => void startUpdates(availableUpdates, 'batch')}
              disabled={busy}
              data-library-update="batch"
              aria-label={t('libraries.updateCount', { count: availableUpdates.length })}
            >
              <ArrowUpCircle className="size-3.5 shrink-0" aria-hidden="true" />
              <span className="library-secondary-action-label" data-tooltip-label>
                {t('libraries.updateCount', { count: availableUpdates.length })}
              </span>
            </Button>
        </OverflowTooltip>
      ) : null}

      {workspace.detail?.skills.some((skill) => skill.updateCapability?.canCheckForUpdates !== false) ? (
        checkDone && availableUpdates.length === 0 ? (
          <span className="inline-flex h-7 items-center justify-center gap-1.5 px-2 text-xs font-medium text-emerald-700 dark:text-success">
            <Check className="size-3.5" aria-hidden="true" />
            <span className="library-secondary-action-label">{t('skills.checkUpToDate')}</span>
          </span>
        ) : (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className="library-secondary-action h-7 cursor-pointer gap-1.5 px-2 text-xs font-medium text-muted-foreground transition-colors hover:bg-primary/10 hover:text-primary"
            onClick={() => void handleCheckUpdates()}
            disabled={busy}
            aria-busy={updatePhase === 'checking'}
            aria-label={t('libraries.checkUpdates')}
          >
            <RefreshCw
              className={cn('size-3.5 shrink-0', updatePhase === 'checking' && 'animate-spin')}
              aria-hidden="true"
            />
            <span className="library-secondary-action-label">{t('libraries.checkUpdates')}</span>
          </Button>
        )
      ) : null}
    </div>
  );
  return (
    <TooltipProvider>
      <SkillsWorkspace
        kind="library"
        contextKey={localViewKey}
        detailOpen={detailOpen}
        onCloseDetail={closeDetail}
        sidebar={(
        <LibrarySidebar
          libraries={workspace.catalog?.libraries ?? []}
          usageProjection={workspace.catalog?.usageProjection}
          selectedLibraryId={workspace.selectedLibraryId}
          busy={busy}
          onSelectLibrary={(id) => void selectLibrary(id)}
          onCreateLibrary={() => {
            setName('');
            setNameError(null);
            setNameDialog({ mode: 'create' });
          }}
          onRenameLibrary={(lib: SkillLibrarySummary) => {
            setName(lib.name);
            setNameError(null);
            setNameDialog({ mode: 'rename', id: lib.id });
          }}
          onDeleteLibrary={(library) => {
            setDeleteRequest(captureLibraryDeletion(environment, library));
          }}
        />
        )}
        detail={selectedSkill ? (
          <LibrarySkillDetailPanel
            key={`${localViewKey}:${selectedSkill.name}`}
            documentKey={`${localViewKey}:${selectedSkill.name}`}
            returnPath={`/libraries?${new URLSearchParams({ library: workspace.selectedLibraryId ?? '', skill: selectedSkill.name }).toString()}`}
            skill={selectedSkill}
            check={checks[selectedSkill.name]}
            result={lastResults[selectedSkill.name]}
            content={skillContent}
            loading={loadingContent}
            contentError={contentError}
            busy={busy}
            onClose={closeDetail}
            onUpdate={(name) => void startUpdates([name], `detail:${name}`)}
            onReacquire={(name) => void startUpdates([name], `reacquire:${name}`, 'reacquire')}
            onRemove={(name) => void openSkillRemoval(name)}
            onRetry={() => void openSkillContent(selectedSkill.name, true)}
          />
        ) : null}
        header={(navigation) => <>
        {workspace.catalogError && workspace.catalog ? (
          <div role="alert" className="library-workspace-gutter flex shrink-0 items-center justify-between gap-3 py-2 text-sm text-destructive">
            <div className="min-w-0">
              <p>{t('libraries.loadError')}</p>
              <p className="break-words text-xs">{formatAppError(workspace.catalogError, t)}</p>
            </div>
            <Button
              size="sm"
              variant="ghost"
              className="h-7 shrink-0"
              onClick={() => void workspace.execute({ kind: 'load' })}
            >
              <RefreshCw className="size-3.5" aria-hidden="true" />
              {t('common.retry')}
            </Button>
          </div>
        ) : null}
        {workspace.catalog && !workspace.catalog.usageInventoryComplete ? (
          <div
            role="status"
            className="library-workspace-gutter flex shrink-0 items-center gap-2 py-2 text-xs text-warning"
          >
            <CircleAlert className="size-3.5 shrink-0" aria-hidden="true" />
            <span>{t('libraries.usage.inventoryIncomplete', {
              count: workspace.catalog.usageInventoryProblemCount,
            })}</span>
          </div>
        ) : null}
        {workspace.detail ? (
          <>
            {/* 库工作区工具条由主工作区宽度控制。最窄档使用固定双行，避免自由换行导致跳动。 */}
            <div role="region" aria-label={workspace.detail.name} className="library-workspace-header library-workspace-gutter shrink-0 py-2 border-b border-border/40">
              <div className="library-header-identity">
                {navigation}
                <h2 className="min-w-0 shrink truncate text-sm font-semibold tracking-normal text-foreground">
                  <span className="truncate">{workspace.detail.name}</span>
                </h2>
                <span className="shrink-0 text-xs font-medium tabular-nums text-muted-foreground">
                  {t('libraries.skillCount', { count: workspace.detail.skills.length })}
                </span>

              </div>

              {/* Skill 维护状态在前，应用关系在后，两个口径不再插入彼此。 */}
              <div className="library-header-facts text-xs text-muted-foreground">
                <span className="shrink-0 text-border" aria-hidden="true">·</span>
                {updateSummary ? (
                  <>
                    <OverflowTooltip content={updateSummary}>
                        <span
                          className="library-update-summary inline-flex min-w-0 items-center gap-1 truncate rounded-sm tabular-nums outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
                          role="status"
                          tabIndex={0}
                          aria-label={updateSummary}
                          aria-live="polite"
                          aria-atomic="true"
                        >
                          {updateSummaryItems.map((item, index) => (
                            <span
                              key={`${item.tone}:${item.text}`}
                              className={cn(
                                'inline-flex min-w-0 items-center gap-1 font-medium',
                                item.tone === 'accent' && 'text-primary',
                                item.tone === 'warning' && 'text-amber-800 dark:text-warning',
                                item.tone === 'neutral' && 'text-muted-foreground',
                              )}
                            >
                              {index > 0 ? (
                                <span className="shrink-0 text-border" aria-hidden="true">·</span>
                              ) : null}
                              {index === firstWarningSummaryIndex ? (
                                <CircleAlert className="size-3.5 shrink-0" aria-hidden="true" />
                              ) : null}
                              <span className="truncate">{item.text}</span>
                            </span>
                          ))}
                        </span>
                    </OverflowTooltip>
                    <span className="shrink-0 text-border" aria-hidden="true">·</span>
                  </>
                ) : null}
                <LibraryUsageLine usages={workspace.detail.usages} />
              </div>

              <div className="library-header-actions flex shrink-0 items-center gap-2">
                {libraryActions}
                <Button
                  type="button"
                  variant="secondary"
                  size="sm"
                  className="h-7 shrink-0 cursor-pointer gap-1.5 border border-transparent bg-primary/[0.04] px-2.5 text-xs font-semibold text-primary/80 shadow-none transition-colors hover:bg-primary/10 hover:text-primary sm:px-3"
                  onClick={(event) => openAddDialog(event.currentTarget)}
                  disabled={busy}
                  aria-label={t('libraries.addSkill')}
                >
                  <Plus className="size-3.5 shrink-0" aria-hidden="true" />
                  <span>{t('libraries.addSkill')}</span>
                </Button>
              </div>
            </div>

            {updateAppError && !pendingUpdate ? <p className="px-4 py-2 text-sm text-destructive" role="alert">{formatAppError(updateAppError, t)}</p> : null}
          </>
        ) : navigation ? (
          <div className="library-workspace-header library-workspace-gutter shrink-0 border-b py-2">
            {navigation}
            <span className="min-w-0 truncate text-sm font-semibold">
              {workspace.catalog?.libraries.find((library) => library.id === workspace.selectedLibraryId)?.name ?? t('libraries.title')}
            </span>
          </div>
        ) : null}
        </>}
      >
        {workspace.catalogError && !workspace.catalog ? (
          <div role="alert" className="m-auto max-w-md py-16 text-center">
            <p className="text-sm font-medium text-destructive">{t('libraries.loadError')}</p>
            <p className="mt-2 break-words text-xs text-destructive">{formatAppError(workspace.catalogError, t)}</p>
            <Button className="mt-4 gap-2" variant="outline" onClick={() => void workspace.execute({ kind: 'load' })}>
              <RefreshCw className="size-4" aria-hidden="true" />
              {t('common.retry')}
            </Button>
          </div>
        ) : workspace.detail ? (
          <div {...keyboard} className="flex h-full min-h-0 min-w-0 flex-col">
                  {/* 搜索永久属于列表面板：它过滤的就是下面这个列表，紧凑模式下也跟着收窄。
                      放在 ScrollArea 之外，列表滚动时不会跑掉。 */}
                  {workspace.detail.skills.length > 0 ? (
                    <div className="library-workspace-gutter shrink-0 pb-2">
                      <div className="relative">
                        <Search
                          className="pointer-events-none absolute left-3 top-1/2 size-4 -translate-y-1/2 text-muted-foreground"
                          aria-hidden="true"
                        />
                        <Input
                          type="search"
                          data-skill-search
                          name="library-skill-search"
                          autoComplete="off"
                          spellCheck={false}
                          value={query}
                          onChange={(event) => setQuery(event.target.value)}
                          onKeyDown={(event) => {
                            if (event.key !== 'Escape' || !query || event.nativeEvent.isComposing || event.keyCode === 229) return;
                            event.preventDefault();
                            event.stopPropagation();
                            setQuery('');
                          }}
                          placeholder={t('libraries.searchSkills')}
                          aria-label={t('libraries.searchSkills')}
                          className="h-8 border-transparent bg-muted pl-9 pr-8 text-sm shadow-none placeholder:text-zinc-600 dark:placeholder:text-muted-foreground hover:bg-accent focus-visible:bg-background focus-visible:ring-1"
                        />
                        {query ? (
                          <Button
                            type="button"
                            variant="ghost"
                            size="icon"
                            className="absolute right-1 top-1/2 size-6 -translate-y-1/2 text-muted-foreground hover:text-foreground"
                            onClick={() => setQuery('')}
                            aria-label={t('common.clear')}
                          >
                            <X className="size-3.5" aria-hidden="true" />
                          </Button>
                        ) : null}
                      </div>
                      {query.trim() ? (
                        <p
                          className="mt-1 text-right text-xs leading-[18px] tabular-nums text-muted-foreground"
                          aria-live="polite"
                        >
                          {t('libraries.searchResultCount', {
                            visible: visibleSkills.length,
                            total: workspace.detail.skills.length,
                          })}
                        </p>
                      ) : null}
                    </div>
                  ) : null}

                  <ScrollArea className="h-full flex-1">
                    <div className={cn(
                      'w-full',
                      // 与 header 共用左边缘：居中限宽会让卡片和库名对不齐。
                      compact ? 'py-1' : 'library-workspace-gutter space-y-3 pb-4 pt-1',
                    )}>
                      {pageError?.scope === 'remove' ? (
                        <div role="alert" className="rounded-lg border border-destructive/20 bg-destructive/5 p-3 text-sm text-destructive">
                          {formatAppError(pageError.error, t)}
                        </div>
                      ) : null}
                      {membershipOutcome ? (
                        <div className="rounded-md border px-3 py-2">
                          <MembershipOutcomeSummary
                            outcome={membershipOutcome}
                            action={(
                              <Button
                                type="button"
                                variant="ghost"
                                size="sm"
                                className="h-7 shrink-0 gap-1"
                                onClick={() => void retryMembership(membershipLibraryId)}
                                disabled={busy}
                              >
                                <RefreshCw className="size-3.5" aria-hidden="true" />
                                {t('libraries.membership.retry')}
                              </Button>
                              )}
                          />
                        </div>
                      ) : null}

                      {/* Skill 卡片列表 */}
                      {workspace.detail.skills.length === 0 ? (
                        <div className="flex flex-col items-center justify-center py-16 text-center">
                          <div className="mb-3 flex size-12 items-center justify-center rounded-full bg-muted">
                            <BookOpen className="size-6 text-muted-foreground" aria-hidden="true" />
                          </div>
                          <p className="text-sm font-medium text-foreground">{t('libraries.empty')}</p>
                          <Button
                            size="sm"
                            className="mt-4 gap-1.5 shadow-xs"
                            onClick={(event) => openAddDialog(event.currentTarget)}
                            disabled={busy}
                          >
                            <Plus className="size-4" aria-hidden="true" />
                            {t('libraries.addSkill')}
                          </Button>
                        </div>
                      ) : visibleSkills.length === 0 ? (
                        <p className="py-12 text-center text-sm text-muted-foreground">
                          {t('libraries.noSearchResults')}
                        </p>
                      ) : compact ? (
                        // 选中成员后列表退居为导航：操作与完整信息都归详情面板。
                        <div>
                          {visibleSkills.map((skill) => (
                            <LibraryCompactItem
                              key={skill.name}
                              skill={skill}
                              isSelected={selectedSkillName === skill.name}
                              onClick={(name) => void openSkillContent(name)}
                            />
                          ))}
                        </div>
                      ) : (
                        <div className="space-y-2">
                          {visibleSkills.map((skill) => (
                            <LibrarySkillCard
                              key={skill.name}
                              skill={skill}
                              check={checks[skill.name]}
                              result={lastResults[skill.name]}
                              updateStatus={memberUpdateStatuses[skill.name]}
                              busy={busy}
                              onClick={(name) => void openSkillContent(name)}
                              onUpdate={(name) => void startUpdates([name], `card:${name}`)}
                              onRemove={(name) => void openSkillRemoval(name)}
                            />
                          ))}
                        </div>
                      )}
                    </div>
                  </ScrollArea>
          </div>
        ) : workspace.selectedLibraryId && workspace.detailPhase === 'error' ? (
          <div className="m-auto max-w-md py-16 text-center">
            <p className="text-sm font-medium text-destructive">{t('libraries.detailLoadError')}</p>
            <Button
              className="mt-4 gap-2"
              variant="outline"
              onClick={() => void workspace.execute({
                kind: 'select',
                libraryId: workspace.selectedLibraryId!,
              })}
            >
              <RefreshCw className="size-4" aria-hidden="true" />
              {t('common.retry')}
            </Button>
          </div>
        ) : (
          <div className="flex min-h-0 flex-1 flex-col items-center justify-center text-center p-6 text-muted-foreground">
            <div className="mb-4 flex size-14 items-center justify-center rounded-2xl bg-muted/60 ring-1 ring-border">
              <Library className="size-7 text-muted-foreground" aria-hidden="true" />
            </div>
            <p className="text-sm font-medium text-foreground">{t('libraries.noLibraries')}</p>
            <Button
              className="mt-4 gap-1.5 shadow-xs"
              onClick={() => {
                setName('');
                setNameError(null);
                setNameDialog({ mode: 'create' });
              }}
            >
              <Plus className="size-4" aria-hidden="true" />
              {t('libraries.create')}
            </Button>
          </div>
        )}
      </SkillsWorkspace>

      {/* 创建 / 重命名库 Dialog */}
      <Dialog open={nameDialog !== null} onOpenChange={(open) => {
        if (!open) {
          setNameError(null);
          setNameDialog(null);
        }
      }}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t(nameDialog?.mode === 'rename' ? 'libraries.rename' : 'libraries.create')}</DialogTitle>
            <DialogDescription className="sr-only">{t('libraries.nameDialogDescription')}</DialogDescription>
          </DialogHeader>
          <div className="space-y-2 py-2">
            <Label htmlFor="library-name">{t('libraries.name')}</Label>
            <Input
              id="library-name"
              name="library-name"
              autoComplete="off"
              value={name}
              onChange={(event) => setName(event.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') void submitName();
              }}
            />
            {nameError ? (
              <p role="alert" className="text-sm text-destructive">
                {formatAppError(nameError, t)}
              </p>
            ) : null}
          </div>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => {
              setNameError(null);
              setNameDialog(null);
            }}>{t('common.cancel')}</Button>
            <Button type="button" onClick={() => void submitName()} disabled={busy || !name.trim()}>{t('common.save')}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 确认更新 Dialog */}
      <Dialog open={pendingUpdate !== null} onOpenChange={(open) => {
        if (!open) {
          cancelUpdates();
        }
      }}>
        <DialogContent {...detailDialogFocus} className="grid-cols-[minmax(0,1fr)]" onOpenAutoFocus={(event) => {
          detailDialogFocus.onOpenAutoFocus();
          event.preventDefault();
          cancelUpdateRef.current?.focus({ preventScroll: true });
        }} onCloseAutoFocus={(event) => {
          // 准备期间卡片操作会重新挂载，按发起位置找到当前按钮。
          const target = Array.from(document.querySelectorAll<HTMLElement>('[data-library-update]'))
            .find(element => element.dataset.libraryUpdate === updateTriggerRef.current);
          if (target && !target.matches(':disabled')) {
            event.preventDefault();
            target.focus({ preventScroll: true });
          } else {
            detailDialogFocus.onCloseAutoFocus(event);
          }
        }}>
          <DialogHeader>
            <DialogTitle>{t(reacquiring ? 'skills.reacquire.libraryTitle' : 'libraries.confirmUpdateTitle')}</DialogTitle>
            <DialogDescription>{updatePhase === 'preparing' ? t('skills.updatePlan.loadingPreview') : reacquiring ? t('skills.reacquire.libraryDescription') : t('libraries.confirmUpdateDescription', { count: pendingUpdate?.skillNames.length ?? 0 })}</DialogDescription>
            {downloadRedirects.map(item => (
              <div key={item.sourceKey} className="flex min-w-0 items-center gap-2 text-xs">
                <span className="shrink-0 text-muted-foreground">{t('skills.detail.source')}</span>
                <DownloadSourceRoute {...item.redirect} />
              </div>
            ))}
            {unmappedDownloadHosts.length > 0 ? (
              <p className="text-sm text-warning">
                {t('libraries.redirectConfirmation', { host: unmappedDownloadHosts.join(', ') })}
              </p>
            ) : null}
          </DialogHeader>
          <div className="max-h-80 space-y-3 overflow-y-auto">
            {pendingUpdate?.pathChanges?.map((item) => (
              <div key={item.skillName} className="flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-1">
                <h3 className="max-w-full shrink-0 break-words text-sm font-semibold">{item.skillName}</h3>
                <SourcePathChange change={item.change} />
              </div>
            ))}
            {updateAppError ? <p className="text-sm text-destructive" role="alert">{formatAppError(updateAppError, t)}</p> : null}
            {pendingUpdate?.blocked.map((issue) => <div key={issue.skillName} className="text-sm" role="alert"><p className="font-medium">{issue.skillName}</p><p className="text-destructive">{formatAppError(issue.error, t)}</p></div>)}
          </div>
          <DialogFooter>
            <Button ref={cancelUpdateRef} type="button" variant="outline" onClick={() => {
              cancelUpdates();
            }} disabled={updatePhase === 'executing'}>{t('common.cancel')}</Button>
            <Button type="button" onClick={() => void applyUpdates()} disabled={busy || updatePhase !== 'ready' || !pendingUpdate?.skillNames.length}>{t(reacquiring ? 'skills.reacquire.confirm' : 'libraries.update')}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* 移除 Skill Dialog */}
      <Dialog open={removeSkillName !== null} onOpenChange={(open) => {
        if (!open) {
          setRemoveSkillName(null);
          void workspace.execute({ kind: 'discardRetire' });
        }
      }}>
        <DialogContent {...detailDialogFocus}>
          <DialogHeader>
            <DialogTitle>{t('libraries.removeSkillTitle', { name: removeSkillName ?? '' })}</DialogTitle>
            <DialogDescription>{t('libraries.removeSkillDescription')}</DialogDescription>
            {removePreview ? (
              <div className="space-y-1">
                <p className="text-sm text-muted-foreground">
                  {removePreview.membership.inventoryComplete
                    ? t('libraries.membership.affectedScopes', { count: removePreview.membership.scopes.length })
                    : t('libraries.membership.inventoryIncomplete', { count: removePreview.membership.scopes.length })}
                </p>
                <MembershipImpactSummary preview={removePreview.membership} />
              </div>
            ) : null}
          </DialogHeader>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => {
              setRemoveSkillName(null);
              void workspace.execute({ kind: 'discardRetire' });
            }}>{t('common.cancel')}</Button>
            <Button type="button" variant="destructive" onClick={() => void submitSkillRemoval()} disabled={busy || !removePreview}>{t('common.delete')}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <DeleteLibraryDialog request={deleteRequest} onClose={() => setDeleteRequest(null)} />
      {addRequest ? (
        <LibraryAddDialog
          open
          target={addRequest.target}
          existingSkillNames={addRequest.existingSkillNames}
          execute={addRequest.execute}
          onClose={() => {
            setAddRequest(null);
            queueMicrotask(() => addTriggerRef.current?.focus({ preventScroll: true }));
          }}
        />
      ) : null}
    </TooltipProvider>
  );
}
