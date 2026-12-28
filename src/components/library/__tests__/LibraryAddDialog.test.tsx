/* @vitest-environment jsdom */

import '@/test-utils';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { createLibraryWorkspace, type LibraryWorkspaceInput } from '@/lib/libraries/workspace';
import { LibraryAddDialog } from '../LibraryAddDialog';
import type { FetchResult } from '@/bindings';

const api = vi.hoisted(() => ({
  discoverSkillSource: vi.fn(),
  previewAddLibrarySkills: vi.fn(),
  acquireSelectedPayloads: vi.fn(),
  addSkillsToLibrary: vi.fn(),
  listSkillLibraries: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn().mockResolvedValue(() => undefined),
}));

vi.mock('@/hooks/useTauriApi', async (importOriginal) => ({
  ...await importOriginal<typeof import('@/hooks/useTauriApi')>(),
  ...api,
}));

vi.mock('@/components/skills/skill-search/SkillSearch', () => ({
  SkillSearch: ({ actionLabel }: { actionLabel?: string }) => <div>{actionLabel}</div>,
}));

vi.mock('react-i18next', () => ({
  Trans: ({ i18nKey, values }: { i18nKey: string; values: Record<string, unknown> }) => <>{`${i18nKey}:${JSON.stringify(values)}`}</>,
  useTranslation: () => ({
    t: (key: string, values?: Record<string, unknown>) => (
      values ? `${key}:${JSON.stringify(values)}` : key
    ),
  }),
}));

const environment = { kind: 'native' } as const;
const previewId = { libraryId: 'lib-1', operation: 1, revision: 1 };
const target = {
  environment,
  environmentName: 'Windows',
  libraryId: 'lib-1',
  libraryName: 'Backend',
} as const;

const membershipPreview = {
  environment,
  libraryId: 'lib-1',
  scopes: [{ environment, scope: { scope: 'global' as const } }],
  impacts: [{
    context: { environment, scope: { scope: 'global' as const } },
    skills: [{ skillName: 'ui-review', kind: 'added' as const }],
  }],
  inventoryComplete: true,
  inventoryToken: 'inventory-1',
  token: 'membership-1',
} as const;

const discovery = {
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
    {
      name: 'api-design',
      installDirName: 'api-design',
      description: 'Design APIs',
      relativePath: 'skills/api-design',
    },
    {
      name: 'ui-review',
      installDirName: 'ui-review',
      description: 'Review desktop UI',
      relativePath: `skills/${'long-segment-'.repeat(20)}ui-review`,
    },
  ],
} satisfies FetchResult;

describe('LibraryAddDialog', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    api.discoverSkillSource.mockResolvedValue(discovery);
  });

  it('shows the target Library once and keeps the Environment as target metadata', () => {
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set()}
        execute={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    expect(screen.getAllByText(/Backend/)).toHaveLength(1);
    expect(screen.getByText('Windows')).toBeTruthy();
  });

  it('names an online search result action as adding a Skill', async () => {
    const user = userEvent.setup();
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set()}
        execute={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    await user.click(screen.getByRole('tab', { name: 'addSkill.source.tabs.search' }));

    expect(screen.getByText('libraries.addFlow.source.add')).toBeTruthy();
    expect(screen.queryByText('libraries.addFlow.source.useResult')).toBeNull();
  });

  it('keeps IME composition from submitting and discovers against the captured Environment', async () => {
    const execute = vi.fn();
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set(['api-design'])}
        execute={execute}
        onClose={vi.fn()}
      />,
    );

    expect(screen.getByRole('dialog', { name: /libraries\.addFlow\.title/ })).toBeTruthy();
    const input = screen.getByRole('textbox', { name: 'libraries.addFlow.source.label' });
    fireEvent.change(input, { target: { value: 'skills add https://example.com/repo --skill ui-review' } });
    fireEvent.compositionStart(input);
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(api.discoverSkillSource).not.toHaveBeenCalled();

    fireEvent.compositionEnd(input);
    fireEvent.keyDown(input, { key: 'Enter' });

    await waitFor(() => expect(api.discoverSkillSource).toHaveBeenCalledWith(
      environment,
      'https://example.com/repo',
      expect.any(String),
      { wildcardRequested: false, explicitSkillNames: ['ui-review'] },
    ));
  });

  it.each([true, false])('preserves manual choices on rediscovery (clear=%s)', async clear => {
    const user = userEvent.setup();
    const execute = vi.fn().mockResolvedValue({ status: 'notRun' });
    render(<LibraryAddDialog open target={target} existingSkillNames={new Set()} execute={execute} onClose={vi.fn()} />);
    const read = () => user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'skills add repo --all --exclude ui-review' } });
    await read();
    const checkbox = (name: string) => screen.getByRole('checkbox', { name });
    expect(checkbox('ui-review').getAttribute('aria-checked')).toBe('false');
    await user.click(checkbox(clear ? 'api-design' : 'ui-review'));
    await user.click(screen.getByRole('button', { name: 'addSkill.actions.back' }));
    await read();
    const review = screen.getByRole('button', { name: 'libraries.addFlow.selection.review' });
    expect(review).toHaveProperty('disabled', clear);
    for (const skill of discovery.skills) expect(checkbox(skill.name).getAttribute('aria-checked')).toBe(String(!clear));
    if (!clear) {
      await user.click(review);
      expect(execute).toHaveBeenCalledWith(expect.objectContaining({ skillPaths: discovery.skills.map(s => s.relativePath) }));
    }
  });

  it('submits only unchanged manual choices after a candidate moves', async () => {
    const user = userEvent.setup();
    const execute = vi.fn().mockResolvedValue({ status: 'notRun' });
    render(<LibraryAddDialog open target={target} existingSkillNames={new Set()} execute={execute} onClose={vi.fn()} />);
    const read = () => user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'skills add repo --all --exclude ui-review' } });
    await read();
    await user.click(screen.getByRole('checkbox', { name: 'ui-review' }));
    await user.click(screen.getByRole('button', { name: 'addSkill.actions.back' }));
    api.discoverSkillSource.mockResolvedValueOnce({
      ...discovery,
      skills: [discovery.skills[0], { ...discovery.skills[1], relativePath: 'moved/ui-review' }],
    });
    await read();
    expect(screen.getByText('addSkill.skills.changed')).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.selection.review' }));
    expect(execute).toHaveBeenCalledWith(expect.objectContaining({
      kind: 'addSkills', skillPaths: [discovery.skills[0].relativePath],
    }));
  });

  it('blocks ambiguous sources and requests manual selection without echoing unsupported arguments', async () => {
    const user = userEvent.setup();
    render(<LibraryAddDialog open target={target} existingSkillNames={new Set()} execute={vi.fn()} onClose={vi.fn()} />);
    const read = async (value: string) => {
      fireEvent.change(screen.getByRole('textbox'), { target: { value } });
      await user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    };
    await read('skills add --exclude draft owner/repo --all');
    expect(api.discoverSkillSource).not.toHaveBeenCalled();
    expect(screen.getByText('addSkill.source.error.command')).toBeTruthy();
    await read('skills add repo --all --exclude secret*');
    expect(screen.getByText('addSkill.skills.manual')).toBeTruthy();
    expect(screen.queryByText(/secret/)).toBeNull();
    await user.click(screen.getByRole('checkbox', { name: 'api-design' }));
    expect(screen.queryByText('addSkill.skills.manual')).toBeNull();
  });

  it('keeps existing members disabled and excludes them from select all', async () => {
    const user = userEvent.setup();
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set(['api-design'])}
        execute={vi.fn()}
        onClose={vi.fn()}
      />,
    );

    const input = screen.getByRole('textbox', { name: 'libraries.addFlow.source.label' });
    await user.type(input, 'https://example.com/repo');
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));

    const existing = await screen.findByRole('checkbox', { name: /api-design/ });
    expect(existing).toHaveProperty('disabled', true);
    expect(screen.getByText('libraries.addFlow.selection.alreadyInLibrary')).toBeTruthy();

    const footer = screen.getByRole('dialog').querySelector<HTMLElement>('[data-slot="dialog-footer"]');
    if (!footer) throw new Error('dialog footer is missing');
    expect(within(footer).getAllByRole('button').map((button) => button.textContent)).toEqual([
      'common.cancel',
      'addSkill.actions.back',
      'libraries.addFlow.selection.review',
    ]);
    expect(within(footer).getByRole('button', { name: 'common.cancel' }).getAttribute('data-variant')).toBe('ghost');
    const back = within(footer).getByRole('button', { name: 'addSkill.actions.back' });
    expect(back.getAttribute('data-variant')).toBe('outline');
    expect(back.querySelector('svg')).toBeNull();

    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.selection.selectAll' }));
    expect(existing.getAttribute('data-state')).toBe('unchecked');
    expect(screen.getByRole('checkbox', { name: /ui-review/ }).getAttribute('data-state')).toBe('checked');
  });

  it('prepares and executes the selected Skills through the captured Library target', async () => {
    const user = userEvent.setup();
    const execute = vi.fn()
      .mockResolvedValueOnce({
        status: 'succeeded',
        snapshot: {
          add: {
            status: 'ready', id: previewId,
            request: { environment, libraryId: 'lib-1', discoverySession: discovery.discoverySession, skills: [] },
            preview: {
              token: {
                generation: 'preview-1',
                contextRevision: 'context-1',
                skillRevisions: [],
                redirectedDownloadHost: null,
              },
              skills: [{ skillName: 'ui-review', targetPath: '/libraries/lib-1/skills/ui-review' }],
              redirectedDownloadHost: null,
              membership: membershipPreview,
            },
          },
          lastAddResults: [],
        },
      })
      .mockResolvedValueOnce({
        status: 'succeeded',
        snapshot: {
          add: null,
          lastAddResults: [{ skillName: 'ui-review', status: 'succeeded', error: null }],
          membershipOutcomes: {},
        },
      });
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set(['api-design'])}
        execute={execute}
        onClose={vi.fn()}
      />,
    );

    await user.type(
      screen.getByRole('textbox', { name: 'libraries.addFlow.source.label' }),
      'https://example.com/repo',
    );
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    await user.click(await screen.findByRole('checkbox', { name: /ui-review/ }));
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.selection.review' }));

    await waitFor(() => expect(execute).toHaveBeenNthCalledWith(1, {
      kind: 'addSkills',
      libraryId: 'lib-1',
      discovery,
      skillPaths: [discovery.skills[1].relativePath],
    }));
    expect(await screen.findByText('libraries.addFlow.review.summary:{"count":1}')).toBeTruthy();
    expect(screen.queryByText('libraries.membership.impact.added:{"count":1}')).toBeNull();
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.review.syncCount:{"count":1}' }));
    expect(screen.getByText('libraries.membership.impact.added:{"count":1}')).toBeTruthy();
    await user.keyboard('{Escape}');
    expect(screen.queryByText('libraries.addFlow.review.title')).toBeNull();

    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.review.confirm' }));
    await waitFor(() => expect(execute).toHaveBeenNthCalledWith(2, {
      kind: 'confirmAddSkills', id: previewId,
      acknowledgeRedirect: false,
    }));
    expect(await screen.findByText('libraries.addFlow.result.succeeded:{"count":1}')).toBeTruthy();
    expect(screen.getByRole('dialog').querySelector('[aria-current="step"]')).toBeNull();
    const resultFooter = screen.getByRole('dialog').querySelector<HTMLElement>('[data-slot="dialog-footer"]')!;
    expect(within(resultFooter).getByRole('button', { name: 'libraries.addFlow.result.done' })).toBeTruthy();
  });

  it.each([true, false])('hides zero synchronization counts while retaining incomplete inventory warnings: %s', async (inventoryComplete) => {
    const user = userEvent.setup();
    const rawPath = '\\\\?\\C:\\Users\\cheng\\libraries\\ui-review';
    const execute = vi.fn().mockResolvedValue({ status: 'succeeded', snapshot: {
      add: { status: 'ready', id: previewId, request: {}, preview: {
        token: {},
        skills: [{ skillName: 'ui-review', targetPath: rawPath }],
        redirectedDownloadHost: null,
        membership: { ...membershipPreview, inventoryComplete, scopes: [], impacts: [] },
      } },
    } });
    render(<LibraryAddDialog open target={target} existingSkillNames={new Set(['api-design'])} execute={execute} onClose={vi.fn()} />);
    fireEvent.change(screen.getByRole('textbox', { name: 'libraries.addFlow.source.label' }), { target: { value: 'https://example.com/repo' } });
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    await user.click(await screen.findByRole('checkbox', { name: /ui-review/ }));
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.selection.review' }));
    await screen.findByText('libraries.addFlow.review.summary:{"count":1}');

    expect(screen.queryByText('libraries.membership.affectedScopes:{"count":0}')).toBeNull();
    expect(screen.queryByRole('button', { name: /libraries.addFlow.review.syncCount/ })).toBeNull();
    const warning = screen.queryByText('libraries.membership.inventoryIncomplete:{"count":0}');
    expect(Boolean(warning)).toBe(!inventoryComplete);
    expect(screen.queryByText(rawPath)).toBeNull();
    const path = screen.getByText((_, element) => element?.tagName === 'CODE' && element.textContent === 'C:\\Users\\cheng\\libraries\\ui-review');
    vi.spyOn(path, 'scrollWidth', 'get').mockReturnValue(500);
    fireEvent.focus(path);
    const tooltip = await screen.findByRole('tooltip');
    expect(tooltip.textContent).toBe('C:\\Users\\cheng\\libraries\\ui-review');
  });

  it('keeps earlier successes when retrying only the failed Skills', async () => {
    const user = userEvent.setup();
    const preview = {
      token: {
        generation: 'preview-1',
        contextRevision: 'context-1',
        skillRevisions: [],
        redirectedDownloadHost: null,
      },
      skills: discovery.skills.map((skill) => ({
        skillName: skill.name,
        targetPath: `/libraries/lib-1/skills/${skill.name}`,
      })),
      redirectedDownloadHost: null,
      membership: membershipPreview,
    };
    const execute = vi.fn()
      .mockResolvedValueOnce({
        status: 'succeeded',
        snapshot: { add: { status: 'ready', id: previewId, request: {}, preview }, lastAddResults: [] },
      })
      .mockResolvedValueOnce({
        status: 'succeeded',
        snapshot: {
          add: {
            status: 'ready', id: previewId,
            request: {},
            preview: {
              ...preview,
              skills: [preview.skills[1]],
            },
          },
          lastAddResults: [
            { skillName: 'api-design', status: 'succeeded', error: null },
            { skillName: 'ui-review', status: 'failed', error: { kind: 'staleTarget' } },
          ],
          membershipOutcomes: {},
        },
      })
      .mockResolvedValueOnce({
        status: 'succeeded',
        snapshot: {
          add: null,
          lastAddResults: [{ skillName: 'api-design', status: 'succeeded', error: null }, { skillName: 'ui-review', status: 'succeeded', error: null }],
          membershipOutcomes: {},
        },
      });
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set()}
        execute={execute}
        onClose={vi.fn()}
      />,
    );

    await user.type(
      screen.getByRole('textbox', { name: 'libraries.addFlow.source.label' }),
      'https://example.com/repo',
    );
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    await user.click(await screen.findByRole('button', { name: 'libraries.addFlow.selection.selectAll' }));
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.selection.review' }));
    await user.click(await screen.findByRole('button', { name: 'libraries.addFlow.review.confirm' }));

    expect(await screen.findByText('libraries.addFlow.result.partial:{"succeeded":1,"failed":1}')).toBeTruthy();
    const resultFooter = screen.getByRole('dialog').querySelector<HTMLElement>('[data-slot="dialog-footer"]');
    if (!resultFooter) throw new Error('dialog footer is missing');
    expect(within(resultFooter).getByRole('button', { name: 'common.close' })).toBeTruthy();
    expect(within(resultFooter).queryByRole('button', { name: 'common.cancel' })).toBeNull();
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.result.retry' }));
    await user.click(await screen.findByRole('button', { name: 'libraries.addFlow.review.confirm' }));

    expect(await screen.findByText('libraries.addFlow.result.succeeded:{"count":2}')).toBeTruthy();
    expect(screen.getAllByText('libraries.addResult.succeeded')).toHaveLength(2);
  });

  it('keeps successful members unavailable after returning from a retry preview', async () => {
    const user = userEvent.setup();
    const preview = {
      skills: discovery.skills.map(skill => ({ skillName: skill.name, targetPath: skill.relativePath })),
      membership: membershipPreview, redirectedDownloadHost: null,
    };
    const reviewed = { status: 'succeeded', snapshot: { add: { status: 'ready', id: previewId, preview } } };
    const execute = vi.fn().mockResolvedValueOnce(reviewed).mockResolvedValueOnce({
      status: 'succeeded', snapshot: {
        add: { status: 'retry', id: previewId, error: { kind: 'staleTarget' } },
        lastAddResults: [
          { skillName: 'api-design', status: 'succeeded' },
          { skillName: 'ui-review', status: 'failed', error: { kind: 'staleTarget' } },
        ],
        membershipOutcomes: {},
      },
    }).mockResolvedValueOnce({ status: 'succeeded', snapshot: {
      add: { status: 'ready', id: previewId, preview: { ...preview, skills: [preview.skills[1]] } },
    } }).mockResolvedValue({ status: 'notRun' });
    render(<LibraryAddDialog open target={target} existingSkillNames={new Set()} execute={execute} onClose={vi.fn()} />);
    const click = async (name: string) => user.click(await screen.findByRole('button', { name }));
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'skills add repo --all' } });
    await click('libraries.addFlow.source.read');
    await click('libraries.addFlow.selection.review');
    await click('libraries.addFlow.review.confirm');
    await click('libraries.addFlow.result.retry');
    await click('addSkill.actions.back');
    expect(screen.getByRole('checkbox', { name: 'api-design' })).toHaveProperty('disabled', true);
    await click('libraries.addFlow.selection.selectAll');
    await click('addSkill.actions.back');
    await click('libraries.addFlow.source.read');
    await click('libraries.addFlow.selection.review');
    expect(execute).toHaveBeenLastCalledWith(expect.objectContaining({ skillPaths: [discovery.skills[1].relativePath] }));
  });

  it('requires explicit confirmation before writing a cross-host download', async () => {
    const user = userEvent.setup();
    const execute = vi.fn().mockResolvedValueOnce({
      status: 'succeeded',
      snapshot: {
        add: {
          status: 'ready', id: previewId,
          request: {},
          preview: {
            token: {
              generation: 'preview-redirect',
              contextRevision: 'context-1',
              skillRevisions: [],
              redirectedDownloadHost: 'cdn.example.net',
            },
            skills: [{ skillName: 'ui-review', targetPath: '/libraries/lib-1/skills/ui-review' }],
            redirectedDownloadHost: 'cdn.example.net',
            membership: membershipPreview,
          },
        },
        lastAddResults: [],
      },
    }).mockResolvedValueOnce({
      status: 'succeeded',
      snapshot: {
        add: null,
        lastAddResults: [{ skillName: 'ui-review', status: 'succeeded', error: null }],
        membershipOutcomes: {},
      },
    });
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set(['api-design'])}
        execute={execute}
        onClose={vi.fn()}
      />,
    );

    await user.type(
      screen.getByRole('textbox', { name: 'libraries.addFlow.source.label' }),
      'https://example.com/repo',
    );
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    await user.click(await screen.findByRole('checkbox', { name: /ui-review/ }));
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.selection.review' }));

    const confirm = await screen.findByRole('button', { name: 'libraries.addFlow.review.confirm' });
    expect(confirm).toHaveProperty('disabled', true);
    await user.click(screen.getByRole('checkbox', { name: 'addSkill.confirm.redirectAllowAdd' }));
    expect(confirm).toHaveProperty('disabled', false);
    await user.click(confirm);

    await waitFor(() => expect(execute).toHaveBeenLastCalledWith({
      kind: 'confirmAddSkills', id: previewId,
      acknowledgeRedirect: true,
    }));
  });

  it('requires a fresh confirmation after a stale preview and failed refresh', async () => {
    const user = userEvent.setup();
    const preview = {
      token: {
        generation: 'preview-1',
        contextRevision: 'context-1',
        skillRevisions: [],
        redirectedDownloadHost: null,
      },
      skills: [{ skillName: 'ui-review', targetPath: '/libraries/lib-1/skills/ui-review' }],
      redirectedDownloadHost: null,
      membership: membershipPreview,
    };
    const workspace = createLibraryWorkspace();
    const execute = (command: LibraryWorkspaceInput) => workspace.execute({ ...command, environment });
    api.acquireSelectedPayloads.mockResolvedValue([{
      sessionId: 'session-1',
      skillPath: discovery.skills[1].relativePath,
      environment,
      payloadId: 'payload-ui',
      manifestHash: 'manifest-ui',
      sourceFingerprint: 'source-1',
      expiresAtEpochMs: 10_000,
    }]);
    api.previewAddLibrarySkills.mockResolvedValueOnce(preview)
      .mockRejectedValue({ kind: 'io', data: { message: 'refresh unavailable' } });
    api.listSkillLibraries.mockResolvedValue({ environment, libraries: [target] });
    api.addSkillsToLibrary.mockRejectedValue({ kind: 'staleContext' });
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set(['api-design'])}
        execute={execute}
        onClose={vi.fn()}
      />,
    );
    await user.type(
      screen.getByRole('textbox', { name: 'libraries.addFlow.source.label' }),
      'https://example.com/repo',
    );
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    await user.click(await screen.findByRole('checkbox', { name: /ui-review/ }));
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.selection.review' }));
    await user.click(await screen.findByRole('button', { name: 'libraries.addFlow.review.confirm' }));

    await waitFor(() => expect(api.previewAddLibrarySkills).toHaveBeenCalledTimes(2));
    const confirm = screen.queryByRole('button', { name: 'libraries.addFlow.review.confirm' });
    expect(confirm).toBeNull();
    expect(api.addSkillsToLibrary.mock.calls.map(([args]) => args.expectedToken.generation))
      .toEqual(['preview-1']);
    expect(workspace.getSnapshot(environment).add?.status).toBe('retry');
    api.previewAddLibrarySkills.mockResolvedValueOnce({ ...preview, token: { ...preview.token, generation: 'preview-2' } });
    await user.click(await screen.findByRole('button', { name: 'libraries.addFlow.review.refresh' }));
    expect(api.addSkillsToLibrary).toHaveBeenCalledOnce();
    api.addSkillsToLibrary.mockResolvedValueOnce({
      results: [{ skillName: 'ui-review', status: 'succeeded', error: null }],
      membership: { scopes: [], cleanup: [], snapshotError: null },
      library: null,
    });
    await user.click(await screen.findByRole('button', { name: 'libraries.addFlow.review.confirm' }));
    expect(api.addSkillsToLibrary.mock.calls.map(([args]) => args.expectedToken.generation))
      .toEqual(['preview-1', 'preview-2']);
  });

  it('refreshes a stale preview in the same Review step', async () => {
    const user = userEvent.setup();
    const preview = {
      token: {
        generation: 'preview-1',
        contextRevision: 'context-1',
        skillRevisions: [],
        redirectedDownloadHost: null,
      },
      skills: [{ skillName: 'ui-review', targetPath: '/libraries/lib-1/skills/ui-review' }],
      redirectedDownloadHost: null,
      membership: membershipPreview,
    };
    const execute = vi.fn()
      .mockResolvedValueOnce({
        status: 'succeeded',
        snapshot: { add: { status: 'ready', id: previewId, request: {}, preview }, lastAddResults: [] },
      })
      .mockResolvedValueOnce({
        status: 'failed',
        error: { kind: 'staleContext' },
        failureSource: 'command',
        snapshot: { add: { status: 'retry', id: previewId, request: {}, error: { kind: 'staleContext' } } },
      })
      .mockResolvedValueOnce({
        status: 'succeeded',
        snapshot: {
          add: {
            status: 'ready', id: previewId,
            request: {},
            preview: {
              ...preview,
              token: { ...preview.token, generation: 'preview-2' },
            },
          },
          lastAddResults: [],
        },
      });
    render(
      <LibraryAddDialog
        open
        target={target}
        existingSkillNames={new Set(['api-design'])}
        execute={execute}
        onClose={vi.fn()}
      />,
    );
    await user.type(
      screen.getByRole('textbox', { name: 'libraries.addFlow.source.label' }),
      'https://example.com/repo',
    );
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.source.read' }));
    await user.click(await screen.findByRole('checkbox', { name: /ui-review/ }));
    await user.click(screen.getByRole('button', { name: 'libraries.addFlow.selection.review' }));
    await user.click(await screen.findByRole('button', { name: 'libraries.addFlow.review.confirm' }));

    await waitFor(() => expect(execute).toHaveBeenLastCalledWith({ kind: 'retryAddPreview', id: previewId }));
    expect(screen.getByRole('button', { name: 'libraries.addFlow.review.confirm' })).toBeTruthy();
    expect(screen.queryByRole('alert')).toBeNull();
  });
});
