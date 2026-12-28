import type {
  AppError,
  EnvironmentRef,
  LibraryAddSkillResult,
  LibraryMembershipOutcome,
  LibraryId,
  LibraryRetirePreview,
  LibraryWorkspaceSnapshot,
  SkillLibraryDetail,
} from '@/bindings';
import {
  addSkillsToLibrary,
  createSkillLibrary,
  deleteSkillLibrary,
  getSkillLibrary,
  listSkillLibraries,
  previewRemoveLibrarySkill,
  renameSkillLibrary,
  removeLibrarySkill,
  resumeLibraryMembership,
} from '@/hooks/useTauriApi';
import { environmentKey } from '@/lib/context';
import { toAppError } from '@/utils/to-app-error';
import { runBusinessWrite } from '@/workflows/install-session-feedback';
import {
  acquireAddRequest, afterAddFailure, matchesAddPreview, mergeAddResults, refreshAddPreview,
  type LibraryAddCommand, type LibraryAddSession,
} from './add';
import { membershipNeedsAttention } from './membership';

export type LibraryWorkspacePhase = 'idle' | 'loading' | 'ready' | 'writing' | 'error';
export type LibraryDetailPhase = 'idle' | 'loading' | 'ready' | 'error';

export interface LibraryWorkspaceState {
  environment: EnvironmentRef;
  phase: LibraryWorkspacePhase;
  catalog: LibraryWorkspaceSnapshot | null;
  selectedLibraryId: LibraryId | null;
  detail: SkillLibraryDetail | null;
  detailPhase: LibraryDetailPhase;
  detailError: AppError | null;
  catalogError: AppError | null;
  add: LibraryAddSession | null;
  pendingRetire: {
    libraryId: LibraryId;
    skillName: string;
    preview: LibraryRetirePreview;
  } | null;
  lastAddResults: LibraryAddSkillResult[];
  membershipOutcomes: Partial<Record<LibraryId, LibraryMembershipOutcome>>;
  version: number;
}

export type LibraryWorkspaceResult =
  | { status: 'succeeded'; snapshot: LibraryWorkspaceState }
  | {
      status: 'failed';
      failureSource: 'catalog' | 'command';
      error: AppError;
      snapshot: LibraryWorkspaceState;
    }
  | { status: 'notRun'; reason: 'writeBlocked' | 'superseded' };

export type LibraryWorkspaceCommand =
  | { kind: 'load'; environment: EnvironmentRef; preferredLibraryId?: LibraryId | null }
  | { kind: 'select'; environment: EnvironmentRef; libraryId: LibraryId }
  | { kind: 'create'; environment: EnvironmentRef; name: string }
  | { kind: 'rename'; environment: EnvironmentRef; libraryId: LibraryId; name: string }
  | { kind: 'delete'; environment: EnvironmentRef; libraryId: LibraryId }
  | LibraryAddCommand
  | { kind: 'prepareRetire'; environment: EnvironmentRef; libraryId: LibraryId; skillName: string }
  | { kind: 'confirmRetire'; environment: EnvironmentRef }
  | { kind: 'discardRetire'; environment: EnvironmentRef }
  | { kind: 'resumeMembership'; environment: EnvironmentRef; libraryId: LibraryId };

export type LibraryWorkspaceInput = LibraryWorkspaceCommand extends infer Command
  ? Command extends { environment: EnvironmentRef }
    ? Omit<Command, 'environment'>
    : never
  : never;

export interface LibraryWorkspace {
  getSnapshot(environment: EnvironmentRef): LibraryWorkspaceState;
  subscribe(listener: () => void): () => void;
  execute(command: LibraryWorkspaceCommand): Promise<LibraryWorkspaceResult>;
}

function emptyState(environment: EnvironmentRef): LibraryWorkspaceState {
  return {
    environment,
    phase: 'idle',
    catalog: null,
    selectedLibraryId: null,
    detail: null,
    detailPhase: 'idle',
    detailError: null,
    catalogError: null,
    add: null,
    pendingRetire: null,
    lastAddResults: [],
    membershipOutcomes: {},
    version: 0,
  };
}

export function createLibraryWorkspace(): LibraryWorkspace {
  let nextAddOperation = 0;
  const states = new Map<string, LibraryWorkspaceState>();
  const generations = new Map<string, number>();
  const listeners = new Set<() => void>();

  const getSnapshot = (environment: EnvironmentRef) => {
    const key = environmentKey(environment);
    const existing = states.get(key);
    if (existing) return existing;
    const state = emptyState(environment);
    states.set(key, state);
    return state;
  };

  const commit = (
    environment: EnvironmentRef,
    update: (current: LibraryWorkspaceState) => Omit<LibraryWorkspaceState, 'version'>,
  ) => {
    const key = environmentKey(environment);
    const current = getSnapshot(environment);
    const next = { ...update(current), version: current.version + 1 };
    states.set(key, next);
    listeners.forEach((listener) => listener());
    return next;
  };

  const nextGeneration = (environment: EnvironmentRef) => {
    const key = environmentKey(environment);
    const generation = (generations.get(key) ?? 0) + 1;
    generations.set(key, generation);
    return generation;
  };

  const currentGeneration = (environment: EnvironmentRef, generation: number) => (
    generations.get(environmentKey(environment)) === generation
  );

  const selectFromCatalog = async (
    environment: EnvironmentRef,
    catalog: LibraryWorkspaceSnapshot,
    preferred: LibraryId | null,
    generation: number,
  ) => {
    const selected = preferred && catalog.libraries.some((library) => library.id === preferred)
      ? preferred
      : catalog.libraries[0]?.id ?? null;
    let detail: SkillLibraryDetail | null = null;
    let detailPhase: LibraryDetailPhase = selected ? 'loading' : 'idle';
    let detailError: AppError | null = null;
    if (selected) {
      try {
        detail = await getSkillLibrary(environment, selected);
        detailPhase = 'ready';
      } catch (error) {
        detailPhase = 'error';
        detailError = toAppError(error);
      }
    }
    if (!currentGeneration(environment, generation)) return getSnapshot(environment);
    return commit(environment, (current) => ({
      ...current,
      phase: 'ready',
      catalog,
      selectedLibraryId: selected,
      add: current.add?.id.libraryId === selected ? current.add : null,
      detail,
      detailPhase,
      detailError,
      catalogError: null,
      membershipOutcomes: Object.fromEntries(Object.entries(current.membershipOutcomes).filter(
        ([libraryId, outcome]) => membershipNeedsAttention(outcome)
          && catalog.libraries.some((library) => library.id === libraryId),
      )),
      pendingRetire: current.pendingRetire?.libraryId === selected
        ? current.pendingRetire
        : null,
    }));
  };

  const catalogFailed = (environment: EnvironmentRef, error: unknown): LibraryWorkspaceResult => {
    const appError = toAppError(error);
    const snapshot = commit(environment, (current) => ({
      ...current,
      phase: 'error',
      catalogError: appError,
    }));
    return { status: 'failed', failureSource: 'catalog', error: appError, snapshot };
  };

  const commandFailed = (
    environment: EnvironmentRef,
    error: unknown,
    before: LibraryWorkspaceState,
  ): LibraryWorkspaceResult => {
    const appError = toAppError(error);
    const snapshot = commit(environment, () => ({
      ...before,
      phase: before.catalog ? 'ready' : 'idle',
      catalogError: before.catalogError,
    }));
    return { status: 'failed', failureSource: 'command', error: appError, snapshot };
  };

  const executeAdd = async (command: LibraryAddCommand): Promise<LibraryWorkspaceResult> => {
    const { environment } = command;
    const before = getSnapshot(environment);
    const previous = before.add;
    const superseded = { status: 'notRun', reason: 'superseded' } as const;
    // 弹窗只能操作自己看到的那一版。先领取凭据，防止连续点击或旧窗口确认新请求。
    if (command.kind !== 'addSkills' && !matchesAddPreview(previous, command.id)) return superseded;
    if (previous?.status === 'executing') return { status: 'notRun', reason: 'writeBlocked' };
    if (command.kind === 'discardAddSkills') {
      const snapshot = commit(environment, current => ({ ...current, add: null, lastAddResults: [] }));
      return { status: 'succeeded', snapshot };
    }
    if (command.kind === 'confirmAddSkills' && previous?.status !== 'ready') return superseded;
    if (command.kind === 'retryAddPreview' && previous?.status !== 'retry') return superseded;
    const id = command.kind === 'addSkills'
      ? { libraryId: command.libraryId, operation: ++nextAddOperation, revision: 1 }
      : command.kind === 'retryAddPreview'
        ? { ...command.id, revision: command.id.revision + 1 }
        : command.id;
    const executing = command.kind === 'confirmAddSkills';
    const active: LibraryAddSession = { status: executing ? 'executing' : 'preparing', id };
    const generation = nextGeneration(environment);
    commit(environment, current => ({
      ...current,
      phase: 'writing',
      catalogError: null,
      add: active,
      lastAddResults: command.kind === 'addSkills' ? [] : current.lastAddResults,
    }));
    const isActive = () => getSnapshot(environment).add === active;
    const finish = (add: LibraryAddSession | null, patch: Partial<LibraryWorkspaceState> = {}) => (
      commit(environment, current => ({
        ...current,
        phase: currentGeneration(environment, generation) ? 'ready' : current.phase,
        add,
        ...patch,
      }))
    );
    try {
      if (command.kind === 'confirmAddSkills' && previous?.status === 'ready') {
        const { preview, request } = previous;
        const response = await addSkillsToLibrary({
          request,
          expectedToken: preview.token,
          membership: preview.membership,
          acknowledgeRedirect: command.acknowledgeRedirect,
        });
        if (!isActive()) return superseded;
        const results = mergeAddResults(before.lastAddResults, response.results);
        const failed = new Set(response.results.filter(item => item.status !== 'succeeded').map(item => item.skillName));
        const skills = request.skills.filter(item => failed.has(item.skillName));
        // 成员已提交。后续预览或页面读取失败只影响下一步，不回滚提交结果。
        commit(environment, current => ({
          ...current,
          lastAddResults: results,
          membershipOutcomes: { ...current.membershipOutcomes, [id.libraryId]: response.membership },
          detail: response.library ?? current.detail,
          detailPhase: response.library ? 'ready' : current.detailPhase,
          detailError: response.membership.snapshotError,
        }));
        const retry = skills.length
          ? await refreshAddPreview({ ...id, revision: id.revision + 1 }, { ...request, skills })
          : null;
        let catalog = null;
        let catalogError = null;
        try {
          catalog = await listSkillLibraries(environment);
        } catch (error) {
          catalogError = toAppError(error);
        }
        if (!isActive()) return superseded;
        const snapshot = finish(retry, currentGeneration(environment, generation)
          ? { catalog: catalog ?? before.catalog, catalogError, selectedLibraryId: id.libraryId }
          : {});
        return { status: 'succeeded', snapshot };
      }
      const request = command.kind === 'addSkills'
        ? await acquireAddRequest(command)
        : previous?.status === 'retry' ? previous.request : null;
      if (!request || !isActive()) return superseded;
      const add = await refreshAddPreview(id, request);
      if (!isActive()) return superseded;
      const snapshot = add.status === 'ready'
        ? finish(add, { selectedLibraryId: id.libraryId })
        : finish(command.kind === 'addSkills' ? null : add);
      return add.status === 'ready'
        ? { status: 'succeeded', snapshot }
        : { status: 'failed', failureSource: 'command', error: add.error, snapshot };
    } catch (cause) {
      if (!isActive()) return superseded;
      const error = toAppError(cause);
      const add = previous?.status === 'ready' && executing ? afterAddFailure(previous, error) : null;
      return { status: 'failed', failureSource: 'command', error, snapshot: finish(add) };
    }
  };

  const selectedAfterDelete = (
    before: LibraryWorkspaceState,
    catalog: LibraryWorkspaceSnapshot,
    deletedLibraryId: LibraryId,
  ): LibraryId | null => {
    const selected = before.selectedLibraryId;
    if (
      selected
      && selected !== deletedLibraryId
      && catalog.libraries.some((library) => library.id === selected)
    ) return selected;

    if (selected === deletedLibraryId) {
      const deletedIndex = before.catalog?.libraries.findIndex(
        (library) => library.id === deletedLibraryId,
      ) ?? -1;
      if (deletedIndex >= 0) {
        const next = before.catalog?.libraries[deletedIndex + 1]?.id;
        if (next && catalog.libraries.some((library) => library.id === next)) return next;
        const previous = before.catalog?.libraries[deletedIndex - 1]?.id;
        if (previous && catalog.libraries.some((library) => library.id === previous)) return previous;
      }
    }

    return catalog.libraries[0]?.id ?? null;
  };

  return {
    getSnapshot,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    async execute(command) {
      if (command.kind === 'addSkills' || command.kind === 'confirmAddSkills'
        || command.kind === 'discardAddSkills' || command.kind === 'retryAddPreview') {
        return executeAdd(command);
      }
      const { environment } = command;
      const before = getSnapshot(environment);
      const generation = nextGeneration(environment);
      commit(environment, current => ({
        ...current,
        phase: command.kind === 'load' || command.kind === 'select' ? 'loading' : 'writing',
        add: command.kind === 'select' && current.add?.id.libraryId !== command.libraryId ? null : current.add,
        catalogError: null,
      }));
      try {
        if (command.kind === 'load') {
          const catalog = await listSkillLibraries(environment);
          const requested = command.preferredLibraryId;
          const preferred = requested && catalog.libraries.some(library => library.id === requested)
            ? requested : before.selectedLibraryId;
          const snapshot = await selectFromCatalog(environment, catalog, preferred, generation);
          return { status: 'succeeded', snapshot };
        }
        if (command.kind === 'select') {
          let detail: SkillLibraryDetail | null = null;
          let detailError: AppError | null = null;
          try {
            detail = await getSkillLibrary(environment, command.libraryId);
          } catch (error) {
            detailError = toAppError(error);
          }
          if (!currentGeneration(environment, generation)) {
            return { status: 'succeeded', snapshot: getSnapshot(environment) };
          }
          const snapshot = commit(environment, (current) => ({
            ...current,
            phase: 'ready',
            selectedLibraryId: command.libraryId,
            detail,
            detailPhase: detailError ? 'error' : 'ready',
            detailError,
            catalogError: null,
            pendingRetire: current.pendingRetire?.libraryId === command.libraryId
              ? current.pendingRetire
              : null,
          }));
          return { status: 'succeeded', snapshot };
        }
        if (command.kind === 'delete') {
          const outcome = await runBusinessWrite(() => (
            deleteSkillLibrary(environment, command.libraryId)
          ));
          if (outcome.status === 'notRun') {
            commit(environment, () => ({
              ...before,
              phase: before.catalog ? 'ready' : 'idle',
            }));
            return { status: 'notRun', reason: 'writeBlocked' };
          }
          const catalog = outcome.value;
          if (!currentGeneration(environment, generation)) {
            return { status: 'succeeded', snapshot: getSnapshot(environment) };
          }
          const selectedLibraryId = selectedAfterDelete(before, catalog, command.libraryId);
          const keepDetail = selectedLibraryId !== null
            && selectedLibraryId === before.selectedLibraryId
            && before.detail?.id === selectedLibraryId;
          let detail = keepDetail ? before.detail : null;
          let detailPhase: LibraryDetailPhase = selectedLibraryId ? 'loading' : 'idle';
          let detailError: AppError | null = null;
          if (selectedLibraryId && !keepDetail) {
            try {
              detail = await getSkillLibrary(environment, selectedLibraryId);
              detailPhase = 'ready';
            } catch (error) {
              detailError = toAppError(error);
              detailPhase = 'error';
            }
          } else if (keepDetail) {
            detailPhase = 'ready';
          }
          if (!currentGeneration(environment, generation)) {
            return { status: 'succeeded', snapshot: getSnapshot(environment) };
          }
          const snapshot = commit(environment, (current) => ({
            ...current,
            phase: 'ready',
            catalog,
            selectedLibraryId,
            add: current.add?.id.libraryId === selectedLibraryId ? current.add : null,
            membershipOutcomes: Object.fromEntries(Object.entries(current.membershipOutcomes).filter(
              ([libraryId]) => catalog.libraries.some((library) => library.id === libraryId),
            )),
            detail,
            detailPhase,
            detailError,
            catalogError: null,
            pendingRetire: current.pendingRetire?.libraryId === selectedLibraryId
              ? current.pendingRetire
              : null,
          }));
          return { status: 'succeeded', snapshot };
        }
        if (command.kind === 'create') {
          const catalog = await createSkillLibrary(environment, command.name);
          const created = catalog.libraries[catalog.libraries.length - 1]?.id ?? null;
          const snapshot = await selectFromCatalog(environment, catalog, created, generation);
          return { status: 'succeeded', snapshot };
        }
        if (command.kind === 'rename') {
          const catalog = await renameSkillLibrary(
            environment,
            command.libraryId,
            command.name,
          );
          const snapshot = await selectFromCatalog(
            environment,
            catalog,
            command.libraryId,
            generation,
          );
          return { status: 'succeeded', snapshot };
        }
        if (command.kind === 'prepareRetire') {
          const preview = await previewRemoveLibrarySkill({
            environment,
            libraryId: command.libraryId,
            skillName: command.skillName,
          });
          if (!currentGeneration(environment, generation)) {
            return { status: 'succeeded', snapshot: getSnapshot(environment) };
          }
          const snapshot = commit(environment, (current) => ({
            ...current,
            phase: 'ready',
            selectedLibraryId: command.libraryId,
            pendingRetire: {
              libraryId: command.libraryId,
              skillName: command.skillName,
              preview,
            },
            catalogError: null,
          }));
          return { status: 'succeeded', snapshot };
        }
        if (command.kind === 'discardRetire') {
          const snapshot = commit(environment, (current) => ({
            ...current,
            phase: 'ready',
            pendingRetire: null,
          }));
          return { status: 'succeeded', snapshot };
        }
        if (command.kind === 'confirmRetire') {
          const pending = getSnapshot(environment).pendingRetire;
          if (!pending) throw new Error('Library retirement preview is missing');
          const response = await removeLibrarySkill({
            request: {
              environment,
              libraryId: pending.libraryId,
              skillName: pending.skillName,
            },
            expectedToken: pending.preview.token,
            membership: pending.preview.membership,
          });
          let catalog: LibraryWorkspaceSnapshot | null = null;
          let refreshError: AppError | null = null;
          try {
            catalog = await listSkillLibraries(environment);
          } catch (error) {
            refreshError = toAppError(error);
          }
          if (!currentGeneration(environment, generation)) {
            return { status: 'succeeded', snapshot: getSnapshot(environment) };
          }
          const snapshot = commit(environment, (current) => ({
            ...current,
            phase: 'ready',
            catalog: catalog ?? current.catalog,
            selectedLibraryId: pending.libraryId,
            detail: response.library ?? current.detail,
            detailPhase: response.library ? 'ready' : current.detailPhase,
            detailError: response.membership.snapshotError ?? current.detailError,
            pendingRetire: null,
            membershipOutcomes: { ...current.membershipOutcomes, [pending.libraryId]: response.membership },
            catalogError: refreshError,
          }));
          return { status: 'succeeded', snapshot };
        }
        let membershipOutcome = await resumeLibraryMembership(
          environment,
          command.libraryId,
        );
        let detail = before.detail;
        let detailPhase = before.detailPhase;
        let detailError = before.detailError;
        if (before.selectedLibraryId === command.libraryId) {
          try {
            detail = await getSkillLibrary(environment, command.libraryId);
            detailPhase = 'ready';
            detailError = null;
          } catch (error) {
            detailError = toAppError(error);
            detailPhase = detail ? 'ready' : 'error';
            membershipOutcome = {
              ...membershipOutcome,
              snapshotError: membershipOutcome.snapshotError ?? detailError,
            };
          }
        }
        if (!currentGeneration(environment, generation)) {
          return { status: 'succeeded', snapshot: getSnapshot(environment) };
        }
        const snapshot = commit(environment, (current) => ({
          ...current,
          phase: 'ready',
          membershipOutcomes: { ...current.membershipOutcomes, [command.libraryId]: membershipOutcome },
          detail,
          detailPhase,
          detailError,
          catalogError: null,
        }));
        return { status: 'succeeded', snapshot };
      } catch (error) {
        if (!currentGeneration(environment, generation)) {
          return { status: 'succeeded', snapshot: getSnapshot(environment) };
        }
        if (command.kind === 'prepareRetire') {
          const appError = toAppError(error);
          const snapshot = commit(environment, () => ({
            ...before,
            phase: before.catalog ? 'ready' : 'idle',
            pendingRetire: null,
          }));
          return { status: 'failed', failureSource: 'command', error: appError, snapshot };
        }
        return command.kind === 'load' || command.kind === 'select'
          ? catalogFailed(environment, error)
          : commandFailed(environment, error, before);
      }
    },
  };
}

export const libraryWorkspace = createLibraryWorkspace();
