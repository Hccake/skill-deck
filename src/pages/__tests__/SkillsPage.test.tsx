/* @vitest-environment jsdom */

import '@/test-utils';
import { MemoryRouter, Route, Routes, useSearchParams } from 'react-router-dom';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render as testingLibraryRender, waitFor } from '@testing-library/react';
import { TooltipProvider } from '@/components/ui/tooltip';

const render = (ui: React.ReactNode) => testingLibraryRender(ui, { wrapper: TooltipProvider });
import { useEffect } from 'react';
import { SkillsPage } from '../SkillsPage';
import type { SkillLocationRef, InstalledLibraryVersion, InstalledSkill, ProjectInfo } from '@/bindings';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string) => key,
  }),
}));

const mocks = vi.hoisted(() => ({
  workspaceContextState: {
    selectedContext: {
      environment: { kind: 'native' },
      scope: { scope: 'global' },
    } as SkillLocationRef,
  },
  projectState: {
    projectsByEnvironment: {} as Record<string, ProjectInfo[]>,
    refresh: vi.fn().mockResolvedValue(undefined),
  },
  environmentState: {
    environments: [
      { environment: { kind: 'native' as const }, displayName: 'Native', status: 'available' as const },
      { environment: { kind: 'wsl' as const, distro_name: 'Ubuntu' }, displayName: 'Ubuntu', status: 'available' as const },
    ],
    connect: vi.fn().mockResolvedValue(undefined),
  },
  tauriApi: {
    listSkills: vi.fn(),
  },
  skillsDataState: {
    snapshots: {} as Record<string, {
      skills: InstalledSkill[];
      agents: Array<{ id: string; name: string }>;
      pathExists: boolean;
      loading: boolean;
      error: string | null;
      requestId: number;
    }>,
    forceUpdateScopes: new Set<string>(),
    forceCheckUpdates: vi.fn(),
  },
  skillDetailState: {
    detailOpen: false,
    selectedContext: null as SkillLocationRef | null,
    selectedSkillRef: null as null | { name: string; scope: 'global' | 'project'; projectPath?: string | null },
    skillContent: null as string | null,
    loadingContent: false,
    deselectSkill: vi.fn(),
    closeDetail: vi.fn(),
    reloadContent: vi.fn(),
  },
  skillDialogState: {
    openDelete: vi.fn(),
    openManageAgents: vi.fn(),
    closeManageAgents: vi.fn(),
    saveAgentChanges: vi.fn(),
    manageAgentsSkill: null,
    copySkill: null as InstalledSkill | null,
    copyContext: null as SkillLocationRef | null,
    openCopyToProject: vi.fn(),
    closeCopyToProject: vi.fn(),
    executeCopy: vi.fn(),
  },
  resizable: {
    groups: [] as Array<Record<string, unknown>>,
    panels: [] as Array<Record<string, unknown>>,
    lifecycle: [] as string[],
    setLayout: vi.fn(),
    getLayout: vi.fn(() => ({})),
  },
  skillsPanelLifecycle: [] as string[],
  updateWorkflowState: {
    phase: 'closed', context: null as SkillLocationRef | null, skillNames: [] as string[],
    open: vi.fn().mockResolvedValue(true), close: vi.fn(),
  },
}));

const nativeGlobal: SkillLocationRef = {
  environment: { kind: 'native' },
  scope: { scope: 'global' },
};

function snapshot(skills: InstalledSkill[] = []) {
  return {
    skills,
    agents: [],
    pathExists: true,
    loading: false,
    error: null,
    requestId: 1,
  };
}

function makeSkill(name: string, overrides: Partial<InstalledSkill> = {}): InstalledSkill {
  return {
    name,
    description: `${name} description`,
    path: `/skills/${name}`,
    canonicalPath: `/canonical/${name}`,
    scope: 'global',
    agents: [],
    associatedAgents: [],
    hasUpdate: false,
    ...overrides,
  };
}

vi.mock('@/stores/workspace-context', () => ({
  useWorkspaceContextStore: (selector: (state: typeof mocks.workspaceContextState) => unknown) =>
    selector(mocks.workspaceContextState),
}));

vi.mock('@/hooks/useProjectWorkspace', () => ({
  useProjectWorkspace: (environment: { kind: string; distro_name?: string }) => {
    const key = environment.kind === 'native' ? 'native' : `wsl:${environment.distro_name?.toLowerCase()}`;
    return {
      projects: mocks.projectState.projectsByEnvironment[key] ?? [],
      hasCompleteSnapshot: true,
      error: null,
      status: 'available',
      refresh: mocks.projectState.refresh,
      add: vi.fn(),
      remove: vi.fn(),
      setCrossStorageWarning: vi.fn(),
    };
  },
  useProjectCatalog: () => mocks.projectState.projectsByEnvironment,
}));

vi.mock('@/stores/projects', () => ({
  projectWorkspace: {
    execute: vi.fn().mockResolvedValue({ status: 'succeeded' }),
    getSnapshot: (environment: { kind: string; distro_name?: string }) => {
      const key = environment.kind === 'native' ? 'native' : `wsl:${environment.distro_name?.toLowerCase()}`;
      return { projects: mocks.projectState.projectsByEnvironment[key] ?? [] };
    },
  },
}));

vi.mock('@/stores/environment', () => ({
  useEnvironmentStore: Object.assign(
    (selector: (state: typeof mocks.environmentState) => unknown) => selector(mocks.environmentState),
    { getState: () => mocks.environmentState },
  ),
}));

vi.mock('@/hooks/useTauriApi', () => ({
  listSkills: mocks.tauriApi.listSkills,
}));

vi.mock('@/stores/skills-data', () => ({
  useSkillsDataStore: (selector: (state: typeof mocks.skillsDataState) => unknown) => selector(mocks.skillsDataState),
}));

vi.mock('@/stores/skill-detail', () => ({
  useSkillDetailStore: (selector: (state: typeof mocks.skillDetailState) => unknown) => selector({
    ...mocks.skillDetailState,
    detailOpen: mocks.skillDetailState.detailOpen || Boolean(mocks.skillDetailState.selectedSkillRef),
  }),
}));

vi.mock('@/stores/skill-dialog', () => ({
  useSkillDialogStore: (selector: (state: typeof mocks.skillDialogState) => unknown) => selector(mocks.skillDialogState),
}));

vi.mock('@/workflows/skill-update', () => ({
  useSkillUpdateWorkflow: (selector: (state: typeof mocks.updateWorkflowState) => unknown) => selector(mocks.updateWorkflowState),
}));

vi.mock('@/components/skills', () => ({
  ContextSidebar: () => <div>context-sidebar</div>,
  SkillsPanel: ({ compact }: { compact?: boolean }) => {
    useEffect(() => {
      mocks.skillsPanelLifecycle.push('mount');
      return () => {
        mocks.skillsPanelLifecycle.push('unmount');
      };
    }, []);
    return <div data-compact={compact ? 'true' : 'false'}>skills-panel</div>;
  },
  SkillDetailPanel: ({
    skill,
    updateStatus,
    isCheckingUpdates,
    onCheckUpdates,
    onUpdate,
    onReacquire,
    onManageAgents,
    onOpenLibraryVersion,
  }: {
    skill: InstalledSkill;
    updateStatus?: string;
    isCheckingUpdates?: boolean;
    onCheckUpdates?: () => void;
    onUpdate?: (name: string, scope: 'global' | 'project') => void;
    onReacquire?: (name: string, scope: 'global' | 'project') => void;
    onManageAgents?: (skill: InstalledSkill) => void;
    onOpenLibraryVersion?: (version: InstalledLibraryVersion) => void;
  }) => (
    <div>
      <button
        type="button"
        data-skill-name={skill.name}
        data-update-status={updateStatus ?? 'idle'}
        data-checking-updates={isCheckingUpdates ? 'true' : 'false'}
        onClick={onCheckUpdates}
      >
        skill-detail-panel
      </button>
      <button type="button" onClick={() => onUpdate?.(skill.name, skill.scope)}>
        detail-update
      </button>
      <button type="button" onClick={() => onReacquire?.(skill.name, skill.scope)}>detail-reacquire</button>
      <button type="button" onClick={() => onManageAgents?.(skill)}>
        detail-manage-agents
      </button>
      {skill.libraryVersions?.map((version) => (
        <button key={version.libraryId} type="button" onClick={() => onOpenLibraryVersion?.(version)}>
          {version.libraryName} · {version.skillName}
        </button>
      ))}
    </div>
  ),
}));

vi.mock('@/components/skills/UpdatePlanDialogContainer', () => ({
  UpdatePlanDialogContainer: () => (
    <div
      data-testid="page-update-dialog"
      data-open={mocks.updateWorkflowState.phase !== 'closed' ? 'true' : 'false'}
    />
  ),
}));

vi.mock('@/components/ui/resizable', () => ({
  ResizablePanelGroup: ({ children, ...props }: React.PropsWithChildren<Record<string, unknown>>) => {
    const navigationGroup = String(props.id).endsWith('-navigation-layout');
    if (!navigationGroup) mocks.resizable.groups.push(props);
    const groupRef = props.groupRef as { current?: { setLayout: (layout: Record<string, number>) => Record<string, number>; getLayout: () => Record<string, number> } } | undefined;
    if (groupRef) {
      groupRef.current = {
        setLayout: navigationGroup ? (layout: Record<string, number>) => layout : mocks.resizable.setLayout,
        getLayout: navigationGroup ? () => ({ navigation: 20, content: 80 }) : mocks.resizable.getLayout,
      };
    }
    useEffect(() => {
      if (navigationGroup) return;
      const id = String(props.id ?? 'group');
      mocks.resizable.lifecycle.push(`mount:${id}`);
      return () => {
        mocks.resizable.lifecycle.push(`unmount:${id}`);
      };
    }, [props.id, navigationGroup]);
    return <div>{children}</div>;
  },
  ResizablePanel: ({ children, ...props }: React.PropsWithChildren<Record<string, unknown>>) => {
    mocks.resizable.panels.push(props);
    return <div id={String(props.id)}>{children}</div>;
  },
  ResizableHandle: () => <div>handle</div>,
}));

describe('SkillsPage', () => {
  beforeEach(() => {
    mocks.workspaceContextState.selectedContext = nativeGlobal;
    mocks.projectState.projectsByEnvironment = {};
    mocks.projectState.refresh.mockReset();
    mocks.projectState.refresh.mockResolvedValue(undefined);
    mocks.environmentState.connect.mockReset();
    mocks.environmentState.connect.mockResolvedValue(undefined);
    mocks.tauriApi.listSkills.mockReset();
    mocks.tauriApi.listSkills.mockResolvedValue({ skills: [], agents: [], pathExists: true });
    mocks.skillsDataState.snapshots = { 'native/global': snapshot() };
    mocks.skillsDataState.forceUpdateScopes = new Set();
    mocks.skillsDataState.forceCheckUpdates.mockReset();
    mocks.updateWorkflowState.phase = 'closed';
    mocks.updateWorkflowState.context = null;
    mocks.updateWorkflowState.skillNames = [];
    mocks.updateWorkflowState.open.mockReset();
    mocks.updateWorkflowState.open.mockResolvedValue(true);
    mocks.updateWorkflowState.close.mockReset();
    mocks.skillDetailState.selectedSkillRef = null;
    mocks.skillDetailState.selectedContext = nativeGlobal;
    mocks.skillDetailState.detailOpen = false;
    mocks.skillDetailState.closeDetail.mockReset();
    mocks.skillDetailState.skillContent = null;
    mocks.skillDetailState.loadingContent = false;
    mocks.skillDetailState.deselectSkill.mockReset();
    mocks.skillDetailState.reloadContent.mockReset();
    mocks.skillDialogState.openDelete.mockReset();
    mocks.skillDialogState.openManageAgents.mockReset();
    mocks.skillDialogState.copySkill = null;
    mocks.skillDialogState.copyContext = null;
    mocks.resizable.groups.length = 0;
    mocks.resizable.panels.length = 0;
    mocks.resizable.lifecycle.length = 0;
    mocks.resizable.setLayout.mockReset();
    mocks.resizable.setLayout.mockImplementation((layout: Record<string, number>) => layout);
    mocks.resizable.getLayout.mockReset();
    mocks.resizable.getLayout.mockReturnValue({});
    mocks.skillsPanelLifecycle.length = 0;
  });

  it('opens the referenced member through the registered Libraries route', async () => {
    mocks.skillDetailState.selectedSkillRef = { name: 'toolkit', scope: 'global' };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('toolkit', {
      libraryVersions: [{ libraryId: 'lib-1', libraryName: 'QA Library', skillName: 'toolkit' }],
    })]);
    function LibraryDestination() {
      const [params] = useSearchParams();
      return <h1>{params.get('library')} · {params.get('skill')}</h1>;
    }
    const view = render(
      <MemoryRouter initialEntries={['/']}>
        <Routes>
          <Route path="/" element={<SkillsPage />} />
          <Route path="/libraries" element={<LibraryDestination />} />
        </Routes>
      </MemoryRouter>,
    );

    fireEvent.click(view.getByRole('button', { name: 'QA Library · toolkit' }));

    expect(await view.findByRole('heading', { name: 'lib-1 · toolkit' })).toBeTruthy();
  });

  it('keeps the project scope identifiable while its project metadata is loading', () => {
    const originalWidth = window.innerWidth;
    Object.defineProperty(window, 'innerWidth', { value: 720, configurable: true });
    try {
      mocks.workspaceContextState.selectedContext = {
        environment: { kind: 'native' }, scope: { scope: 'project', project_id: 'loading-project' },
      };
      mocks.skillDetailState.selectedSkillRef = { name: 'toolkit', scope: 'global' };
      mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('toolkit')]);
      const view = render(<MemoryRouter><SkillsPage /></MemoryRouter>);
      expect(view.getByText('context.projects')).toBeTruthy();
    } finally {
      Object.defineProperty(window, 'innerWidth', { value: originalWidth, configurable: true });
    }
  });

  it('updates the panel layout without remounting the group when entering split view', () => {
    const { rerender } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);

    expect(mocks.resizable.lifecycle).toEqual(['mount:skills-page-layout']);
    expect(mocks.skillsPanelLifecycle).toEqual(['mount']);

    mocks.resizable.getLayout.mockReturnValue({
      'skills-list-panel': 22,
      'skill-detail-panel': 78,
    });

    mocks.skillDetailState.selectedSkillRef = {
      name: 'test-skill',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('test-skill')]);

    rerender(<MemoryRouter><SkillsPage /></MemoryRouter>);

    expect(mocks.resizable.lifecycle).toEqual(['mount:skills-page-layout']);
    expect(mocks.skillsPanelLifecycle).toEqual(['mount']);
    const layout = mocks.resizable.setLayout.mock.calls.at(-1)![0];
    expect(layout['skills-list-panel']).toBeCloseTo(30);
    expect(mocks.resizable.panels).toContainEqual(expect.objectContaining({ id: 'skills-list-panel', minSize: 240 }));
    expect(mocks.resizable.panels).toContainEqual(expect.objectContaining({ id: 'skill-detail-panel', minSize: 360 }));
  });

  it('keeps a blank detail pane and list-side scope controls after a scope switch clears the selection', () => {
    const originalWidth = window.innerWidth;
    Object.defineProperty(window, 'innerWidth', { value: 720, configurable: true });
    try {
      mocks.skillDetailState.detailOpen = true;
      mocks.skillDetailState.selectedSkillRef = { name: 'toolkit', scope: 'global' };
      mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('toolkit')]);
      const view = render(<MemoryRouter><SkillsPage /></MemoryRouter>);
      const navigation = view.getByRole('button', { name: 'context.navigation' });
      expect(navigation.closest('#skills-list-panel')).not.toBeNull();
      mocks.workspaceContextState.selectedContext = {
        environment: { kind: 'native' }, scope: { scope: 'project', project_id: 'project-2' },
      };
      mocks.skillDetailState.selectedSkillRef = null;
      view.rerender(<MemoryRouter><SkillsPage /></MemoryRouter>);
      expect(view.getByText('skills.noSelection')).toBeTruthy();
      expect(view.getByText('skills-panel').getAttribute('data-compact')).toBe('true');
      expect(view.queryByRole('navigation', { name: 'context.navigation' })).toBeNull();
      expect(view.getByRole('button', { name: 'context.navigation' })).toBeTruthy();
    } finally {
      Object.defineProperty(window, 'innerWidth', { value: originalWidth, configurable: true });
    }
  });

  it('applies the desired width when the new panel finishes registering', () => {
    const { rerender } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);

    mocks.resizable.getLayout
      .mockReturnValueOnce({ 'skills-list-panel': 100 })
      .mockReturnValueOnce({
        'skills-list-panel': 22,
        'skill-detail-panel': 78,
      });

    mocks.skillDetailState.selectedSkillRef = {
      name: 'test-skill',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('test-skill')]);

    rerender(<MemoryRouter><SkillsPage /></MemoryRouter>);

    expect(mocks.resizable.setLayout).not.toHaveBeenCalled();

    act(() => {
      const onLayoutChange = mocks.resizable.groups.at(-1)!.onLayoutChange as () => void;
      onLayoutChange();
    });
    const layout = mocks.resizable.setLayout.mock.calls.at(-1)![0];
    expect(layout['skills-list-panel']).toBeCloseTo(30);
  });

  it('reapplies an automatically clamped layout after the panel size settles', () => {
    mocks.resizable.getLayout.mockReturnValue({ 'skills-list-panel': 40, 'skill-detail-panel': 60 });
    mocks.resizable.setLayout.mockReturnValueOnce({ 'skills-list-panel': 40, 'skill-detail-panel': 60 });
    mocks.skillDetailState.selectedSkillRef = { name: 'toolkit', scope: 'global' };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('toolkit')]);
    render(<MemoryRouter><SkillsPage /></MemoryRouter>);
    expect(mocks.resizable.setLayout).toHaveBeenCalledTimes(1);

    const panel = mocks.resizable.panels.filter(panel => panel.id === 'skills-list-panel').at(-1)!;
    act(() => (panel.onResize as () => void)());
    expect(mocks.resizable.setLayout).toHaveBeenCalledTimes(2);
    expect(mocks.resizable.setLayout.mock.calls.at(-1)![0]['skills-list-panel']).toBeCloseTo(30);
    act(() => (panel.onResize as () => void)());
    expect(mocks.resizable.setLayout).toHaveBeenCalledTimes(2);
  });

  it('passes identity-keyed update status to the detail panel', () => {
    mocks.skillDetailState.selectedSkillRef = {
      name: 'toolkit',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('toolkit')]);
    mocks.updateWorkflowState.phase = 'executing';
    mocks.updateWorkflowState.context = nativeGlobal;
    mocks.updateWorkflowState.skillNames = ['toolkit'];

    const { getByText } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);

    expect(getByText('skill-detail-panel').getAttribute('data-update-status')).toBe('updating');
  });

  it('wires detail check-updates to the selected skill scope', () => {
    mocks.skillDetailState.selectedSkillRef = {
      name: 'toolkit',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('toolkit')]);
    mocks.skillsDataState.forceUpdateScopes = new Set(['native/global']);

    const { getByText } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);
    const detailButton = getByText('skill-detail-panel');

    expect(detailButton.getAttribute('data-checking-updates')).toBe('true');

    fireEvent.click(detailButton);

    expect(mocks.skillsDataState.forceCheckUpdates).toHaveBeenCalledWith(nativeGlobal, {
      kind: 'skills', skills: [{ context: nativeGlobal, skillName: 'toolkit' }],
    });
  });

  it('routes detail updates through the shared preview dialog owner', () => {
    mocks.skillDetailState.selectedSkillRef = {
      name: 'toolkit',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([
      makeSkill('toolkit', { hasUpdate: true }),
    ]);
    mocks.updateWorkflowState.phase = 'ready';
    mocks.updateWorkflowState.context = nativeGlobal;
    mocks.updateWorkflowState.skillNames = ['toolkit'];

    const { getByText, getByTestId } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);
    fireEvent.click(getByText('detail-update'));

    expect(mocks.updateWorkflowState.open).toHaveBeenCalledWith(
      nativeGlobal,
      ['toolkit'],
      false,
    );
    expect(getByTestId('page-update-dialog').getAttribute('data-open')).toBe('true');
  });

  it('routes detail reacquisition with its own intent and the selected context', () => {
    mocks.skillDetailState.selectedSkillRef = { name: 'toolkit', scope: 'global' };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('toolkit', { hasUpdate: false, canRunUpdate: true })]);
    const { getByText } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);
    fireEvent.click(getByText('detail-reacquire'));
    expect(mocks.updateWorkflowState.open).toHaveBeenCalledWith(nativeGlobal, ['toolkit'], false, 'reacquire');
  });

  it('opens detail Agent management with the selected operation context', () => {
    mocks.skillDetailState.selectedSkillRef = {
      name: 'toolkit',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([makeSkill('toolkit')]);

    const { getByText } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);
    fireEvent.click(getByText('detail-manage-agents'));

    expect(mocks.skillDialogState.openManageAgents).toHaveBeenCalledWith(
      expect.objectContaining({ name: 'toolkit', scope: 'global' }),
      nativeGlobal,
    );
  });

  it('返回 Skills 页时保留分栏，但不把上一个环境的正文交给同名 Skill', () => {
    mocks.skillDetailState.selectedSkillRef = { name: 'toolkit', scope: 'global' };
    mocks.skillDetailState.skillContent = '本机正文';
    mocks.skillsDataState.snapshots = {
      'native/global': snapshot([makeSkill('toolkit')]),
      'wsl:ubuntu/global': snapshot([makeSkill('toolkit')]),
    };
    const original = render(<MemoryRouter><SkillsPage /></MemoryRouter>);
    expect(original.getByText('skill-detail-panel')).toBeTruthy();
    original.unmount();
    mocks.workspaceContextState.selectedContext = {
      environment: { kind: 'wsl', distro_name: 'Ubuntu' }, scope: { scope: 'global' },
    };
    const view = render(<MemoryRouter><SkillsPage /></MemoryRouter>);
    expect(view.queryByText('skill-detail-panel')).toBeNull();
    expect(view.getByText('skills.noSelection')).toBeTruthy();
    expect(mocks.skillDetailState.deselectSkill).toHaveBeenCalledOnce();
  });

  it('uses the explicit environment key for detail update progress', () => {
    const context: SkillLocationRef = {
      environment: { kind: 'wsl', distro_name: 'Ubuntu' },
      scope: { scope: 'global' },
    };
    mocks.workspaceContextState.selectedContext = context;
    mocks.skillDetailState.selectedContext = context;
    mocks.skillDetailState.selectedSkillRef = {
      name: 'toolkit',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots = {
      'wsl:ubuntu/global': snapshot([makeSkill('toolkit')]),
    };
    mocks.skillsDataState.forceUpdateScopes = new Set(['wsl:ubuntu/global']);

    const { getByText } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);

    expect(getByText('skill-detail-panel').getAttribute('data-checking-updates')).toBe('true');
  });

  it('shows copy targets from the selected WSL environment', async () => {
    mocks.workspaceContextState.selectedContext = {
      environment: { kind: 'wsl', distro_name: 'Ubuntu' },
      scope: { scope: 'project', project_id: 'current' },
    };
    mocks.projectState.projectsByEnvironment = {
      'wsl:ubuntu': [
        {
          binding: {
            id: 'current',
            nativePath: '/home/me/current',
            displayName: null,
            order: null,
            suppressCrossStorageWarning: false,
          },
          storage: {
            access: 'native',
            owner: { kind: 'wsl', distro_name: 'Ubuntu' },
          },
        },
        {
          binding: {
            id: 'target',
            nativePath: '/home/me/target',
            displayName: null,
            order: null,
            suppressCrossStorageWarning: false,
          },
          storage: {
            access: 'native',
            owner: { kind: 'wsl', distro_name: 'Ubuntu' },
          },
        },
      ],
    };
    mocks.skillsDataState.snapshots = {
      'wsl:ubuntu/global': snapshot(),
      'wsl:ubuntu/project:current': snapshot(),
    };
    mocks.skillDialogState.copySkill = makeSkill('toolkit', { scope: 'project' });
    mocks.skillDialogState.copyContext = mocks.workspaceContextState.selectedContext;

    const { getByText, queryByText } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);

    await waitFor(() => expect(getByText('/home/me/target')).toBeDefined());
    expect(queryByText('/home/me/current')).toBeNull();
  });

  it('keeps failed copy target inspection unknown instead of treating it as absent', async () => {
    mocks.workspaceContextState.selectedContext = {
      environment: { kind: 'wsl', distro_name: 'Ubuntu' },
      scope: { scope: 'project', project_id: 'current' },
    };
    mocks.projectState.projectsByEnvironment = {
      'wsl:ubuntu': [
        {
          binding: {
            id: 'current',
            nativePath: '/home/me/current',
            displayName: null,
            order: null,
            suppressCrossStorageWarning: false,
          },
          storage: {
            access: 'native',
            owner: { kind: 'wsl', distro_name: 'Ubuntu' },
          },
        },
        {
          binding: {
            id: 'target',
            nativePath: '/home/me/target',
            displayName: null,
            order: null,
            suppressCrossStorageWarning: false,
          },
          storage: {
            access: 'native',
            owner: { kind: 'wsl', distro_name: 'Ubuntu' },
          },
        },
      ],
    };
    mocks.skillsDataState.snapshots = {
      'wsl:ubuntu/global': snapshot(),
      'wsl:ubuntu/project:current': snapshot(),
    };
    mocks.skillDialogState.copySkill = makeSkill('toolkit', { scope: 'project' });
    mocks.skillDialogState.copyContext = mocks.workspaceContextState.selectedContext;
    mocks.tauriApi.listSkills.mockRejectedValue(new Error('inspection failed'));

    const { findByRole, getByText } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);

    expect(await findByRole('status', {
      name: 'skills.copyToProject.presenceUnknown',
    })).toBeDefined();
    expect(getByText('/home/me/target').closest('label')?.textContent).toContain(
      'skills.copyToProject.unknown',
    );
  });

  it('derives the selected skill from the shared skills store', () => {
    mocks.skillDetailState.selectedSkillRef = {
      name: 'toolkit',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots['native/global'] = snapshot([
      makeSkill('toolkit', { updatedAt: '2026-04-07T12:00:00.000Z' }),
    ]);

    const { getByText } = render(<MemoryRouter><SkillsPage /></MemoryRouter>);

    expect(getByText('skill-detail-panel').getAttribute('data-skill-name')).toBe('toolkit');
  });

  it('deselects a stale skill identity when it no longer resolves in the current context', async () => {
    mocks.skillDetailState.selectedSkillRef = {
      name: 'missing-skill',
      scope: 'global',
    };
    mocks.skillsDataState.snapshots['native/global'] = snapshot();

    render(<MemoryRouter><SkillsPage /></MemoryRouter>);

    await waitFor(() => {
      expect(mocks.skillDetailState.deselectSkill).toHaveBeenCalledTimes(1);
    });
  });
});
