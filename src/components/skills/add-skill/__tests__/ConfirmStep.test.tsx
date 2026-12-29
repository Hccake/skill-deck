/* @vitest-environment jsdom */

import '@/test-utils';
import { useEffect, useState } from 'react';
import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { InstallAgentSelectionSnapshot, InstallMode, InstallPreviewOutcome } from '@/bindings';
import { useAgentSelectionSession } from '@/hooks/useAgentSelectionSession';
import {
  acquireSelectedPayloads,
  getInstallAgentSelection,
  previewInstall,
} from '@/hooks/useTauriApi';
import { makeAgentSelectionSnapshot } from '@/test-utils';
import { canProceedForStep, type WizardState } from '../types';
import { ConfirmStep } from '../ConfirmStep';
import { TooltipProvider } from '@/components/ui/tooltip';

vi.mock('react-i18next', () => ({
  Trans: ({ i18nKey, values }: { i18nKey: string; values: Record<string, unknown> }) => <>{`${i18nKey}:${JSON.stringify(values)}`}</>,
  useTranslation: () => ({
    i18n: { language: "zh-CN" },
    t: (key: string, values?: Record<string, unknown>) => (
      values ? `${key}:${JSON.stringify(values)}` : key
    ),
  }),
}));

const audit = vi.hoisted(() => vi.fn());

vi.mock('@/hooks/useTauriApi', () => ({
  acquireSelectedPayloads: vi.fn(),
  previewInstall: vi.fn(),
  getInstallAgentSelection: vi.fn(),
  checkSkillAudit: audit,
}));

const acquirePayloads = vi.mocked(acquireSelectedPayloads);
const preview = vi.mocked(previewInstall);
const getSelection = vi.mocked(getInstallAgentSelection);

function readyPreview(overwriteTargets: string[] = [], blockingReasons: string[] = []): InstallPreviewOutcome {
  return {
    status: 'ready',
    preview: {
      token: {
        generation: 'preview-1',
        registryRevision: 'registry-1',
        environmentRevision: 'environment-1',
        contextRevision: 'context-1',
      },
      skills: [{ skillName: 'demo', overwriteTargets, blockingReasons } as never],
    },
  };
}

function agentSnapshot(): InstallAgentSelectionSnapshot {
  return {
    selection: makeAgentSelectionSnapshot({
      agents: [
        { kind: 'standard', id: 'codex', displayName: 'Codex', detection: 'detected', directoryAccess: 'standardOnly', installOptionId: null, groupId: null },
        { kind: 'standard', id: 'cursor', displayName: 'Cursor', detection: 'detected', directoryAccess: 'privateOnly', installOptionId: 'cursor-item', groupId: null },
      ],
      installOptions: [{ id: 'cursor-item', kind: 'standardDirectory', agentIds: ['cursor'], displayName: 'Cursor', path: '~/.cursor/skills', groupId: null, selectable: true, modeConstraint: 'userSelectable', disabledReason: null }],
      baselineSelectedOptionIds: ['cursor-item'],
      userModeOptionIds: ['cursor-item'],
    }),
    selectionHistoryWarning: null,
  };
}

function state(overrides: Partial<WizardState> = {}): WizardState {
  return {
    step: 'confirm',
    entryPoint: 'skills-panel',
    scope: 'global',
    context: { environment: { kind: 'native' }, scope: { scope: 'global' } },
    source: 'owner/repo',
    sourceInput: 'owner/repo',
    fetchStatus: 'success',
    fetchError: null,
    gitRef: null,
    discoverySession: {
      sessionId: 'discovery-1',
      environment: { kind: 'native' },
      sourceFingerprint: 'source-1',
      expiresAtEpochMs: 1000,
    },
    redirectedDownloadHost: null,
    redirectAcknowledged: false,
    availableSkills: [{ name: 'demo', description: 'Demo', relativePath: 'skills/demo/SKILL.md', pluginName: null, installDirName: 'demo' }],
    selectedSkills: ['demo'],
    skillFilter: null,
    skillSearchQuery: '',
    overwrites: {},
    preparation: { status: 'preparing' },
    agentSelectionIntent: { wildcardRequested: false, explicitAgentIds: [] },
    installResults: null,
    ...overrides,
  };
}

function ConfirmHarness({
  current,
  selection = agentSnapshot(),
  requestedMode = 'copy',
  updateState,
}: {
  current: WizardState;
  selection?: InstallAgentSelectionSnapshot;
  requestedMode?: InstallMode;
  updateState: (updates: Partial<WizardState>) => void;
}) {
  const agentSelection = useAgentSelectionSession({
    active: true,
    request: {
      kind: 'install',
      context: current.context,
      intent: current.agentSelectionIntent,
    },
    load: async () => selection,
  });
  const currentMode = agentSelection.status === 'ready' ? agentSelection.session.mode : null;
  const setMode = agentSelection.setMode;
  useEffect(() => {
    if (currentMode !== null && currentMode !== requestedMode) {
      setMode(requestedMode);
    }
  }, [currentMode, requestedMode, setMode]);
  if (agentSelection.status !== 'ready' || currentMode !== requestedMode) return null;
  return (
    <TooltipProvider><ConfirmStep
      state={current}
      agentSelection={agentSelection}
      updateState={updateState}
      scope="global"
    /></TooltipProvider>
  );
}

function renderConfirm(
  current = state(),
  updateState = vi.fn(),
  selection = agentSnapshot(),
  requestedMode: InstallMode = 'copy',
) {
  render(
    <ConfirmHarness
      current={current}
      selection={selection}
      requestedMode={requestedMode}
      updateState={updateState}
    />,
  );
  return { updateState };
}

function StatefulConfirmHarness({ initial = state() }: { initial?: WizardState }) {
  const [current, setCurrent] = useState(initial);
  return (
    <ConfirmHarness
      current={current}
      updateState={(updates) => setCurrent((value) => ({ ...value, ...updates }))}
    />
  );
}

describe('ConfirmStep', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    acquirePayloads.mockImplementation(async ({ skillPaths }) =>
      skillPaths.map(skillPath => ({ skillPath } as never)),
    );
    preview.mockResolvedValue(readyPreview());
    audit.mockReset();
  });

  it('previews the immutable selection submission from the Backend snapshot', async () => {
    const updateState = vi.fn();
    renderConfirm(state(), updateState);

    await waitFor(() => expect(preview).toHaveBeenCalledOnce());
    expect(preview).toHaveBeenCalledWith(expect.objectContaining({
      context: state().context,
      skills: ['demo'],
      agentSelection: {
        revision: 'selection-revision-1',
        selectedOptionIds: ['cursor-item'],
        requestedMode: 'copy',
      },
    }));
    expect(acquirePayloads).toHaveBeenCalledWith({
      discoverySession: state().discoverySession,
      skillPaths: ['skills/demo/SKILL.md'],
    });
  });

  it('does not send a manual source to third-party audit services', async () => {
    renderConfirm(state({ source: '/home/alice/private-skills' }));

    await waitFor(() => expect(preview).toHaveBeenCalledOnce());
    expect(audit).not.toHaveBeenCalled();
  });

  it('returns to Agent selection with the latest snapshot when the revision is stale', async () => {
    const latest = agentSnapshot();
    latest.selection.revision = 'selection-revision-2';
    latest.selection.installOptions.push({ id: 'new-item', kind: 'standardDirectory', agentIds: ['cursor'], displayName: 'Cursor extra', path: '~/.cursor/extra', groupId: null, selectable: true, modeConstraint: 'userSelectable', disabledReason: null });
    latest.selection.baselineSelectedOptionIds = ['new-item'];
    preview.mockResolvedValue({ status: 'selectionStale', snapshot: latest });
    getSelection.mockResolvedValue(latest);
    const updateState = vi.fn();

    renderConfirm(state(), updateState);

    await waitFor(() => expect(updateState).toHaveBeenCalledWith(expect.objectContaining({
      step: 'options',
      preparation: { status: 'idle' },
    })));
    expect(getSelection).toHaveBeenCalledWith(state().context, {
      wildcardRequested: false,
      explicitAgentIds: [],
    });
  });

  it('publishes overwrite facts from the accepted preview', async () => {
    preview.mockResolvedValue(readyPreview(['/existing/demo']));
    const updateState = vi.fn();
    renderConfirm(state(), updateState);

    await waitFor(() => expect(updateState).toHaveBeenCalledWith(expect.objectContaining({
      overwrites: { demo: ['/existing/demo'] },
      preparation: expect.objectContaining({ status: 'ready' }),
    })));
  });

  it('explains when installation replaces a dependency declaration', async () => {
    const outcome = readyPreview(['/existing/demo']);
    if (outcome.status !== 'ready') throw new Error('ready preview expected');
    Object.assign(outcome.preview.skills[0], { replacesDependency: true });
    preview.mockResolvedValue(outcome);
    render(<StatefulConfirmHarness />);
    expect(await screen.findByText('addSkill.confirm.dependencyOverrideDescription')).toBeTruthy();
  });

  it('explains direct priority for a Library override', async () => {
    const outcome = readyPreview(['/existing/demo']);
    if (outcome.status !== 'ready') throw new Error('ready preview expected');
    Object.assign(outcome.preview.skills[0], {
      overridesLibrary: true,
    });
    preview.mockResolvedValue(outcome);
    render(<StatefulConfirmHarness />);

    expect(await screen.findByText('addSkill.confirm.libraryOverrideTitle')).toBeDefined();
    expect(screen.getByText('addSkill.confirm.libraryOverrideBadge')).toBeDefined();
  });

  it('keeps confirmation available only when at least one item is installable', async () => {
    const outcome = readyPreview(['/protected'], ['capabilityUnavailable']);
    if (outcome.status !== 'ready') throw new Error('missing preview');
    const initial = state({ step: 'confirm' });
    const prepared = { preview: outcome.preview, request: {} as never };
    const check = () => canProceedForStep({ ...initial, preparation: { status: 'ready', prepared } });
    expect(check()).toBe(false);
    outcome.preview.skills.push({ skillName: 'other', overwriteTargets: [], blockingReasons: [] } as never);
    expect(check()).toBe(true);
    initial.selectedSkills = ['demo', 'other'];
    initial.availableSkills.push({ ...initial.availableSkills[0], name: 'other', relativePath: 'skills/other/SKILL.md' });
    preview.mockResolvedValue(outcome);
    render(<StatefulConfirmHarness initial={initial} />);
    expect(await screen.findByText('addSkill.confirm.protectedSource')).toBeDefined();
    expect(screen.getByText('addSkill.confirm.partial:{"ready":1,"skipped":1}')).toBeDefined();
    expect(screen.queryByText(/addSkill.confirm.overwriteSkills/)).toBeNull();
  });

  it('keeps the unavailable Skill visible when only its sibling has a payload', async () => {
    const initial = state();
    const broken = { ...initial.availableSkills[0], name: 'broken', relativePath: 'skills/broken/SKILL.md' };
    initial.availableSkills.push(broken);
    initial.selectedSkills.push(broken.name);
    acquirePayloads.mockResolvedValue([
      { skillPath: initial.availableSkills[0].relativePath } as never,
      { skillPath: broken.relativePath, error: { kind: 'capabilityUnavailable', data: {
        capability: 'sourceSubmodulesIncomplete', path: null,
      } } },
    ]);
    render(<StatefulConfirmHarness initial={initial} />);
    expect(await screen.findByText('addSkill.confirm.missingSubmodule')).toBeDefined();
    expect(screen.getByText('addSkill.confirm.partial:{"ready":1,"skipped":1}')).toBeDefined();
    expect(preview).toHaveBeenCalledWith(expect.objectContaining({ skills: ['demo'] }));
  });

  it('shows a direct-download conflict on the affected Skill row', async () => {
    preview.mockResolvedValue(readyPreview(['/existing/demo'], ['validation']));
    render(<StatefulConfirmHarness />);

    expect(await screen.findByText('addSkill.confirm.directDownloadConflict')).toBeDefined();
  });

  it('shows the standard readers and selected placement from the snapshot', async () => {
    renderConfirm();

    await waitFor(() => expect(preview).toHaveBeenCalledOnce());
    expect(screen.getByText('Codex')).toBeDefined();
    expect(screen.getByText('Cursor')).toBeDefined();
    expect(screen.getByText('~/.cursor/skills')).toBeDefined();
  });

  it('shows the link or copy action next to each selected placement', async () => {
    const current = state();
    const selection = agentSnapshot();
    selection.selection.agents.push({
      kind: 'standard', id: 'eve', displayName: 'Eve', detection: 'detected',
      directoryAccess: 'privateOnly', installOptionId: 'eve-item', groupId: null,
    });
    selection.selection.installOptions.push({
      id: 'eve-item', kind: 'standardDirectory', agentIds: ['eve'], displayName: 'Eve',
      path: './agent/skills', groupId: null, selectable: true,
      modeConstraint: 'copyOnly', disabledReason: null,
    });
    selection.selection.baselineSelectedOptionIds = ['cursor-item', 'eve-item'];

    renderConfirm(current, vi.fn(), selection, 'symlink');

    await waitFor(() => expect(preview).toHaveBeenCalledOnce());
    expect(screen.getByText('Cursor').closest('li')?.textContent).toContain('addSkill.confirm.overview.plan.linkShort');
    expect(screen.getByText('Eve').closest('li')?.textContent).toContain('addSkill.confirm.overview.plan.copyShort');
    expect(screen.queryByText('agentSelection.title')).toBeNull();
  });

  it('requires explicit confirmation for a cross-host download redirect', async () => {
    const user = userEvent.setup();
    const updateState = vi.fn();
    renderConfirm(
      state({ source: 'https://docs.example.com/skill.zip', redirectedDownloadHost: 'cdn.example.net' }),
      updateState,
    );

    expect(await screen.findByText('addSkill.confirm.redirectTitle')).toBeDefined();
    expect(screen.getByText(/addSkill\.confirm\.redirectBody/)).toBeDefined();
    await user.click(screen.getByRole('checkbox'));
    expect(updateState).toHaveBeenCalledWith({ redirectAcknowledged: true });
  });

  it('reports payload failures without attempting preview', async () => {
    acquirePayloads.mockRejectedValue({ kind: 'stalePayload' });
    const updateState = vi.fn();
    renderConfirm(state(), updateState);

    await waitFor(() => expect(updateState).toHaveBeenCalledWith(expect.objectContaining({
      preparation: expect.objectContaining({ status: 'failed', stage: 'payload' }),
    })));
    expect(preview).not.toHaveBeenCalled();
  });

  it('does not start a preview after leaving the confirmation step', async () => {
    let finishAcquisition!: () => void;
    acquirePayloads.mockReturnValue(new Promise((resolve) => {
      finishAcquisition = () => resolve([]);
    }));
    const updateState = vi.fn();
    const { unmount } = render(<ConfirmHarness current={state()} updateState={updateState} />);
    await waitFor(() => expect(acquirePayloads).toHaveBeenCalled());
    unmount();
    updateState.mockClear();

    await act(async () => { finishAcquisition(); });

    expect(preview).not.toHaveBeenCalled();
    expect(updateState).not.toHaveBeenCalled();
  });

  it.each(['payload', 'preview'] as const)('retries a recoverable %s failure in the confirmation step', async (stage) => {
    const user = userEvent.setup();
    if (stage === 'payload') {
      acquirePayloads.mockRejectedValueOnce({ kind: 'io', data: { message: 'temporarily unavailable' } });
    } else {
      preview.mockRejectedValueOnce({ kind: 'staleTarget' });
    }
    render(<StatefulConfirmHarness />);
    const retry = await screen.findByRole('button', { name: 'addSkill.confirm.retryPreparation' });
    expect(screen.queryByRole('button', { name: 'addSkill.confirm.rediscoverSource' })).toBeNull();

    await user.click(retry);

    await waitFor(() => expect(screen.queryByText('addSkill.confirm.preparationFailed')).toBeNull());
    expect(preview).toHaveBeenLastCalledWith(expect.objectContaining({
      discoverySession: state().discoverySession,
      skills: ['demo'],
    }));
  });
});
