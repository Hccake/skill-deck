import { beforeEach, describe, expect, it, vi } from 'vitest';
import { createLibraryWorkspace } from '../workspace';
import type { LibraryWorkspaceResult } from '../workspace';
import type {
  AcquiredPayloadHandle,
  FetchResult,
  LibraryAddPreview,
  LibraryWorkspaceSnapshot,
  SkillLibraryDetail,
} from '@/bindings';

const api = vi.hoisted(() => ({
  listSkillLibraries: vi.fn(),
  createSkillLibrary: vi.fn(),
  renameSkillLibrary: vi.fn(),
  deleteSkillLibrary: vi.fn(),
  getSkillLibrary: vi.fn(),
  acquireSelectedPayloads: vi.fn(),
  previewAddLibrarySkills: vi.fn(),
  addSkillsToLibrary: vi.fn(),
  previewRemoveLibrarySkill: vi.fn(),
  removeLibrarySkill: vi.fn(),
  resumeLibraryMembership: vi.fn(),
}));
const write = vi.hoisted(() => ({
  runBusinessWrite: vi.fn(),
}));

vi.mock('@/hooks/useTauriApi', () => api);
vi.mock('@/workflows/install-session-feedback', () => write);

const environment = { kind: 'native' } as const;
const emptyCatalog: LibraryWorkspaceSnapshot = {
  environment,
  libraries: [],
  revision: 'catalog-empty',
  usageProjection: [],
  usageInventoryComplete: true,
  usageInventoryProblemCount: 0,
};
const createdCatalog: LibraryWorkspaceSnapshot = {
  environment,
  libraries: [{ id: 'lib-1', name: 'Backend', skillCount: 0 }],
  revision: 'catalog-created',
  usageProjection: [],
  usageInventoryComplete: true,
  usageInventoryProblemCount: 0,
};
const threeLibraryCatalog: LibraryWorkspaceSnapshot = {
  environment,
  libraries: [
    { id: 'lib-a', name: 'A', skillCount: 1 },
    { id: 'lib-b', name: 'B', skillCount: 2 },
    { id: 'lib-c', name: 'C', skillCount: 3 },
  ],
  revision: 'catalog-three',
  usageProjection: [],
  usageInventoryComplete: true,
  usageInventoryProblemCount: 0,
};
const detailFor = (id: string): SkillLibraryDetail => ({
  id,
  name: id.toUpperCase(),
  skills: [],
  usages: [],
});
const emptyDetail: SkillLibraryDetail = { id: 'lib-1', name: 'Backend', skills: [], usages: [] };
const previewToken = (generation: string) => ({
  generation,
  contextRevision: `context-${generation}`,
  skillRevisions: [],
  redirectedDownloadHost: null,
});
const membershipPreview = (token = 'membership-1') => ({
  environment,
  libraryId: 'lib-1',
  scopes: [],
  impacts: [],
  inventoryComplete: true,
  inventoryToken: `inventory-${token}`,
  token,
});
const membershipOutcome = () => ({ scopes: [], cleanup: [], snapshotError: null });
const libraryPreview = (
  generation: string,
  skills: LibraryAddPreview['skills'],
): LibraryAddPreview => ({
  token: previewToken(generation),
  skills,
  redirectedDownloadHost: null,
  membership: membershipPreview(`membership-${generation}`),
});

function succeeded(result: LibraryWorkspaceResult) {
  expect(result.status).toBe('succeeded');
  if (result.status !== 'succeeded') throw new Error('workspace command should succeed');
  return result.snapshot;
}

describe('LibraryWorkspace', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    api.listSkillLibraries.mockResolvedValue(emptyCatalog);
    api.createSkillLibrary.mockResolvedValue(createdCatalog);
    api.getSkillLibrary.mockResolvedValue(emptyDetail);
    write.runBusinessWrite.mockImplementation(async (operation: () => Promise<unknown>) => ({
      status: 'completed',
      value: await operation(),
    }));
  });

  it('loads only the requested library and keeps that selection for an invalid link', async () => {
    api.listSkillLibraries.mockResolvedValue(threeLibraryCatalog);
    api.getSkillLibrary.mockImplementation(async (_environment, id) => detailFor(id));
    const workspace = createLibraryWorkspace();
    for (const preferredLibraryId of ['lib-c', 'missing']) {
      api.getSkillLibrary.mockClear();
      const snapshot = succeeded(await workspace.execute({ kind: 'load', environment, preferredLibraryId }));
      expect(snapshot.selectedLibraryId).toBe('lib-c');
      expect(api.getSkillLibrary).toHaveBeenCalledExactlyOnceWith(environment, 'lib-c');
    }
  });

  it('creates and selects a Library through one workspace command', async () => {
    const workspace = createLibraryWorkspace();

    const result = await workspace.execute({
      kind: 'create',
      environment,
      name: 'Backend',
    });

    expect(result.status).toBe('succeeded');
    if (result.status !== 'succeeded') throw new Error('create should succeed');
    const snapshot = result.snapshot;
    expect(snapshot.phase).toBe('ready');
    expect(snapshot.selectedLibraryId).toBe('lib-1');
    expect(snapshot.detail).toEqual(emptyDetail);
    expect(api.createSkillLibrary).toHaveBeenCalledWith(environment, 'Backend');
    expect(api.getSkillLibrary).toHaveBeenCalledWith(environment, 'lib-1');
  });

  it('keeps the last ready snapshot when rename fails', async () => {
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    api.getSkillLibrary.mockResolvedValue(emptyDetail);
    api.renameSkillLibrary.mockRejectedValue({ kind: 'staleTarget' });
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));

    const result = await workspace.execute({
      kind: 'rename', environment, libraryId: 'lib-1', name: 'Renamed',
    });

    expect(result.status).toBe('failed');
    if (result.status !== 'failed') throw new Error('rename should fail');
    expect(result.failureSource).toBe('command');
    expect(result.snapshot.phase).toBe('ready');
    expect(result.snapshot.catalog).toBe(createdCatalog);
    expect(result.snapshot.detail).toBe(emptyDetail);
  });

  it('deletes an unselected Library without changing the current selection or detail', async () => {
    const catalog = threeLibraryCatalog;
    const detailA = { id: 'lib-a', name: 'A', skills: [], usages: [] } satisfies SkillLibraryDetail;
    api.listSkillLibraries.mockResolvedValue(catalog);
    api.getSkillLibrary.mockResolvedValue(detailA);
    api.deleteSkillLibrary.mockResolvedValue({
      ...catalog,
      libraries: [catalog.libraries[0], catalog.libraries[2]],
      revision: 'catalog-after-delete',
    });
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));
    vi.clearAllMocks();

    const result = await workspace.execute({
      kind: 'delete',
      environment,
      libraryId: 'lib-b',
    });

    const snapshot = succeeded(result);
    expect(api.deleteSkillLibrary).toHaveBeenCalledWith(environment, 'lib-b');
    expect(api.listSkillLibraries).not.toHaveBeenCalled();
    expect(api.getSkillLibrary).not.toHaveBeenCalled();
    expect(snapshot.selectedLibraryId).toBe('lib-a');
    expect(snapshot.detail).toBe(detailA);
    expect(snapshot.catalog?.libraries.map((library) => library.id)).toEqual(['lib-a', 'lib-c']);
  });

  it('selects the next Library after deleting the current middle item', async () => {
    api.listSkillLibraries.mockResolvedValue(threeLibraryCatalog);
    api.getSkillLibrary.mockImplementation(async (_environment, id) => detailFor(id));
    api.deleteSkillLibrary.mockResolvedValue({
      ...threeLibraryCatalog,
      libraries: [threeLibraryCatalog.libraries[0], threeLibraryCatalog.libraries[2]],
      revision: 'catalog-without-b',
    });
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));
    succeeded(await workspace.execute({ kind: 'select', environment, libraryId: 'lib-b' }));
    vi.clearAllMocks();

    const snapshot = succeeded(await workspace.execute({
      kind: 'delete', environment, libraryId: 'lib-b',
    }));

    expect(snapshot.selectedLibraryId).toBe('lib-c');
    expect(snapshot.detail?.id).toBe('lib-c');
    expect(api.getSkillLibrary).toHaveBeenCalledWith(environment, 'lib-c');
  });

  it('selects the previous Library after deleting the current final item', async () => {
    api.listSkillLibraries.mockResolvedValue(threeLibraryCatalog);
    api.getSkillLibrary.mockImplementation(async (_environment, id) => detailFor(id));
    api.deleteSkillLibrary.mockResolvedValue({
      ...threeLibraryCatalog,
      libraries: [threeLibraryCatalog.libraries[0], threeLibraryCatalog.libraries[1]],
      revision: 'catalog-without-c',
    });
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));
    succeeded(await workspace.execute({ kind: 'select', environment, libraryId: 'lib-c' }));

    const snapshot = succeeded(await workspace.execute({
      kind: 'delete', environment, libraryId: 'lib-c',
    }));

    expect(snapshot.selectedLibraryId).toBe('lib-b');
    expect(snapshot.detail?.id).toBe('lib-b');
  });

  it('clears selection after deleting the only Library', async () => {
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    api.getSkillLibrary.mockResolvedValue(emptyDetail);
    api.deleteSkillLibrary.mockResolvedValue(emptyCatalog);
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));

    const snapshot = succeeded(await workspace.execute({
      kind: 'delete', environment, libraryId: 'lib-1',
    }));

    expect(snapshot.selectedLibraryId).toBeNull();
    expect(snapshot.detail).toBeNull();
    expect(snapshot.detailPhase).toBe('idle');
  });

  it('keeps the previous snapshot when Library deletion fails', async () => {
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    api.getSkillLibrary.mockResolvedValue(emptyDetail);
    api.deleteSkillLibrary.mockRejectedValue({ kind: 'staleTarget' });
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));

    const result = await workspace.execute({
      kind: 'delete', environment, libraryId: 'lib-1',
    });

    expect(result.status).toBe('failed');
    if (result.status !== 'failed') throw new Error('delete should fail');
    expect(result.failureSource).toBe('command');
    expect(result.snapshot.phase).toBe('ready');
    expect(result.snapshot.catalog).toBe(createdCatalog);
    expect(result.snapshot.detail).toBe(emptyDetail);
  });

  it('does not run deletion while another write flow owns admission', async () => {
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    api.getSkillLibrary.mockResolvedValue(emptyDetail);
    write.runBusinessWrite.mockResolvedValue({
      status: 'notRun',
      reason: 'installFlowActive',
    });
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));

    const result = await workspace.execute({
      kind: 'delete', environment, libraryId: 'lib-1',
    });

    expect(result).toEqual({ status: 'notRun', reason: 'writeBlocked' });
    expect(api.deleteSkillLibrary).not.toHaveBeenCalled();
    expect(workspace.getSnapshot(environment).phase).toBe('ready');
    expect(workspace.getSnapshot(environment).selectedLibraryId).toBe('lib-1');
  });

  it('keeps deletion successful when loading the fallback detail fails', async () => {
    api.listSkillLibraries.mockResolvedValue(threeLibraryCatalog);
    api.getSkillLibrary.mockImplementation(async (_environment, id) => detailFor(id));
    api.deleteSkillLibrary.mockResolvedValue({
      ...threeLibraryCatalog,
      libraries: [threeLibraryCatalog.libraries[0], threeLibraryCatalog.libraries[2]],
      revision: 'catalog-without-b',
    });
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));
    succeeded(await workspace.execute({ kind: 'select', environment, libraryId: 'lib-b' }));
    api.getSkillLibrary.mockRejectedValueOnce({ kind: 'io', data: { message: 'unavailable' } });

    const snapshot = succeeded(await workspace.execute({
      kind: 'delete', environment, libraryId: 'lib-b',
    }));

    expect(snapshot.catalog?.libraries.map((library) => library.id)).toEqual(['lib-a', 'lib-c']);
    expect(snapshot.selectedLibraryId).toBe('lib-c');
    expect(snapshot.detail).toBeNull();
    expect(snapshot.detailPhase).toBe('error');
    expect(snapshot.detailError).toEqual({ kind: 'io', data: { message: 'unavailable' } });
  });

  it('pins and adds discovered Skills before refreshing the catalog', async () => {
    const fetched = {
      discoverySession: {
        sessionId: 'session-1',
        environment,
        sourceFingerprint: 'source-1',
        expiresAtEpochMs: 10_000,
      },
      sourceType: 'git',
      sourceUrl: 'https://example.com/repo',
      redirectedDownloadHost: null,
      gitRef: null,
      skillFilter: null,
      skills: [{
        name: 'api-design',
        installDirName: 'api-design',
        description: 'Design APIs',
        relativePath: 'skills/api-design',
      }],
    } satisfies FetchResult;
    const handle = {
      sessionId: 'session-1',
      skillPath: 'skills/api-design',
      environment,
      payloadId: 'payload-1',
      manifestHash: 'manifest-1',
      sourceFingerprint: 'source-1',
      expiresAtEpochMs: 10_000,
    } satisfies AcquiredPayloadHandle;
    const detail: SkillLibraryDetail = {
      id: 'lib-1',
      name: 'Backend',
      usages: [],
      skills: [{
        name: 'api-design',
        description: 'Design APIs',
        source: 'https://example.com/repo',
        sourceType: 'git',
        sourceUrl: 'https://example.com/repo',
        skillPath: 'skills/api-design',
        pluginName: null,
  refName: null,
  contentHash: 'manifest-1',
  updatedAt: null,
      }],
    };
    api.acquireSelectedPayloads.mockResolvedValue([handle]);
    const preview = libraryPreview('preview-1', [
      { skillName: 'api-design', targetPath: '/libraries/lib-1/skills/api-design' },
    ]);
    api.previewAddLibrarySkills.mockResolvedValue(preview);
    api.addSkillsToLibrary.mockResolvedValue({
      results: [{ skillName: 'api-design', status: 'succeeded', error: null }],
      library: detail,
      membership: membershipOutcome(),
    });
    api.listSkillLibraries.mockResolvedValue({
      ...createdCatalog,
      libraries: [{ ...createdCatalog.libraries[0], skillCount: 1 }],
    });
    const workspace = createLibraryWorkspace();

    const prepared = succeeded(await workspace.execute({
      kind: 'addSkills',
      environment,
      libraryId: 'lib-1',
      discovery: fetched,
    }));

    expect(prepared.add).toMatchObject({ status: 'ready', preview });
    const snapshot = succeeded(await workspace.execute({
      kind: 'confirmAddSkills', id: workspace.getSnapshot(environment).add!.id,
      environment,
      acknowledgeRedirect: false,
    }));
    expect(snapshot.detail).toEqual(detail);
    expect(api.acquireSelectedPayloads).toHaveBeenCalledWith({
      discoverySession: fetched.discoverySession,
      skillPaths: ['skills/api-design'],
    });
    expect(api.addSkillsToLibrary).toHaveBeenCalledWith({
      request: {
        environment,
        libraryId: 'lib-1',
        discoverySession: fetched.discoverySession,
        skills: [{ skillName: 'api-design', payload: handle }],
      },
      expectedToken: preview.token,
      membership: preview.membership,
      acknowledgeRedirect: false,
    });
  });

  it('keeps a committed add result when its display snapshot and catalog refresh fail', async () => {
    const fetched = {
      discoverySession: {
        sessionId: 'session-1', environment, sourceFingerprint: 'source-1', expiresAtEpochMs: 10_000,
      },
      sourceType: 'git',
      sourceUrl: 'https://example.com/repo',
      redirectedDownloadHost: null,
      gitRef: null,
      skillFilter: null,
      skills: [{ name: 'api', installDirName: 'api', description: 'API', relativePath: 'skills/api' }],
    } satisfies FetchResult;
    const handle = {
      sessionId: 'session-1',
      skillPath: 'skills/api',
      environment,
      payloadId: 'payload-api',
      manifestHash: 'manifest-api',
      sourceFingerprint: 'source-1',
      expiresAtEpochMs: 10_000,
    } satisfies AcquiredPayloadHandle;
    const snapshotError = { kind: 'io', data: { message: 'snapshot failed' } } as const;
    api.acquireSelectedPayloads.mockResolvedValue([handle]);
    api.previewAddLibrarySkills.mockResolvedValue(libraryPreview('preview-failure', [
      { skillName: 'api', targetPath: '/libraries/lib-1/skills/api' },
    ]));
    api.addSkillsToLibrary.mockResolvedValue({
      results: [{ skillName: 'api', status: 'succeeded', error: null }],
      library: null,
      membership: { scopes: [], cleanup: [], snapshotError },
    });
    api.listSkillLibraries.mockRejectedValue(snapshotError);
    const workspace = createLibraryWorkspace();

    succeeded(await workspace.execute({
      kind: 'addSkills', environment, libraryId: 'lib-1', discovery: fetched,
    }));
    const result = succeeded(await workspace.execute({
      kind: 'confirmAddSkills', id: workspace.getSnapshot(environment).add!.id, environment, acknowledgeRedirect: false,
    }));

    expect(result.lastAddResults[0].status).toBe('succeeded');
    expect(result.membershipOutcomes['lib-1']?.snapshotError).toEqual(snapshotError);
    expect(result.catalogError).toEqual(snapshotError);
    expect(api.addSkillsToLibrary).toHaveBeenCalledOnce();
  });

  it('owns retirement preview, commit, and membership outcome in one workspace', async () => {
    const preview = {
      skillName: 'api',
      token: 'retire-1',
      membership: membershipPreview('membership-retire'),
    };
    api.previewRemoveLibrarySkill.mockResolvedValue(preview);
    api.removeLibrarySkill.mockResolvedValue({
      library: emptyDetail,
      membership: {
        scopes: [{
          context: { environment, scope: { scope: 'global' } },
          state: 'pending',
          error: null,
        }],
        cleanup: [],
        snapshotError: null,
      },
    });
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    const workspace = createLibraryWorkspace();

    const prepared = succeeded(await workspace.execute({
      kind: 'prepareRetire', environment, libraryId: 'lib-1', skillName: 'api',
    }));
    expect(prepared.pendingRetire?.preview).toEqual(preview);

    const completed = succeeded(await workspace.execute({
      kind: 'confirmRetire', environment,
    }));

    expect(completed.pendingRetire).toBeNull();
    expect(completed.membershipOutcomes['lib-1']?.scopes[0].state).toBe('pending');
    expect(api.removeLibrarySkill).toHaveBeenCalledWith({
      request: { environment, libraryId: 'lib-1', skillName: 'api' },
      expectedToken: 'retire-1',
      membership: preview.membership,
    });
  });

  it('ignores a retirement preview completed after another workspace command', async () => {
    let resolvePreview!: (value: unknown) => void;
    api.previewRemoveLibrarySkill.mockReturnValue(new Promise((resolve) => {
      resolvePreview = resolve;
    }));
    api.getSkillLibrary.mockResolvedValue(detailFor('lib-2'));
    const workspace = createLibraryWorkspace();

    const stale = workspace.execute({
      kind: 'prepareRetire', environment, libraryId: 'lib-1', skillName: 'api',
    });
    await workspace.execute({ kind: 'select', environment, libraryId: 'lib-2' });
    resolvePreview({
      skillName: 'api', token: 'old', membership: membershipPreview('old'),
    });
    await stale;

    expect(workspace.getSnapshot(environment).selectedLibraryId).toBe('lib-2');
    expect(workspace.getSnapshot(environment).pendingRetire).toBeNull();
  });

  it('clears an obsolete retirement preview when refreshing it fails', async () => {
    const preview = {
      skillName: 'api',
      token: 'retire-1',
      membership: membershipPreview('membership-retire'),
    };
    api.previewRemoveLibrarySkill.mockResolvedValueOnce(preview);
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({
      kind: 'prepareRetire', environment, libraryId: 'lib-1', skillName: 'api',
    }));
    api.previewRemoveLibrarySkill.mockRejectedValueOnce({ kind: 'staleContext' });

    const result = await workspace.execute({
      kind: 'prepareRetire', environment, libraryId: 'lib-1', skillName: 'api',
    });

    expect(result.status).toBe('failed');
    expect(workspace.getSnapshot(environment).pendingRetire).toBeNull();
  });

  it('resumes membership through one workspace command', async () => {
    api.resumeLibraryMembership.mockResolvedValue({
      scopes: [],
      cleanup: [],
      snapshotError: null,
    });
    const workspace = createLibraryWorkspace();
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    succeeded(await workspace.execute({ kind: 'load', environment }));
    const refreshedDetail = { ...emptyDetail, name: 'Refreshed' };
    api.getSkillLibrary.mockResolvedValue(refreshedDetail);

    const snapshot = succeeded(await workspace.execute({
      kind: 'resumeMembership', environment, libraryId: 'lib-1',
    }));

    expect(snapshot.membershipOutcomes['lib-1']).toEqual({
      scopes: [], cleanup: [], snapshotError: null,
    });
    expect(api.resumeLibraryMembership).toHaveBeenCalledWith(environment, 'lib-1');
    expect(snapshot.detail).toEqual(refreshedDetail);
    const reloaded = succeeded(await workspace.execute({ kind: 'load', environment }));
    expect(reloaded.membershipOutcomes).toEqual({});
  });

  it('preserves the completed resume and exposes a failed detail refresh', async () => {
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    api.resumeLibraryMembership.mockResolvedValue(membershipOutcome());
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));
    const error = { kind: 'io', data: { message: 'refresh failed' } } as const;
    api.getSkillLibrary.mockRejectedValue(error);

    const snapshot = succeeded(await workspace.execute({
      kind: 'resumeMembership', environment, libraryId: 'lib-1',
    }));

    expect(snapshot.detail).toEqual(emptyDetail);
    expect(snapshot.membershipOutcomes['lib-1']?.snapshotError).toEqual(error);
    expect(api.resumeLibraryMembership).toHaveBeenCalledOnce();
  });

  it('keeps membership results with their Library through refresh and other Library operations', async () => {
    api.listSkillLibraries.mockResolvedValue(threeLibraryCatalog);
    api.getSkillLibrary.mockImplementation(async (_environment, id) => detailFor(id));
    const pending = {
      scopes: [{ context: { environment, scope: { scope: 'global' } }, state: 'pending', error: null }],
      cleanup: [], snapshotError: null,
    };
    api.resumeLibraryMembership.mockResolvedValueOnce(pending).mockResolvedValueOnce(membershipOutcome());
    const workspace = createLibraryWorkspace();
    succeeded(await workspace.execute({ kind: 'load', environment }));
    succeeded(await workspace.execute({ kind: 'resumeMembership', environment, libraryId: 'lib-a' }));
    succeeded(await workspace.execute({ kind: 'select', environment, libraryId: 'lib-b' }));
    succeeded(await workspace.execute({ kind: 'resumeMembership', environment, libraryId: 'lib-b' }));
    const reloaded = succeeded(await workspace.execute({ kind: 'load', environment }));

    expect(reloaded.selectedLibraryId).toBe('lib-b');
    expect(reloaded.membershipOutcomes['lib-a']).toEqual(pending);
    const returned = succeeded(await workspace.execute({ kind: 'select', environment, libraryId: 'lib-a' }));
    expect(returned.membershipOutcomes['lib-a']).toEqual(pending);
    expect(workspace.getSnapshot({ kind: 'wsl', distro_name: 'Ubuntu' }).membershipOutcomes).toEqual({});
  });

  it('does not restore a membership result that arrives after changing Libraries', async () => {
    let finish!: (value: unknown) => void;
    api.resumeLibraryMembership.mockReturnValue(new Promise((resolve) => { finish = resolve; }));
    api.getSkillLibrary.mockResolvedValue(detailFor('lib-b'));
    const workspace = createLibraryWorkspace();
    const old = workspace.execute({ kind: 'resumeMembership', environment, libraryId: 'lib-a' });
    succeeded(await workspace.execute({ kind: 'select', environment, libraryId: 'lib-b' }));
    finish(membershipOutcome());
    await old;

    expect(workspace.getSnapshot(environment).membershipOutcomes).toEqual({});
  });

  it('reuses an inspected source when adding only the selected Skills', async () => {
    const fetched = {
      discoverySession: {
        sessionId: 'session-1',
        environment,
        sourceFingerprint: 'source-1',
        expiresAtEpochMs: 10_000,
      },
      sourceType: 'git',
      sourceUrl: 'https://example.com/repo',
      redirectedDownloadHost: null,
      gitRef: null,
      skillFilter: null,
      skills: [
        { name: 'api', installDirName: 'api', description: 'API', relativePath: 'skills/api' },
        { name: 'ui', installDirName: 'ui', description: 'UI', relativePath: 'skills/ui' },
      ],
    } satisfies FetchResult;
    api.acquireSelectedPayloads.mockResolvedValue([]);
    api.previewAddLibrarySkills.mockResolvedValue(libraryPreview('preview-2', []));
    const workspace = createLibraryWorkspace();

    await workspace.execute({
      kind: 'addSkills',
      environment,
      libraryId: 'lib-1',
      discovery: fetched,
      skillPaths: ['skills/ui'],
    });

    expect(api.acquireSelectedPayloads).toHaveBeenCalledWith({
      discoverySession: fetched.discoverySession,
      skillPaths: ['skills/ui'],
    });
  });

  it('prepares a fresh preview containing only failed Skills after a partial batch result', async () => {
    const fetched = {
      discoverySession: {
        sessionId: 'session-1',
        environment,
        sourceFingerprint: 'source-1',
        expiresAtEpochMs: 10_000,
      },
      sourceType: 'git',
      sourceUrl: 'https://example.com/repo',
      redirectedDownloadHost: null,
      gitRef: null,
      skillFilter: null,
      skills: [
        { name: 'api', installDirName: 'api', description: 'API', relativePath: 'skills/api' },
        { name: 'ui', installDirName: 'ui', description: 'UI', relativePath: 'skills/ui' },
      ],
    } satisfies FetchResult;
    const handles = ['api', 'ui'].map((name) => ({
      sessionId: 'session-1',
      skillPath: `skills/${name}`,
      environment,
      payloadId: `payload-${name}`,
      manifestHash: `manifest-${name}`,
      sourceFingerprint: 'source-1',
      expiresAtEpochMs: 10_000,
    })) satisfies AcquiredPayloadHandle[];
    api.acquireSelectedPayloads.mockResolvedValue(handles);
    api.previewAddLibrarySkills
      .mockResolvedValueOnce(libraryPreview('preview-1', [
          { skillName: 'api', targetPath: '/libraries/lib-1/skills/api' },
          { skillName: 'ui', targetPath: '/libraries/lib-1/skills/ui' },
      ]))
      .mockResolvedValueOnce(libraryPreview('preview-retry', [
        { skillName: 'ui', targetPath: '/libraries/lib-1/skills/ui' },
      ]));
    api.addSkillsToLibrary.mockResolvedValue({
      results: [
        { skillName: 'api', status: 'succeeded', error: null },
        { skillName: 'ui', status: 'failed', error: { kind: 'staleTarget' } },
      ],
      library: emptyDetail,
      membership: membershipOutcome(),
    });
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    const workspace = createLibraryWorkspace();

    await workspace.execute({
      kind: 'addSkills',
      environment,
      libraryId: 'lib-1',
      discovery: fetched,
    });
    const snapshot = succeeded(await workspace.execute({
      kind: 'confirmAddSkills', id: workspace.getSnapshot(environment).add!.id,
      environment,
      acknowledgeRedirect: false,
    }));

    expect(snapshot.lastAddResults).toHaveLength(2);
    expect(snapshot.add).toMatchObject({ status: 'ready', request: { skills: [{ skillName: 'ui', payload: handles[1] }] } });
    expect(api.previewAddLibrarySkills).toHaveBeenLastCalledWith({
      environment,
      libraryId: 'lib-1',
      discoverySession: fetched.discoverySession,
      skills: [{ skillName: 'ui', payload: handles[1] }],
    });

    api.addSkillsToLibrary.mockResolvedValueOnce({
      results: [{ skillName: 'ui', status: 'succeeded', error: null }],
      library: emptyDetail,
      membership: membershipOutcome(),
    });
    const completed = succeeded(await workspace.execute({
      kind: 'confirmAddSkills', environment, id: snapshot.add!.id, acknowledgeRedirect: false,
    }));
    expect(api.addSkillsToLibrary).toHaveBeenLastCalledWith(expect.objectContaining({
      request: expect.objectContaining({ skills: [{ skillName: 'ui', payload: handles[1] }] }),
      expectedToken: previewToken('preview-retry'),
    }));
    expect(completed.lastAddResults.map(item => [item.skillName, item.status])).toEqual([
      ['api', 'succeeded'], ['ui', 'succeeded'],
    ]);
    expect(completed.add).toBeNull();
  });

  it('keeps a failed retry preview visible and lets the user prepare it again', async () => {
    const fetched = {
      discoverySession: {
        sessionId: 'session-1',
        environment,
        sourceFingerprint: 'source-1',
        expiresAtEpochMs: 10_000,
      },
      sourceType: 'git',
      sourceUrl: 'https://example.com/repo',
      redirectedDownloadHost: null,
      gitRef: null,
      skillFilter: null,
      skills: [{ name: 'ui', installDirName: 'ui', description: 'UI', relativePath: 'skills/ui' }],
    } satisfies FetchResult;
    const handle = {
      sessionId: 'session-1',
      skillPath: 'skills/ui',
      environment,
      payloadId: 'payload-ui',
      manifestHash: 'manifest-ui',
      sourceFingerprint: 'source-1',
      expiresAtEpochMs: 10_000,
    } satisfies AcquiredPayloadHandle;
    api.acquireSelectedPayloads.mockResolvedValue([handle]);
    api.previewAddLibrarySkills
      .mockResolvedValueOnce(libraryPreview('preview-1', [
        { skillName: 'ui', targetPath: '/libraries/lib-1/skills/ui' },
      ]))
      .mockRejectedValueOnce({ kind: 'staleTarget' });
    api.addSkillsToLibrary.mockResolvedValue({
      results: [{ skillName: 'ui', status: 'failed', error: { kind: 'staleTarget' } }],
      library: emptyDetail,
      membership: membershipOutcome(),
    });
    api.listSkillLibraries.mockResolvedValue(createdCatalog);
    const workspace = createLibraryWorkspace();

    await workspace.execute({
      kind: 'addSkills',
      environment,
      libraryId: 'lib-1',
      discovery: fetched,
    });
    const failed = succeeded(await workspace.execute({
      kind: 'confirmAddSkills', id: workspace.getSnapshot(environment).add!.id,
      environment,
      acknowledgeRedirect: false,
    }));

    expect(failed.add).toMatchObject({ status: 'retry', error: { kind: 'staleTarget' } });
    expect(failed.lastAddResults).toHaveLength(1);

    api.previewAddLibrarySkills.mockResolvedValueOnce(libraryPreview('preview-2', [
      { skillName: 'ui', targetPath: '/libraries/lib-1/skills/ui' },
    ]));
    const retried = succeeded(await workspace.execute({ kind: 'retryAddPreview', id: failed.add!.id, environment }));

    expect(retried.add).toMatchObject({ status: 'ready', preview: { token: { generation: 'preview-2' } } });
    expect(retried.lastAddResults).toEqual(failed.lastAddResults);
  });

  it('ignores an add preview that resolves after a newer command in the same Environment', async () => {
    const fetched = {
      discoverySession: {
        sessionId: 'session-1',
        environment,
        sourceFingerprint: 'source-1',
        expiresAtEpochMs: 10_000,
      },
      sourceType: 'git',
      sourceUrl: 'https://example.com/repo',
      redirectedDownloadHost: null,
      gitRef: null,
      skillFilter: null,
      skills: [{ name: 'ui', installDirName: 'ui', description: 'UI', relativePath: 'skills/ui' }],
    } satisfies FetchResult;
    api.acquireSelectedPayloads.mockResolvedValue([{
      sessionId: 'session-1',
      skillPath: 'skills/ui',
      environment,
      payloadId: 'payload-ui',
      manifestHash: 'manifest-ui',
      sourceFingerprint: 'source-1',
      expiresAtEpochMs: 10_000,
    } satisfies AcquiredPayloadHandle]);
    let resolvePreview!: (preview: LibraryAddPreview) => void;
    api.previewAddLibrarySkills.mockReturnValueOnce(new Promise((resolve) => {
      resolvePreview = resolve;
    }));
    const workspace = createLibraryWorkspace();

    const stale = workspace.execute({
      kind: 'addSkills',
      environment,
      libraryId: 'lib-1',
      discovery: fetched,
    });
    await vi.waitFor(() => expect(api.previewAddLibrarySkills).toHaveBeenCalled());
    await workspace.execute({ kind: 'load', environment });
    resolvePreview(libraryPreview('stale-preview', [
      { skillName: 'ui', targetPath: '/libraries/lib-1/skills/ui' },
    ]));
    expect(await stale).toEqual({ status: 'notRun', reason: 'superseded' });

    expect(workspace.getSnapshot(environment).add).toBeNull();
  });

  const discovery = {
    discoverySession: { sessionId: 'source', environment, sourceFingerprint: 's', expiresAtEpochMs: 10_000 },
    sourceType: 'git',
    sourceUrl: 'https://example.com/repo',
    redirectedDownloadHost: null,
    gitRef: null,
    skillFilter: null,
    skills: [{ name: 'ui', installDirName: 'ui', description: 'UI', relativePath: 'skills/ui' }],
  } satisfies FetchResult;

  it.each([
    { kind: 'staleTarget' },
    { kind: 'validation', data: { field: 'skillName', message: 'Already exists' } },
    { kind: 'directDownloadRedirectConfirmationRequired', data: { host: 'cdn.example.com' } },
  ])('offers a new preview when confirmation fails before writing ($kind)', async error => {
    const workspace = createLibraryWorkspace();
    api.acquireSelectedPayloads.mockResolvedValue([{ skillPath: 'skills/ui' }]);
    api.previewAddLibrarySkills.mockResolvedValue(libraryPreview('v1', []));
    api.addSkillsToLibrary.mockRejectedValueOnce(error);
    const prepared = succeeded(await workspace.execute({ kind: 'addSkills', environment, libraryId: 'lib-1', discovery }));
    const confirm = { kind: 'confirmAddSkills', environment, id: prepared.add!.id, acknowledgeRedirect: false } as const;
    expect(await workspace.execute(confirm)).toMatchObject({ status: 'failed', snapshot: { add: { status: 'retry', error } } });
    expect(await workspace.execute(confirm)).toMatchObject({ reason: 'superseded' });
  });

  it('does not replay a write after losing its receipt or after changing libraries', async () => {
    const workspace = createLibraryWorkspace();
    api.acquireSelectedPayloads.mockResolvedValue([{ skillPath: 'skills/ui' }]);
    api.previewAddLibrarySkills.mockResolvedValue(libraryPreview('v1', []));
    api.addSkillsToLibrary.mockRejectedValueOnce({ kind: 'io', data: { message: 'disconnected' } });
    const prepared = succeeded(await workspace.execute({ kind: 'addSkills', environment, libraryId: 'lib-1', discovery }));
    const confirm = { kind: 'confirmAddSkills', environment, id: prepared.add!.id, acknowledgeRedirect: false } as const;
    expect(await workspace.execute(confirm)).toMatchObject({ status: 'failed', snapshot: { add: { status: 'unknown' } } });
    expect(await workspace.execute(confirm)).toMatchObject({ reason: 'superseded' });
    const next = succeeded(await workspace.execute({ kind: 'addSkills', environment, libraryId: 'lib-1', discovery }));
    await workspace.execute({ kind: 'select', environment, libraryId: 'other' });
    expect(await workspace.execute({ ...confirm, id: next.add!.id })).toMatchObject({ reason: 'superseded' });
    expect(api.addSkillsToLibrary).toHaveBeenCalledOnce();
  });

  it('invalidates a consumed preview before notifying subscribers and drops expired handles', async () => {
    const workspace = createLibraryWorkspace();
    api.acquireSelectedPayloads.mockResolvedValue([{ skillPath: 'skills/ui' }]);
    api.previewAddLibrarySkills.mockResolvedValueOnce(libraryPreview('v1', []))
      .mockRejectedValueOnce({ kind: 'stalePayload' });
    api.addSkillsToLibrary.mockRejectedValueOnce({ kind: 'staleContext' });
    const prepared = succeeded(await workspace.execute({ kind: 'addSkills', environment, libraryId: 'lib-1', discovery }));
    const id = prepared.add!.id;
    const published: string[] = [];
    const unsubscribe = workspace.subscribe(() => {
      const session = workspace.getSnapshot(environment).add;
      if (session) published.push(session.status);
    });
    await workspace.execute({ kind: 'confirmAddSkills', environment, id, acknowledgeRedirect: false });
    unsubscribe();
    expect(published).toEqual(['executing', 'retry']);
    const refresh = await workspace.execute({ kind: 'retryAddPreview', environment, id });
    expect(refresh).toMatchObject({ status: 'failed', error: { kind: 'stalePayload' } });
    const expired = workspace.getSnapshot(environment).add!;
    expect(expired).not.toHaveProperty('request');
    expect(await workspace.execute({ kind: 'retryAddPreview', environment, id: expired.id })).toMatchObject({ status: 'notRun' });
    expect(api.previewAddLibrarySkills).toHaveBeenCalledTimes(2);
  });

  it('only submits the displayed preview once, even after a new session has opened', async () => {
    const workspace = createLibraryWorkspace();
    const prepare = async (libraryId: string) => {
      api.previewAddLibrarySkills.mockResolvedValueOnce(libraryPreview(libraryId, []));
      const snapshot = succeeded(await workspace.execute({ kind: 'addSkills', environment, libraryId, discovery }));
      return { kind: 'confirmAddSkills', environment, acknowledgeRedirect: false, id: snapshot.add!.id } as const;
    };
    api.acquireSelectedPayloads.mockResolvedValue([{ skillPath: 'skills/ui' }]);
    const first = await prepare('lib-1');
    await workspace.execute({ kind: 'discardAddSkills', environment, id: first.id });
    const next = await prepare('lib-2');
    expect(await workspace.execute(first)).toMatchObject({ reason: 'superseded' });
    expect(await workspace.execute({ ...next, environment: { kind: 'wsl', distro_name: 'Ubuntu' } }))
      .toMatchObject({ reason: 'superseded' });
    expect(api.addSkillsToLibrary).not.toHaveBeenCalled();
    api.addSkillsToLibrary.mockResolvedValueOnce({
      results: [{ skillName: 'ui', status: 'succeeded', error: null }],
      library: detailFor('lib-2'), membership: membershipOutcome(),
    });
    const submitted = workspace.execute(next);
    expect(await workspace.execute(next)).toMatchObject({ status: 'notRun' });
    expect(succeeded(await submitted).lastAddResults[0].status).toBe('succeeded');
    expect(api.addSkillsToLibrary).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({
      request: expect.objectContaining({ libraryId: 'lib-2' }),
      expectedToken: previewToken('lib-2'),
    }));
  });

  it('keeps Native and WSL Library add state isolated', async () => {
    const fetched = {
      discoverySession: {
        sessionId: 'session-native',
        environment,
        sourceFingerprint: 'source-native',
        expiresAtEpochMs: 10_000,
      },
      sourceType: 'git',
      sourceUrl: 'https://example.com/repo',
      redirectedDownloadHost: null,
      gitRef: null,
      skillFilter: null,
      skills: [{ name: 'ui', installDirName: 'ui', description: 'UI', relativePath: 'skills/ui' }],
    } satisfies FetchResult;
    api.acquireSelectedPayloads.mockResolvedValue([{
      sessionId: 'session-native',
      skillPath: 'skills/ui',
      environment,
      payloadId: 'payload-ui',
      manifestHash: 'manifest-ui',
      sourceFingerprint: 'source-native',
      expiresAtEpochMs: 10_000,
    } satisfies AcquiredPayloadHandle]);
    api.previewAddLibrarySkills.mockResolvedValue(libraryPreview('native-preview', [
      { skillName: 'ui', targetPath: '/libraries/lib-1/skills/ui' },
    ]));
    const wsl = { kind: 'wsl', distro_name: 'Ubuntu' } as const;
    api.listSkillLibraries.mockResolvedValueOnce({
      environment: wsl,
      libraries: [],
      revision: 'wsl-empty',
    });
    const workspace = createLibraryWorkspace();

    await workspace.execute({
      kind: 'addSkills',
      environment,
      libraryId: 'lib-1',
      discovery: fetched,
    });
    await workspace.execute({ kind: 'load', environment: wsl });

    expect(workspace.getSnapshot(environment).add).toMatchObject({ status: 'ready', preview: { token: { generation: 'native-preview' } } });
    expect(workspace.getSnapshot(wsl).add).toBeNull();
  });
});
