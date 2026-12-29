/* @vitest-environment jsdom */

import '@/test-utils';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { MemoryRouter, useLocation } from 'react-router-dom';
import { LibraryPage } from '../LibraryPage';
import type { LibraryWorkspaceState } from '@/lib/libraries/workspace';
import {
  checkLibrarySkillUpdates,
  prepareLibrarySkillUpdates,
  readLibrarySkillContent,
  updateLibrarySkills,
} from '@/hooks/useTauriApi';
import type { EnvironmentRef, LibraryMembershipOutcome, UpdateCheckResponse } from '@/bindings';
import { toast } from 'sonner';
import i18n from '@/i18n';
import { useLayoutStore } from '@/stores/layout';
import { clearReadingReturn } from '@/lib/translation/navigation';
import userEvent from '@testing-library/user-event';

const execute = vi.hoisted(() => vi.fn());
const addDialog = vi.hoisted(() => ({ props: null as Record<string, unknown> | null }));
const contextState = vi.hoisted(() => ({
  selectedContext: {
    environment: { kind: 'native' as const },
    scope: { scope: 'global' as const },
  },
}));
const membershipView = vi.hoisted(() => ({ outcome: null as LibraryMembershipOutcome | null }));

function LocationProbe() {
  return <span data-testid="location-search">{useLocation().search}</span>;
}
const workspaceView = vi.hoisted(() => ({
  catalog: {
    environment: { kind: 'native' as const },
    libraries: [{ id: 'lib-1', name: 'Backend', skillCount: 1 }],
    revision: 'catalog-1',
    usageProjection: [],
    usageInventoryComplete: true,
    usageInventoryProblemCount: 0,
  },
  selectedLibraryId: 'lib-1',
  detail: {
    id: 'lib-1',
    name: 'Backend',
    skills: [{
      name: 'api-design',
      description: 'Design APIs',
      source: 'https://example.com/repo',
      sourceType: 'git',
      sourceUrl: 'https://example.com/repo',
      skillPath: 'skills/api-design',
      pluginName: null,
      refName: null,
      contentHash: 'old-hash',
      updatedAt: null,
    }],
    usages: [],
  },
  detailPhase: 'ready',
  detailError: null,
  catalogError: null,
  pendingRetire: null,
}) as Pick<
  LibraryWorkspaceState,
  'catalog' | 'selectedLibraryId' | 'detail' | 'detailPhase' | 'detailError' | 'catalogError'
> & Pick<LibraryWorkspaceState, 'pendingRetire'>);

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, values?: Record<string, unknown>) => (
      values ? `${key}:${JSON.stringify(values)}` : key
    ),
  }),
}));

vi.mock('@/stores/workspace-context', () => ({
  useWorkspaceContextStore: (selector: (state: unknown) => unknown) => selector(contextState),
}));

vi.mock('@/stores/environment', () => ({
  useEnvironmentStore: (selector: (state: unknown) => unknown) => selector({
    environments: [{
      environment: { kind: 'native' },
      displayName: 'Windows',
      status: 'available',
      revision: 1,
      error: null,
    }],
  }),
}));

vi.mock('@/components/library', async (importOriginal) => ({
  ...await importOriginal<typeof import('@/components/library')>(),
  LibraryAddDialog: (props: Record<string, unknown>) => {
    addDialog.props = props;
    return <div role="dialog" aria-label="library-add-dialog" />;
  },
}));

vi.mock('@/hooks/useLibraryWorkspace', () => ({
  useLibraryWorkspace: () => ({
    environment: { kind: 'native' },
    phase: 'ready',
    catalog: workspaceView.catalog,
    selectedLibraryId: workspaceView.selectedLibraryId,
    detail: workspaceView.detail,
    detailPhase: workspaceView.detailPhase,
    detailError: workspaceView.detailError,
    catalogError: workspaceView.catalogError,
    add: null,
    pendingRetire: workspaceView.pendingRetire,
    lastAddResults: [],
    membershipOutcomes: membershipView.outcome ? { 'lib-1': membershipView.outcome } : {},
    version: 1,
    execute,
  }),
}));

vi.mock('@/hooks/useTauriApi', () => ({
  checkLibrarySkillUpdates: vi.fn(),
  readLibrarySkillContent: vi.fn(),
  prepareLibrarySkillUpdates: vi.fn(),
  cancelUpdatePreparation: vi.fn(async () => {}),
  updateLibrarySkills: vi.fn(),
}));

function availableUpdates(...names: string[]): UpdateCheckResponse {
  return {
    skipped: [],
    outcome: 'completed',
    sources: [],
    skills: names.map(name => ({
      name,
      source: 'https://example.com/repo',
      hasUpdate: true,
      status: 'updateAvailable',
      capability: { canRunUpdate: true, canCheckForUpdates: true, canCheckAutomatically: true, reason: null },
      reason: null,
      gitRef: null,
      sourceUrl: 'https://example.com/repo',
      skillPath: `skills/${name}`,
      freshness: 'fresh',
    })),
  };
}

describe('LibraryPage maintenance', () => {
  it('retains the document during a member revision reload and exposes retry after failure', async () => {
    let rejectRead!: (error: Error) => void;
    vi.mocked(readLibrarySkillContent).mockResolvedValueOnce('Previous member document')
      .mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectRead = reject; }))
      .mockResolvedValueOnce('Updated member document');
    const view = render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'api-design' }));
    const previous = await screen.findByText('Previous member document');
    workspaceView.detail = { ...workspaceView.detail!, skills: workspaceView.detail!.skills.map(skill => ({ ...skill, contentHash: 'new-hash' })) };
    view.rerender(<MemoryRouter><LibraryPage /></MemoryRouter>);
    await waitFor(() => expect(readLibrarySkillContent).toHaveBeenCalledTimes(2));
    expect(screen.getByText('Previous member document')).toBe(previous);
    expect(screen.getByText('skills.detail.refreshing')).toBeTruthy();
    await act(async () => rejectRead(new Error('Read failed')));
    expect(screen.getByText('Previous member document')).toBe(previous);
    expect(screen.getByText(/skills.detail.showingPreviousContent/)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'skills.detail.retry' }));
    expect(await screen.findByText('Updated member document')).toBeTruthy();
  });

  it.each(['before', 'after'])('resumes an interrupted read when the old response arrives %s returning', async (timing) => {
    let finish!: (content: string) => void;
    vi.mocked(readLibrarySkillContent)
      .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
      .mockResolvedValueOnce('Current document');
    const first = workspaceView.detail!;
    workspaceView.catalog!.libraries.push({ id: 'lib-2', name: 'Other', skillCount: 1 });
    const page = () => <MemoryRouter><LibraryPage /></MemoryRouter>;
    const view = render(page());
    fireEvent.click(screen.getByRole('button', { name: 'api-design' }));
    workspaceView.selectedLibraryId = 'lib-2';
    workspaceView.detail = { ...first, id: 'lib-2', name: 'Other' };
    view.rerender(page());
    if (timing === 'before') await act(async () => finish('Old document'));

    workspaceView.selectedLibraryId = 'lib-1';
    workspaceView.detail = first;
    view.rerender(page());
    expect(await screen.findByText('Current document')).toBeTruthy();
    if (timing === 'after') await act(async () => finish('Old document'));
    expect(screen.getByText('Current document')).toBeTruthy();
    expect(readLibrarySkillContent).toHaveBeenCalledTimes(2);
  });

  it('keeps the selected member document when activating its row again', async () => {
    vi.mocked(readLibrarySkillContent).mockResolvedValue('Member document');
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'api-design' }));
    const document = await screen.findByText('Member document');
    fireEvent.click(screen.getByRole('button', { name: /api-design https/ }));
    expect(readLibrarySkillContent).toHaveBeenCalledTimes(1);
    expect(screen.getByText('Member document')).toBe(document);
  });

  it('browses members without selecting until activation and restores focus after closing detail', async () => {
    const user = userEvent.setup();
    workspaceView.detail!.skills.push({ ...workspaceView.detail!.skills[0], name: 'writing' });
    vi.mocked(readLibrarySkillContent).mockResolvedValue('Member document');
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    act(() => screen.getByRole('button', { name: 'api-design' }).focus());
    await user.keyboard('{Enter}');
    const current = screen.getByRole('button', { name: /api-design https/ });
    expect(document.activeElement).toBe(current);
    await user.keyboard('{ArrowDown}');
    const next = screen.getByRole('button', { name: /writing https/ });
    expect(document.activeElement).toBe(next);
    expect(next.getAttribute('aria-current')).toBeNull();
    expect(readLibrarySkillContent).toHaveBeenCalledTimes(1);
    await user.keyboard(' ');
    await waitFor(() => expect(next.getAttribute('aria-current')).toBe('true'));
    act(() => screen.getByRole('button', { name: 'common.close' }).focus());
    await user.keyboard('{Enter}');
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'writing' }));
  });

  it('clears library search before closing detail and limits find to the member list', async () => {
    const user = userEvent.setup();
    vi.mocked(readLibrarySkillContent).mockResolvedValue('Member document');
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    act(() => screen.getByRole('button', { name: 'api-design' }).focus());
    await user.keyboard('{Enter}');
    await user.keyboard('{Control>}f{/Control}');
    const search = screen.getByRole('searchbox', { name: 'libraries.searchSkills' });
    expect(document.activeElement).toBe(search);
    await user.type(search, 'no results', { skipClick: true });
    await user.keyboard('{Escape}');
    expect((search as HTMLInputElement).value).toBe('');
    expect(document.activeElement).toBe(search);
    expect(useLayoutStore.getState().libraryDetailOpen).toBe(true);
    const close = screen.getByRole('button', { name: 'common.close' });
    act(() => close.focus());
    await user.keyboard('{Control>}f{/Control}');
    expect(document.activeElement).toBe(close);
    act(() => search.focus());
    await user.keyboard('{Escape}');
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'api-design' }));
  });

  it('leaves composing Escape to the input method without clearing search or closing detail', async () => {
    vi.mocked(readLibrarySkillContent).mockResolvedValue('Member document');
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'api-design' }));
    await screen.findByText('Member document');
    const search = screen.getByRole('searchbox', { name: 'libraries.searchSkills' });
    fireEvent.change(search, { target: { value: 'api' } });
    fireEvent.keyDown(search, { key: 'Escape', isComposing: true });
    expect((search as HTMLInputElement).value).toBe('api');
    expect(useLayoutStore.getState().libraryDetailOpen).toBe(true);
  });

  it.each([false, true])('从设置返回时只恢复原环境的库成员，切换环境为 %s', async switched => {
    const view = render(<MemoryRouter>
      <a href="/settings" onClick={event => event.preventDefault()}>Settings</a>
      <LibraryPage />
    </MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'api-design' }));
    await screen.findByText('API design');
    fireEvent.click(screen.getByRole('link', { name: 'Settings' }));
    view.unmount();
    vi.mocked(readLibrarySkillContent).mockClear();
    if (switched) {
      (contextState.selectedContext as { environment: EnvironmentRef }).environment = {
        kind: 'wsl', distro_name: 'Ubuntu',
      };
    }
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    if (switched) {
      expect(await screen.findByText('skills.noSelection')).toBeTruthy();
      expect(readLibrarySkillContent).not.toHaveBeenCalled();
    } else {
      expect(await screen.findByText('API design')).toBeTruthy();
    }
  });

  it('opens the library member requested by the Skills detail link', async () => {
    vi.mocked(readLibrarySkillContent).mockResolvedValue('Library content');
    render(<MemoryRouter initialEntries={['/libraries?library=lib-1&skill=api-design']}><LibraryPage /></MemoryRouter>);
    await waitFor(() => expect(readLibrarySkillContent).toHaveBeenCalledWith({ kind: 'native' }, 'lib-1', 'api-design'));
    expect(await screen.findByText('Library content')).toBeTruthy();
  });

  beforeEach(() => {
    clearReadingReturn();
    useLayoutStore.setState({ libraryDetailOpen: false });
    vi.clearAllMocks();
    addDialog.props = null;
    workspaceView.catalog = {
      environment: { kind: 'native' },
      libraries: [{ id: 'lib-1', name: 'Backend', skillCount: 1 }],
      revision: 'catalog-1',
      usageProjection: [],
      usageInventoryComplete: true,
      usageInventoryProblemCount: 0,
    };
    workspaceView.selectedLibraryId = 'lib-1';
    workspaceView.detail = {
      id: 'lib-1',
      name: 'Backend',
      skills: [{
        name: 'api-design',
        description: 'Design APIs',
        source: 'https://example.com/repo',
        sourceType: 'git',
        sourceUrl: 'https://example.com/repo',
        skillPath: 'skills/api-design',
        pluginName: null,
        refName: null,
        contentHash: 'old-hash',
        updatedAt: null,
      }],
      usages: [],
    };
    workspaceView.detailPhase = 'ready';
    workspaceView.detailError = null;
    workspaceView.catalogError = null;
    workspaceView.pendingRetire = null;
    membershipView.outcome = null;
    (contextState.selectedContext as { environment: EnvironmentRef }).environment = { kind: 'native' };
    execute.mockResolvedValue({ status: 'succeeded', snapshot: {} });
    vi.mocked(readLibrarySkillContent).mockReset().mockResolvedValue('# API design');
    vi.mocked(checkLibrarySkillUpdates).mockResolvedValue(availableUpdates('api-design'));
    vi.mocked(prepareLibrarySkillUpdates).mockResolvedValue({
      blocked: [], redirectedDownloadHosts: [],
      skillNames: ['api-design'],
    });
    vi.mocked(updateLibrarySkills).mockResolvedValue({
        sources: [],
        results: [{
          skillName: 'api-design',
          status: 'succeeded',
          sourceResultId: 'source-1',
          contentCommit: 'succeeded',
          catalogCommit: 'succeeded',
          error: null,
        }],
        outcome: 'succeeded',
        library: {
          id: 'lib-1',
          name: 'Backend',
          skills: [],
          usages: [],
        },
        membership: { scopes: [], cleanup: [], snapshotError: null },
    });
  });

  it('搜索库成员后，批量更新只包含当前可见的待更新成员', async () => {
    const [first] = workspaceView.detail!.skills;
    workspaceView.detail!.skills = [first, { ...first, name: 'other' }];
    vi.mocked(checkLibrarySkillUpdates).mockResolvedValueOnce(availableUpdates('api-design', 'other'));
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'libraries.checkUpdates' }));
    await screen.findByRole('button', { name: 'libraries.updateCount:{"count":2}' });
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'api-design' } });
    fireEvent.click(screen.getByRole('button', { name: 'libraries.updateCount:{"count":1}' }));
    await screen.findByText(/libraries.confirmUpdateDescription/);
    expect(prepareLibrarySkillUpdates).toHaveBeenCalledWith(expect.any(String),
      expect.objectContaining({ skillNames: ['api-design'] }));
  });

  it('checks metadata first and submits one Library update after confirmation', async () => {
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    fireEvent.click(screen.getByRole('button', { name: 'libraries.checkUpdates' }));
    await waitFor(() => expect(checkLibrarySkillUpdates).toHaveBeenCalledWith(
      { kind: 'native' },
      'lib-1',
    ));
    expect(await screen.findByText('skills.updateStatusLabel.available')).toBeTruthy();
    expect(screen.getByRole('status', {
      name: 'libraries.updateSummary.updateAvailable:{"count":1}',
    })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'skills.actions.updateNamed:{"name":"api-design"}' }));
    expect(await screen.findByText(/libraries.confirmUpdateDescription/)).toBeTruthy();
    expect(prepareLibrarySkillUpdates).toHaveBeenCalledWith(expect.any(String), {
      environment: { kind: 'native' },
      libraryId: 'lib-1',
      skillNames: ['api-design'],
    });
    fireEvent.click(screen.getAllByRole('button', { name: 'libraries.update' }).at(-1)!);

    await waitFor(() => expect(updateLibrarySkills).toHaveBeenCalledWith(expect.any(String)));
  });

  it.each([
    ['succeeded', 'skills.reacquire.done'],
    ['failed', 'skills.reacquire.failed'],
  ] as const)('reports reacquisition as %s after returning to the member list', async (status, resultLabel) => {
    vi.mocked(updateLibrarySkills).mockResolvedValue({
      sources: [], results: [{ skillName: 'api-design', status, sourceResultId: 'source-1',
        contentCommit: status, catalogCommit: status === 'succeeded' ? 'succeeded' : 'notRun', error: null }],
      outcome: status, library: null, membership: { scopes: [], cleanup: [], snapshotError: null },
    });
    vi.mocked(checkLibrarySkillUpdates).mockResolvedValue({ outcome: 'completed', skipped: [], sources: [], skills: [{
      name: 'api-design', source: 'https://example.com/repo', hasUpdate: false, status: 'upToDate',
      capability: { canRunUpdate: true, canCheckForUpdates: true, canCheckAutomatically: true, reason: null },
      reason: null, gitRef: null, sourceUrl: null, skillPath: null, freshness: 'fresh',
    }] });
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'libraries.checkUpdates' }));
    await waitFor(() => expect(checkLibrarySkillUpdates).toHaveBeenCalled());
    fireEvent.click(screen.getByRole('button', { name: 'api-design' }));
    const reacquire = await screen.findByRole('button', { name: 'skills.actions.reacquire' });
    expect(screen.queryByRole('button', { name: 'libraries.update' })).toBeNull();
    fireEvent.click(reacquire);
    expect(await screen.findByRole('heading', { name: 'skills.reacquire.libraryTitle' })).toBeTruthy();
    expect(await screen.findByText('skills.reacquire.libraryDescription')).toBeTruthy();
    await waitFor(() => expect((screen.getByRole('button', { name: 'skills.reacquire.confirm' }) as HTMLButtonElement).disabled).toBe(false));
    expect(updateLibrarySkills).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'skills.reacquire.confirm' }));
    await waitFor(() => expect(updateLibrarySkills).toHaveBeenCalledWith(expect.any(String)));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'skills.reacquire.confirm' })).toBeNull());
    fireEvent.click(screen.getByRole('button', { name: 'common.close' }));
    expect(await screen.findByTestId('library-skill-marker')).toBeTruthy();
    expect(screen.getByText(resultLabel)).toBeTruthy();
    expect(screen.queryByText('skills.updateDone')).toBeNull();
    expect(screen.queryByText('skills.updateFailed')).toBeNull();
  });

  it('adds only relocated member paths to the existing update confirmation', async () => {
    vi.mocked(prepareLibrarySkillUpdates).mockResolvedValue({
      blocked: [], redirectedDownloadHosts: [], skillNames: ['api-design'],
      pathChanges: [{ skillName: 'api-design', change: { previousPath: 'skills/api-design', nextPath: 'tools/api-design' } }],
    });
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'libraries.checkUpdates' }));
    fireEvent.click(await screen.findByRole('button', { name: 'skills.actions.updateNamed:{"name":"api-design"}' }));
    expect(await screen.findByText('skills.updatePlan.pathChange')).toBeTruthy();
    expect(screen.getByText('skills/api-design')).toBeTruthy();
    expect(screen.getByText('tools/api-design')).toBeTruthy();
    expect(screen.getByText(/libraries.confirmUpdateDescription/)).toBeTruthy();
    expect(screen.getAllByRole('button', { name: 'libraries.update' }).at(-1)).toBeTruthy();
  });

  it('shows each download route and initially focuses Cancel in the update dialog', async () => {
    vi.mocked(prepareLibrarySkillUpdates).mockResolvedValue({
      blocked: [], skillNames: ['api-design'], redirectedDownloadHosts: ['cdn.example.com'],
      downloadRedirects: [{ sourceKey: 'first', redirect: { originalHost: 'docs.example.com', actualHost: 'cdn.example.com' } },
        { sourceKey: 'second', redirect: { originalHost: 'other.example.com', actualHost: 'cdn.example.com' } }],
    });
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'libraries.checkUpdates' }));
    const trigger = await screen.findByRole('button', { name: 'skills.actions.updateNamed:{"name":"api-design"}' });
    act(() => trigger.focus());
    fireEvent.click(trigger);
    expect(await screen.findByText('docs.example.com')).toBeTruthy();
    expect(screen.getByText('other.example.com')).toBeTruthy();
    expect(screen.getAllByText('cdn.example.com')).toHaveLength(2);
    expect(screen.queryByText(/libraries.redirectConfirmation/)).toBeNull();
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'common.cancel' }));
    fireEvent.click(screen.getByRole('button', { name: 'common.cancel' }));
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole('button', { name: 'skills.actions.updateNamed:{"name":"api-design"}' })));
  });

  it('gives immediate feedback when a manual library check fails', async () => {
    const notification = vi.spyOn(toast, 'error');
    vi.mocked(checkLibrarySkillUpdates).mockResolvedValueOnce({ skipped: [], sources: [], skills: [{
      name: 'api-design', source: 'owner/repo', hasUpdate: false, status: 'cannotCheck',
      capability: { canRunUpdate: true, canCheckForUpdates: true, canCheckAutomatically: true, reason: null },
      reason: 'upstreamUnavailable', gitRef: null, sourceUrl: null, skillPath: null, freshness: 'unavailable',
    }], outcome: 'notCompleted' });
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'libraries.checkUpdates' }));
    await waitFor(() => expect(notification).toHaveBeenCalledWith(i18n.t('skills.checkUpdatesFailed')));
    notification.mockRestore();
  });

  it('captures the current Library target and existing members when opening add flow', () => {
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'libraries.addSkill' }));

    expect(screen.getByRole('dialog', { name: 'library-add-dialog' })).toBeTruthy();
    expect(addDialog.props?.target).toEqual({
      environment: { kind: 'native' },
      environmentName: 'Windows',
      libraryId: 'lib-1',
      libraryName: 'Backend',
    });
    expect([...(addDialog.props?.existingSkillNames as Set<string>)]).toEqual(['api-design']);
    expect(addDialog.props?.execute).toBe(execute);
  });

  it('previews retirement and submits it from the existing confirmation once', async () => {
    const view = render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    fireEvent.click(screen.getByRole('button', {
      name: 'libraries.removeSkill:{"name":"api-design"}',
    }));
    expect(execute).toHaveBeenCalledWith({
      kind: 'prepareRetire', libraryId: 'lib-1', skillName: 'api-design',
    });
    workspaceView.pendingRetire = {
      libraryId: 'lib-1',
      skillName: 'api-design',
      preview: {
        skillName: 'api-design',
        token: 'retire-1',
        membership: {
          environment: { kind: 'native' },
          libraryId: 'lib-1',
          scopes: [{ environment: { kind: 'native' }, scope: { scope: 'global' } }],
          impacts: [{
            context: { environment: { kind: 'native' }, scope: { scope: 'global' } },
            skills: [{ skillName: 'api-design', kind: 'fallback' }],
          }],
          inventoryComplete: true,
          inventoryToken: 'inventory-1',
          token: 'membership-1',
        },
      },
    };
    view.rerender(<MemoryRouter><LibraryPage /></MemoryRouter>);
    expect(await screen.findByText('libraries.membership.affectedScopes:{"count":1}')).toBeTruthy();
    expect(screen.getByText('libraries.membership.impact.fallback:{"count":1}')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'common.delete' }));

    await waitFor(() => expect(execute).toHaveBeenCalledWith({ kind: 'confirmRetire' }));
  });

  it('refreshes a stale retirement preview in the same confirmation dialog', async () => {
    const view = render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    fireEvent.click(screen.getByRole('button', {
      name: 'libraries.removeSkill:{"name":"api-design"}',
    }));
    workspaceView.pendingRetire = {
      libraryId: 'lib-1',
      skillName: 'api-design',
      preview: {
        skillName: 'api-design',
        token: 'retire-1',
        membership: {
          environment: { kind: 'native' },
          libraryId: 'lib-1',
          scopes: [],
          impacts: [],
          inventoryComplete: true,
          inventoryToken: 'inventory-1',
          token: 'membership-1',
        },
      },
    };
    view.rerender(<MemoryRouter><LibraryPage /></MemoryRouter>);
    execute.mockClear();
    execute
      .mockResolvedValueOnce({
        status: 'failed',
        failureSource: 'command',
        error: { kind: 'staleContext' },
        snapshot: {},
      })
      .mockResolvedValueOnce({ status: 'succeeded', snapshot: {} });

    fireEvent.click(screen.getByRole('button', { name: 'common.delete' }));

    await waitFor(() => expect(execute).toHaveBeenNthCalledWith(1, { kind: 'confirmRetire' }));
    expect(execute).toHaveBeenNthCalledWith(2, {
      kind: 'prepareRetire', libraryId: 'lib-1', skillName: 'api-design',
    });
    expect(screen.getByRole('dialog')).toBeTruthy();
  });

  it('retries unfinished propagation with one Library-level command', async () => {
    membershipView.outcome = {
      scopes: [{
        context: { environment: { kind: 'native' }, scope: { scope: 'global' } },
        state: 'pending',
        error: null,
      }],
      cleanup: [],
      snapshotError: null,
    };
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    fireEvent.click(screen.getByRole('button', { name: 'libraries.membership.retry' }));

    await waitFor(() => expect(execute).toHaveBeenCalledWith({
      kind: 'resumeMembership', libraryId: 'lib-1',
    }));
  });

  it.each([
    { scopes: [], cleanup: [], snapshotError: null },
    { scopes: [{ context: { environment: { kind: 'native' as const }, scope: { scope: 'global' as const } }, state: 'synced' as const, error: null }], cleanup: [], snapshotError: null },
  ])('does not reserve list space for an empty or successful outcome: %j', (outcome) => {
    membershipView.outcome = outcome;
    const { container } = render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    const list = container.querySelector('[data-slot="scroll-area-viewport"] > div > div');

    expect(list).not.toBeNull();
    expect(list?.children).toHaveLength(1);
    expect(screen.queryByRole('button', { name: 'libraries.membership.retry' })).toBeNull();
  });

  it('hides another Library outcome and restores the correct retry target when returning', async () => {
    membershipView.outcome = { scopes: [], cleanup: [], snapshotError: { kind: 'staleTarget' } };
    const view = render(<MemoryRouter><LibraryPage /></MemoryRouter>);
    expect(screen.getByText('libraries.membership.snapshotError')).toBeTruthy();
    workspaceView.selectedLibraryId = 'lib-2';
    workspaceView.detail = { ...workspaceView.detail!, id: 'lib-2', name: 'Second' };
    view.rerender(<MemoryRouter><LibraryPage /></MemoryRouter>);

    expect(screen.queryByText('libraries.membership.snapshotError')).toBeNull();
    expect(screen.queryByRole('button', { name: 'libraries.membership.retry' })).toBeNull();

    workspaceView.selectedLibraryId = 'lib-1';
    workspaceView.detail = { ...workspaceView.detail!, id: 'lib-1', name: 'Backend' };
    view.rerender(<MemoryRouter><LibraryPage /></MemoryRouter>);
    fireEvent.click(screen.getByRole('button', { name: 'libraries.membership.retry' }));
    await waitFor(() => expect(execute).toHaveBeenCalledWith({ kind: 'resumeMembership', libraryId: 'lib-1' }));
  });

  it('restores unfinished membership from the current Library when opening without a local outcome', async () => {
    workspaceView.detail!.usages = [{
      context: { environment: { kind: 'native' }, scope: { scope: 'global' } },
      project: null,
      state: 'pendingAdjustment',
    }];
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    expect(screen.getByText('libraries.membership.scopeResult.pending:{"count":1}')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'libraries.membership.retry' }));
    await waitFor(() => expect(execute).toHaveBeenCalledWith({ kind: 'resumeMembership', libraryId: 'lib-1' }));
  });

  it('keeps known Libraries visible while reporting an incomplete application inventory', () => {
    workspaceView.catalog = {
      ...workspaceView.catalog!,
      usageInventoryComplete: false,
      usageInventoryProblemCount: 2,
    };

    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    expect(screen.getByText('libraries.usage.inventoryIncomplete:{"count":2}')).toBeTruthy();
    expect(screen.getAllByText('Backend')).toHaveLength(2);
  });

  it('shows the concrete reason when the Library catalog cannot be loaded', () => {
    workspaceView.catalog = null;
    workspaceView.detail = null;
    workspaceView.catalogError = {
      kind: 'configurationCorrupted',
      data: {
        message: 'Skill Library catalog does not match the current data format: missing field `retiredSkills`',
      },
    };

    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    expect(screen.getByText(workspaceView.catalogError.data.message)).toBeTruthy();
  });

  it('selects the Library requested by a Skills-page application link', async () => {
    execute.mockResolvedValueOnce({ status: 'succeeded', snapshot: { selectedLibraryId: 'lib-2' } });
    render(<MemoryRouter initialEntries={['/libraries?library=lib-2']}><LibraryPage /></MemoryRouter>);
    await waitFor(() => expect(execute).toHaveBeenCalledExactlyOnceWith({
      kind: 'load', preferredLibraryId: 'lib-2',
    }));
  });

  it('shows up-to-date feedback only for the checked library', async () => {
    vi.mocked(checkLibrarySkillUpdates).mockResolvedValue({ skipped: [],
      outcome: 'completed',
      sources: [{ sourceKey: "source-1", source: "https://example.com/repo", requestedRef: null, resolvedRef: null, refRevision: null, checkedAtEpochMs: Date.now(), expiresAtEpochMs: Date.now() + 60_000, freshness: "fresh", lastAttempt: null }],
      skills: [{
        name: 'api-design', sourceKey: 'source-1',
        source: 'https://example.com/repo',
        hasUpdate: false,
        status: 'upToDate',
        capability: { canRunUpdate: true, canCheckForUpdates: true, canCheckAutomatically: true, reason: null },
        reason: null,
        gitRef: null,
        sourceUrl: 'https://example.com/repo',
        skillPath: 'skills/api-design',
        freshness: 'fresh',
      }],
    });

    const page = () => <MemoryRouter><LibraryPage /></MemoryRouter>;
    workspaceView.catalog!.libraries.push({ id: 'lib-2', name: 'Other', skillCount: 1 });
    const view = render(page());
    fireEvent.click(screen.getByRole('button', { name: 'libraries.checkUpdates' }));

    // 全是最新时，摘要文字之外还需要一个就地的完成反馈，否则点击几乎没有可见变化。
    expect(await screen.findByText('skills.checkUpToDate')).toBeTruthy();

    workspaceView.selectedLibraryId = 'lib-2';
    workspaceView.detail = { ...workspaceView.detail!, id: 'lib-2', name: 'Other' };
    view.rerender(page());
    expect(screen.queryByText('skills.checkUpToDate')).toBeNull();
    expect(screen.getByRole('button', { name: 'libraries.checkUpdates' })).toBeTruthy();
  });

  it('switches the list to compact navigation once a Skill is selected', async () => {
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    const removeName = 'libraries.removeSkill:{"name":"api-design"}';

    // 未选中时是完整卡片：有标识列，也有行内移除按钮。
    expect(screen.getByTestId('library-skill-marker')).toBeTruthy();
    expect(screen.getAllByRole('button', { name: removeName })).toHaveLength(1);
    const sidebar = screen.getByRole('navigation', { name: 'libraries.navigation' });
    expect(screen.queryByRole('button', { name: 'common.close' })).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: 'api-design' }));

    // 选中后列表退居为导航，卡片和它的行内操作一起消失。
    await waitFor(() => expect(screen.queryByTestId('library-skill-marker')).toBeNull());
    // 详情面板接管，移除动作仍然只有一处——没有在列表和详情之间重复。
    expect(screen.getByRole('button', { name: 'common.close' })).toBeTruthy();
    expect(screen.getAllByRole('button', { name: removeName })).toHaveLength(1);
    expect(screen.getByRole('navigation', { name: 'libraries.navigation' })).toBe(sidebar);
    expect(screen.getByRole('separator', { name: 'skills.resizePanels' })).toBeTruthy();
  });

  it('loads the selected Skill content from the Library storage', async () => {
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    fireEvent.click(screen.getByRole('button', { name: 'api-design' }));

    await waitFor(() => expect(readLibrarySkillContent).toHaveBeenCalledWith(
      { kind: 'native' },
      'lib-1',
      'api-design',
    ));
    expect(await screen.findByText('API design')).toBeTruthy();
  });

  it('keeps the narrow split layout through a library switch and places navigation in the library header', async () => {
    const originalWidth = window.innerWidth;
    Object.defineProperty(window, 'innerWidth', { value: 720, configurable: true });
    workspaceView.catalog!.libraries.push({ id: 'lib-2', name: 'Documentation', skillCount: 0 });
    try {
      const view = render(<MemoryRouter><LibraryPage /></MemoryRouter>);
      fireEvent.click(screen.getByRole('button', { name: 'api-design' }));
      await screen.findByText('API design');
      const toggle = screen.getByRole('button', { name: 'libraries.navigation' });
      expect.soft(toggle.closest('.library-workspace-header')).not.toBeNull();
      fireEvent.click(toggle);
      fireEvent.click(screen.getByRole('button', { name: /^Documentation/ }));
      expect(execute).toHaveBeenCalledWith({ kind: 'select', libraryId: 'lib-2' });
      workspaceView.selectedLibraryId = 'lib-2';
      workspaceView.detail = null;
      workspaceView.detailPhase = 'loading';
      view.rerender(<MemoryRouter><LibraryPage /></MemoryRouter>);
      expect(screen.getByRole('separator', { name: 'skills.resizePanels' })).toBeTruthy();
      expect(screen.queryByRole('navigation', { name: 'libraries.navigation' })).toBeNull();
      expect(screen.queryByText('API design')).toBeNull();
      expect(screen.getByRole('button', { name: 'libraries.navigation' }).getAttribute('aria-expanded')).toBe('false');
      workspaceView.detail = { id: 'lib-2', name: 'Documentation', skills: [], usages: [] };
      workspaceView.detailPhase = 'ready';
      view.rerender(<MemoryRouter><LibraryPage /></MemoryRouter>);
      expect(screen.getByText('skills.noSelection')).toBeTruthy();
      fireEvent.click(screen.getByRole('button', { name: 'common.close' }));
      expect(screen.queryByRole('separator', { name: 'skills.resizePanels' })).toBeNull();
      expect(screen.getByRole('separator', { name: 'skills.resizeSidebar' })).toBeTruthy();
    } finally {
      Object.defineProperty(window, 'innerWidth', { value: originalWidth, configurable: true });
    }
  });

  it('keeps the Library member count stable while search reports its own result count', () => {
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    expect(screen.getByText('libraries.skillCount:{"count":1}')).toBeTruthy();
    expect(screen.getByRole('heading', { name: 'Backend' })).toBeTruthy();

    fireEvent.change(screen.getByRole('searchbox', { name: 'libraries.searchSkills' }), {
      target: { value: 'missing' },
    });

    expect(screen.getByText('libraries.skillCount:{"count":1}')).toBeTruthy();
    expect(screen.getByText('libraries.searchResultCount:{"visible":0,"total":1}')).toBeTruthy();
  });

  it('opens deletion for the clicked Library instead of the selected Library', () => {
    workspaceView.catalog = {
      environment: { kind: 'native' },
      libraries: [
        { id: 'lib-a', name: 'Selected', skillCount: 1 },
        { id: 'lib-b', name: 'Clicked', skillCount: 4 },
      ],
      revision: 'catalog-delete-target',
      usageProjection: [],
      usageInventoryComplete: true,
      usageInventoryProblemCount: 0,
    };
    workspaceView.selectedLibraryId = 'lib-a';
    workspaceView.detail = { id: 'lib-a', name: 'Selected', skills: [], usages: [] };
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    fireEvent.click(screen.getByRole('button', {
      name: 'libraries.deleteNamed:{"name":"Clicked"}',
    }));

    expect(screen.getByText('libraries.deleteLibraryTitle:{"name":"Clicked"}')).toBeTruthy();
    expect(screen.getByText('libraries.deleteLibraryDescriptionWithCount:{"count":4}')).toBeTruthy();
  });

  it('does not open deletion for a Library with an applied or pending usage', () => {
    workspaceView.catalog = {
      environment: { kind: 'native' },
      libraries: [
        { id: 'lib-a', name: 'Selected', skillCount: 1 },
        { id: 'lib-b', name: 'Locked', skillCount: 4 },
      ],
      revision: 'catalog-locked-delete',
      usageProjection: [{ libraryId: 'lib-b', confirmedCount: 1, pendingCount: 0 }],
      usageInventoryComplete: true,
      usageInventoryProblemCount: 0,
    };
    workspaceView.selectedLibraryId = 'lib-a';
    workspaceView.detail = { id: 'lib-a', name: 'Selected', skills: [], usages: [] };
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    fireEvent.click(screen.getByRole('button', {
      name: 'libraries.deleteNamed:{"name":"Locked"}',
    }));

    expect(screen.queryByText('libraries.deleteLibraryTitle:{"name":"Locked"}')).toBeNull();
  });

  it('replaces an invalid deep link with the committed fallback selection', async () => {
    execute.mockResolvedValueOnce({
      status: 'succeeded',
      snapshot: {
        ...workspaceView,
        phase: 'ready',
        catalogError: null,
        add: null,
        lastAddResults: [],
        version: 2,
      },
    });
    render(
      <MemoryRouter initialEntries={['/libraries?library=missing']}>
        <LibraryPage />
        <LocationProbe />
      </MemoryRouter>,
    );

    await waitFor(() => expect(screen.getByTestId('location-search').textContent)
      .toBe('?library=lib-1'));
  });

  it('keeps the catalog visible and retries only the selected detail after deletion', () => {
    workspaceView.detail = null as never;
    workspaceView.detailPhase = 'error';
    workspaceView.detailError = { kind: 'staleTarget' } as never;
    render(<MemoryRouter><LibraryPage /></MemoryRouter>);

    expect(screen.getByText('libraries.detailLoadError')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'common.retry' }));

    expect(execute).toHaveBeenCalledWith({ kind: 'select', libraryId: 'lib-1' });
  });

});
