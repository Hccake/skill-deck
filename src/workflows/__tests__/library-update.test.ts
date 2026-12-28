import { beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  PreparedLibraryUpdatePreview,
  SkillUpdateInfo,
  UpdateCheckResponse,
} from '@/bindings';

const mocks = vi.hoisted(() => ({
  checkLibrarySkillUpdates: vi.fn(),
  prepareLibrarySkillUpdates: vi.fn(),
  cancelUpdatePreparation: vi.fn(async () => {}),
  updateLibrarySkills: vi.fn(),
}));

vi.mock('@/hooks/useTauriApi', () => mocks);

import { useLibraryUpdateWorkflow } from '../library-update';

const environment = { kind: 'native' as const };
const updateInfo = (status: SkillUpdateInfo['status']): SkillUpdateInfo => ({
  name: 'demo',
  source: 'owner/repo',
  hasUpdate: status === 'updateAvailable',
  status,
  reason: status === 'cannotCheck' ? 'upstreamUnavailable' : null,
  freshness: status === 'cannotCheck' ? 'unavailable' : 'fresh',
  capability: { canRunUpdate: true, canCheckForUpdates: true, canCheckAutomatically: true, reason: null },
  gitRef: null,
  sourceUrl: 'https://github.com/owner/repo',
  skillPath: 'skills/demo',
  comparisonFingerprint: 'comparison-demo',
});
const checkResponse = (skill: SkillUpdateInfo, outcome: UpdateCheckResponse['outcome']): UpdateCheckResponse => ({
  outcome,
  skipped: [],
  sources: [],
  skills: [skill],
});
const preview: PreparedLibraryUpdatePreview = {
  blocked: [], redirectedDownloadHosts: [],
  skillNames: ['demo'],
};

const completed = () => ({
  sources: [], results: [{ skillName: 'demo', status: 'succeeded', sourceResultId: 'source-1', contentCommit: 'succeeded', catalogCommit: 'succeeded', error: null }],
  outcome: 'succeeded', library: null, membership: { scopes: [], cleanup: [], snapshotError: null },
});

describe('library update workflow', () => {
  it('cancels a library preparation when a mutation is already running', async () => {
    mocks.prepareLibrarySkillUpdates.mockResolvedValue(preview);
    mocks.updateLibrarySkills.mockRejectedValue({ kind: 'mutationBusy' });
    await useLibraryUpdateWorkflow.getState().prepare(['demo']);
    const id = useLibraryUpdateWorkflow.getState().pending!.operationId;
    await useLibraryUpdateWorkflow.getState().confirm();
    expect(mocks.cancelUpdatePreparation).toHaveBeenCalledWith(id);
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ phase: 'idle', pending: null });
  });

  it('drops the old update when a check confirms that the content hash is unavailable', async () => {
    const workflow = useLibraryUpdateWorkflow.getState();
    workflow.activate(environment, 'lib-1');
    mocks.checkLibrarySkillUpdates
      .mockResolvedValueOnce(checkResponse(updateInfo('updateAvailable'), 'completed'))
      .mockResolvedValueOnce(checkResponse({ ...updateInfo('cannotCheck'), reason: 'missingRemoteHash' }, 'notCompleted'));
    await workflow.check();
    await workflow.check();
    expect(useLibraryUpdateWorkflow.getState().checks.demo).toMatchObject({
      hasUpdate: false, status: 'cannotCheck', reason: 'missingRemoteHash',
    });
  });

  it('replaces an earlier available update when the source becomes ambiguous', async () => {
    useLibraryUpdateWorkflow.getState().activate(environment, 'lib-1');
    mocks.checkLibrarySkillUpdates.mockResolvedValueOnce(checkResponse(updateInfo('updateAvailable'), 'completed'));
    await useLibraryUpdateWorkflow.getState().check();
    const ambiguous = { ...updateInfo('cannotCheck'), error: { kind: 'upstreamSkillAmbiguous' as const, data: { skillName: 'demo' } } };
    mocks.checkLibrarySkillUpdates.mockResolvedValueOnce(checkResponse(ambiguous, 'notCompleted'));
    await useLibraryUpdateWorkflow.getState().check();
    expect(useLibraryUpdateWorkflow.getState().checks.demo).toMatchObject({ hasUpdate: false, status: 'cannotCheck', error: ambiguous.error });
  });
  beforeEach(() => {
    useLibraryUpdateWorkflow.getState().reset();
    mocks.checkLibrarySkillUpdates.mockReset();
    mocks.prepareLibrarySkillUpdates.mockReset();
    mocks.updateLibrarySkills.mockReset();
    mocks.cancelUpdatePreparation.mockClear();
    useLibraryUpdateWorkflow.getState().activate(environment, 'library-1');
  });

  it('records reacquisition separately and defaults the next operation to update', async () => {
    mocks.prepareLibrarySkillUpdates.mockResolvedValue(preview);
    await useLibraryUpdateWorkflow.getState().prepare(['demo'], 'reacquire');
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ phase: 'ready', intent: 'reacquire' });
    useLibraryUpdateWorkflow.getState().cancel();
    await useLibraryUpdateWorkflow.getState().prepare(['demo']);
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ phase: 'ready', intent: 'update' });
  });

  it('keeps each member result tied to its own operation across later operations', async () => {
    mocks.prepareLibrarySkillUpdates.mockResolvedValueOnce(preview)
      .mockResolvedValueOnce({ ...preview, skillNames: ['other'] });
    mocks.updateLibrarySkills.mockResolvedValueOnce(completed())
      .mockResolvedValueOnce({ ...completed(), results: [{ ...completed().results[0], skillName: 'other' }] });

    await useLibraryUpdateWorkflow.getState().prepare(['demo'], 'reacquire');
    await useLibraryUpdateWorkflow.getState().confirm();
    await useLibraryUpdateWorkflow.getState().prepare(['other']);
    await useLibraryUpdateWorkflow.getState().confirm();

    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ intent: 'update', lastResults: {
      demo: { status: 'succeeded', intent: 'reacquire' },
      other: { status: 'succeeded', intent: 'update' },
    } });
  });

  it('keeps a confirmed inconsistent baseline after a network failure', async () => {
    const error = { kind: 'io' as const, data: { message: 'offline' } };
    mocks.checkLibrarySkillUpdates
      .mockResolvedValueOnce(checkResponse({ ...updateInfo('cannotCheck'), reason: 'inconsistentContentBaseline' }, 'completed'))
      .mockResolvedValueOnce(checkResponse({ ...updateInfo('cannotCheck'), error }, 'notCompleted'));
    await useLibraryUpdateWorkflow.getState().check();
    await useLibraryUpdateWorkflow.getState().check();
    expect(useLibraryUpdateWorkflow.getState().checks.demo).toMatchObject({ reason: 'inconsistentContentBaseline', error });
  });

  it('keeps the confirmed comparison and the latest error on the same baseline', async () => {
    const error = { kind: 'io' as const, data: { message: 'offline' } };
    mocks.checkLibrarySkillUpdates
      .mockResolvedValueOnce(checkResponse(updateInfo('updateAvailable'), 'completed'))
      .mockRejectedValueOnce({ kind: 'io', data: { message: 'previous request failed' } })
      .mockResolvedValueOnce(checkResponse({ ...updateInfo('cannotCheck'), error }, 'notCompleted'));
    await useLibraryUpdateWorkflow.getState().check();
    await useLibraryUpdateWorkflow.getState().check();
    await useLibraryUpdateWorkflow.getState().check();
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({
      checks: { demo: { status: 'updateAvailable', error } },
      hasError: true,
      error: null,
    });
  });

  it('clears an operation error when retry starts and keeps the last comparison until completion', async () => {
    let resolve!: (response: UpdateCheckResponse) => void;
    const error = { kind: 'io' as const, data: { message: 'request failed' } };
    mocks.checkLibrarySkillUpdates
      .mockResolvedValueOnce(checkResponse(updateInfo('updateAvailable'), 'completed'))
      .mockRejectedValueOnce(error)
      .mockReturnValueOnce(new Promise((done) => { resolve = done; }));
    await useLibraryUpdateWorkflow.getState().check();
    await useLibraryUpdateWorkflow.getState().check();
    expect(useLibraryUpdateWorkflow.getState().error).toEqual(error);

    const retry = useLibraryUpdateWorkflow.getState().check();
    const duringRetry = useLibraryUpdateWorkflow.getState();
    resolve(checkResponse(updateInfo('upToDate'), 'completed'));
    await retry;

    expect(duringRetry).toMatchObject({
      phase: 'checking',
      error: null,
      hasError: false,
      checks: { demo: { status: 'updateAvailable', hasUpdate: true } },
    });
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({
      phase: 'idle',
      error: null,
      hasError: false,
      checks: { demo: { status: 'upToDate', hasUpdate: false } },
    });
  });

  it('prepares all download hosts before executing exactly once', async () => {
    mocks.prepareLibrarySkillUpdates.mockResolvedValue({ ...preview, redirectedDownloadHosts: ['cdn.example.com', 'assets.example.com'] });
    mocks.updateLibrarySkills.mockResolvedValue(completed());
    await useLibraryUpdateWorkflow.getState().prepare(['demo']);
    const pending = useLibraryUpdateWorkflow.getState().pending!;
    expect(pending.redirectedDownloadHosts).toHaveLength(2);
    expect(mocks.updateLibrarySkills).not.toHaveBeenCalled();
    expect(await useLibraryUpdateWorkflow.getState().confirm()).not.toBeNull();
    expect(mocks.updateLibrarySkills).toHaveBeenCalledExactlyOnceWith(pending.operationId);
    expect(useLibraryUpdateWorkflow.getState().pending).toBeNull();
  });

  it('releases a cancelled preparing operation and ignores its late result', async () => {
    let resolve!: (value: PreparedLibraryUpdatePreview) => void;
    mocks.prepareLibrarySkillUpdates.mockReturnValue(new Promise((done) => { resolve = done; }));
    const preparing = useLibraryUpdateWorkflow.getState().prepare(['demo']);
    const id = useLibraryUpdateWorkflow.getState().pending!.operationId;
    useLibraryUpdateWorkflow.getState().cancel();
    expect(mocks.cancelUpdatePreparation).toHaveBeenCalledWith(id);
    resolve(preview);
    await preparing;
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ phase: 'idle', pending: null });
    expect(mocks.updateLibrarySkills).not.toHaveBeenCalled();
  });

  it('keeps blocked members visible and prevents an empty execution', async () => {
    mocks.prepareLibrarySkillUpdates.mockResolvedValue({ skillNames: [], redirectedDownloadHosts: [], blocked: [{ skillName: 'demo', error: { kind: 'staleTarget' } }] });
    await useLibraryUpdateWorkflow.getState().prepare(['demo']);
    await useLibraryUpdateWorkflow.getState().confirm();
    expect(useLibraryUpdateWorkflow.getState().pending?.blocked).toHaveLength(1);
    expect(mocks.updateLibrarySkills).not.toHaveBeenCalled();
  });

  it('completes when only the post-commit library snapshot fails', async () => {
    mocks.prepareLibrarySkillUpdates.mockResolvedValue(preview);
    mocks.updateLibrarySkills.mockResolvedValue({ ...completed(), membership: { scopes: [], cleanup: [], snapshotError: { kind: 'io', data: { message: 'snapshot unavailable' } } } });
    await useLibraryUpdateWorkflow.getState().prepare(['demo']);
    const response = await useLibraryUpdateWorkflow.getState().confirm();
    expect(response?.library).toBeNull();
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ phase: 'idle', pending: null, hasError: false, lastResults: { demo: { status: 'succeeded' } } });
  });

  it('does not let an old check overwrite another library or clear its new error', async () => {
    let resolve!: (value: UpdateCheckResponse) => void;
    const error = { kind: 'io' as const, data: { message: 'new library unavailable' } };
    mocks.checkLibrarySkillUpdates
      .mockReturnValueOnce(new Promise((done) => { resolve = done; }))
      .mockRejectedValueOnce(error);
    const checking = useLibraryUpdateWorkflow.getState().check();
    useLibraryUpdateWorkflow.getState().activate(environment, 'library-2');
    await useLibraryUpdateWorkflow.getState().check();
    resolve(checkResponse(updateInfo('updateAvailable'), 'completed'));
    await checking;
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ libraryId: 'library-2', checks: {}, hasError: true, error });
  });

  it('keeps the exclusions from the last completed check for the current library only', async () => {
    const skipped = [{ name: 'demo', reason: 'notMaintainable', comparisonFingerprint: 'v1' }];
    mocks.checkLibrarySkillUpdates.mockResolvedValue({ outcome: 'completed', skills: [], sources: [], skipped });
    await useLibraryUpdateWorkflow.getState().check();
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ skipped, checks: {}, hasError: false });
    useLibraryUpdateWorkflow.getState().activate({ kind: 'wsl', distro_name: 'Ubuntu' }, 'library-1');
    expect(useLibraryUpdateWorkflow.getState()).toMatchObject({ skipped: [] });
  });

  it('does not report static library members as check failures', async () => {
    mocks.checkLibrarySkillUpdates.mockResolvedValue({ outcome: 'notCompleted', skills: [], sources: [] });
    await useLibraryUpdateWorkflow.getState().check();
    expect(useLibraryUpdateWorkflow.getState().hasError).toBe(false);
  });
});
