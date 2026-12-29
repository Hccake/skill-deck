import { describe, expect, it, vi } from 'vitest';
import type { InstallPreview, InstallRequest } from '@/bindings';
import {
  prepareInstall,
  type InstallPreparationApi,
  type InstallPreparationInput,
} from '../skill-install-preparation';

const input: InstallPreparationInput = {
  context: { environment: { kind: 'native' }, scope: { scope: 'global' } },
  source: 'owner/repo',
  discoverySession: {
    sessionId: 'discovery-1',
    environment: { kind: 'native' },
    sourceFingerprint: 'source-1',
    expiresAtEpochMs: 1000,
  },
  skillPaths: ['skills/demo/SKILL.md'],
  skills: ['demo'],
  agentSelectionIntent: { wildcardRequested: false, explicitAgentIds: ['cursor'] },
  agentSelection: {
    revision: 'selection-1',
    selectedOptionIds: ['cursor'],
    requestedMode: 'copy',
  },
  acknowledgeRedirect: true,
};

function api(overrides: Partial<InstallPreparationApi> = {}): InstallPreparationApi {
  return {
    acquireSelectedPayloads: vi.fn().mockResolvedValue([
      { sessionId: 'discovery-1', skillPath: 'skills/demo/SKILL.md' },
    ]),
    previewInstall: vi.fn().mockResolvedValue({
      status: 'ready',
      preview: {
        token: {
          generation: 'preview-1',
          registryRevision: 'registry-1',
          environmentRevision: 'environment-1',
          contextRevision: 'context-1',
        },
        skills: [],
      } satisfies InstallPreview,
    }),
    getInstallAgentSelection: vi.fn(),
    ...overrides,
  };
}

describe('prepareInstall', () => {
  it('previews only complete payloads and retains the reason for the missing item', async () => {
    const error = { kind: 'capabilityUnavailable', data: { capability: 'sourceSubmodulesIncomplete', path: null } };
    const complete = { sessionId: 'discovery-1', skillPath: 'skills/demo/SKILL.md' };
    const service = api({ acquireSelectedPayloads: vi.fn().mockResolvedValue([
      { skillPath: 'skills/broken/SKILL.md', error }, complete,
    ]) });
    const outcome = await prepareInstall({
      ...input, skills: ['broken', 'demo'], skillPaths: ['skills/broken/SKILL.md', complete.skillPath],
    }, service);
    expect(service.previewInstall).toHaveBeenCalledWith(expect.objectContaining({
      skills: ['demo'], payloads: [complete],
    }));
    expect(outcome).toMatchObject({ status: 'ready', prepared: {
      unavailable: [{ skillName: 'broken', error }], request: { skills: ['demo'], payloads: [complete] },
    } });
  });

  it('does not shift the remaining names if a chosen Skill disappeared before acquisition', async () => {
    const service = api();
    const outcome = await prepareInstall({ ...input, skills: ['missing', 'demo'] }, service);
    expect(outcome).toMatchObject({ status: 'failed', stage: 'payload', error: { kind: 'stalePayload' } });
    expect(service.previewInstall).not.toHaveBeenCalled();
  });

  it('stops before preview if every selected payload is unavailable', async () => {
    const error = { kind: 'capabilityUnavailable', data: { capability: 'sourceSubmodulesIncomplete', path: null } };
    const service = api({ acquireSelectedPayloads: vi.fn().mockResolvedValue([{ skillPath: input.skillPaths[0], error }]) });
    expect(await prepareInstall(input, service)).toMatchObject({ status: 'failed', stage: 'payload', error });
    expect(service.previewInstall).not.toHaveBeenCalled();
  });

  it('stops before preview when the caller cancels while waiting for content', async () => {
    const controller = new AbortController();
    let finishAcquisition!: () => void;
    const acquisition = new Promise<[]>((resolve) => {
      finishAcquisition = () => resolve([]);
    });
    const preparationApi = api({ acquireSelectedPayloads: vi.fn().mockReturnValue(acquisition) });
    const preparation = prepareInstall({ ...input, signal: controller.signal }, preparationApi);

    controller.abort();
    finishAcquisition();

    await expect(preparation).resolves.toEqual({ status: 'cancelled' });
    expect(preparationApi.previewInstall).not.toHaveBeenCalled();
  });

  it('returns a payload-stage failure without calling preview', async () => {
    const error = { kind: 'stalePayload', data: {} } as never;
    const preparationApi = api({
      acquireSelectedPayloads: vi.fn().mockRejectedValue(error),
    });

    await expect(prepareInstall(input, preparationApi)).resolves.toEqual({
      status: 'failed',
      stage: 'payload',
      error,
    });
    expect(preparationApi.previewInstall).not.toHaveBeenCalled();
  });

  it('does not reload Agent choices after an obsolete preview finishes', async () => {
    const controller = new AbortController();
    let finishPreview!: () => void;
    const previewResult = new Promise((resolve) => {
      finishPreview = () => resolve({ status: 'selectionStale', snapshot: {} });
    });
    const preparationApi = api({ previewInstall: vi.fn().mockReturnValue(previewResult) });
    const preparation = prepareInstall({ ...input, signal: controller.signal }, preparationApi);
    await vi.waitFor(() => expect(preparationApi.previewInstall).toHaveBeenCalled());
    controller.abort();
    finishPreview();

    await expect(preparation).resolves.toEqual({ status: 'cancelled' });
    expect(preparationApi.getInstallAgentSelection).not.toHaveBeenCalled();
  });

  it('returns a preview-stage failure with the original error', async () => {
    const error = { kind: 'staleTarget', data: {} } as never;
    const preparationApi = api({
      previewInstall: vi.fn().mockRejectedValue(error),
    });

    await expect(prepareInstall(input, preparationApi)).resolves.toEqual({
      status: 'failed',
      stage: 'preview',
      error,
    });
  });

  it('returns one immutable prepared request and its preview', async () => {
    const preview = { token: { generation: 'preview-1' }, skills: [] } as unknown as InstallPreview;
    const preparationApi = api({ previewInstall: vi.fn().mockResolvedValue({ status: 'ready', preview }) });

    const result = await prepareInstall(input, preparationApi);

    expect(result).toEqual({
      status: 'ready',
      prepared: {
        request: expect.objectContaining<Partial<InstallRequest>>({
          context: input.context,
          source: input.source,
          skills: input.skills,
          agentSelection: input.agentSelection,
          acknowledgeRedirect: true,
        }),
        preview,
        unavailable: [],
      },
    });
    expect(preparationApi.acquireSelectedPayloads).toHaveBeenCalledOnce();
    expect(preparationApi.previewInstall).toHaveBeenCalledOnce();
  });

  it('reloads a complete selection snapshot when the submitted revision is stale', async () => {
    const staleSnapshot = {
      selection: {
        agents: [], installOptions: [], groups: [], baselineSelectedOptionIds: [],
        unavailableExplicitAgents: [], userModeOptionIds: [], revision: 'selection-2',
      },
      selectionHistoryWarning: null,
    } as const;
    const latestSnapshot = {
      ...staleSnapshot,
      selection: {
        ...staleSnapshot.selection,
        baselineSelectedOptionIds: ['new-item'],
        revision: 'selection-3',
      },
      selectionHistoryWarning: 'readFailed' as const,
    };
    const preparationApi = api({
      previewInstall: vi.fn().mockResolvedValue({ status: 'selectionStale', snapshot: staleSnapshot }),
      getInstallAgentSelection: vi.fn().mockResolvedValue(latestSnapshot),
    });

    await expect(prepareInstall(input, preparationApi)).resolves.toEqual({
      status: 'selectionStale',
      snapshot: latestSnapshot,
    });
    expect(preparationApi.getInstallAgentSelection).toHaveBeenCalledWith(
      input.context,
      input.agentSelectionIntent,
    );
  });
});
