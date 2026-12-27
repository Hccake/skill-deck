import { describe, expect, it } from 'vitest';
import type { AvailableSkill } from '@/bindings';
import { reconcileSelection, resolveSourceSelection, sourceWithSkill } from '../source-selection';

const skills: AvailableSkill[] = [
  {
    name: 'alpha',
    installDirName: 'alpha',
    description: 'Alpha',
    relativePath: 'skills/alpha/SKILL.md',
  },
  {
    name: 'beta',
    installDirName: 'beta',
    description: 'Beta',
    relativePath: 'skills/beta/SKILL.md',
  },
];

describe('resolveSourceSelection', () => {
  it('preserves explicit search-result names that resemble versions', () => {
    expect(sourceWithSkill('owner/repo', '1.2.3')).toBe('owner/repo#@1.2.3');
    expect(sourceWithSkill('github:owner/repo', 'review@v2')).toBe('github:owner/repo#@review%40v2');
    expect(sourceWithSkill('https://skills.sh/p/pack', 'review')).toBe('https://skills.sh/p/pack@review');
  });
  it('uses backend matches without reinterpreting names or selecting ambiguity', () => {
    expect(resolveSourceSelection('skills add owner/repo --skill ALPHA missing', {
      skills, skillFilter: null,
      selectionResult: { matchedNames: ['alpha'], unmatchedInputs: ['missing'], ambiguousInputs: [] },
    }).selectedSkillNames).toEqual(['alpha']);
    expect(resolveSourceSelection('owner/repo@alpha', {
      skills, skillFilter: 'alpha',
      selectionResult: { matchedNames: [], unmatchedInputs: [], ambiguousInputs: [{ input: 'alpha', candidateNames: ['alpha', 'beta'] }] },
    }).selectedSkillNames).toEqual([]);
  });
  it.each([
    {
      name: 'selects a Skill addressed through @skill',
      input: 'owner/repo@alpha',
      skillFilter: 'alpha',
      expected: ['alpha'],
    },
    {
      name: 'selects explicit Skills from a CLI command',
      input: 'skills add owner/repo --skill beta',
      skillFilter: null,
      expected: ['beta'],
    },
    {
      name: 'selects every discovered Skill for a Pack',
      input: 'https://skills.sh/p/frontend',
      skillFilter: null,
      expected: ['alpha', 'beta'],
    },
    {
      name: 'selects every discovered Skill for a wildcard',
      input: 'skills add owner/repo --skill *',
      skillFilter: null,
      expected: ['alpha', 'beta'],
    },
    {
      name: 'leaves an ordinary repository unselected',
      input: 'owner/repo',
      skillFilter: null,
      expected: [],
    },
  ])('$name', ({ input, skillFilter, expected }) => {
    expect(resolveSourceSelection(input, { skills, skillFilter, selectionResult: { matchedNames: expected, unmatchedInputs: [], ambiguousInputs: [] } }).selectedSkillNames)
      .toEqual(expected);
  });

  it('normalizes CLI source and preserves source and Agent selection intent', () => {
    expect(resolveSourceSelection(
      'skills add owner/repo --skill alpha --agent codex --all',
      { skills, skillFilter: null },
    )).toEqual({
      source: 'owner/repo',
      selectedSkillNames: ['alpha', 'beta'],
      sourceSelectionIntent: {
        wildcardRequested: true,
        explicitSkillNames: ['alpha'],
      },
      agentSelectionIntent: {
        wildcardRequested: true,
        explicitAgentIds: ['codex'],
      },
    });
  });
});

describe('CLI exclusions', () => {
  it.each([
    ['repo --all --exclude BETA', ['alpha']],
    ['--color repo --all --exclude " beta "', ['alpha']],
    ['--no-color repo --all --exclude=beta', ['alpha']],
    ['repo --all --exclude=" beta "', ['alpha']],
    ['--exclude=beta repo --all', ['alpha']],
    ['repo --skill alpha --exclude alpha', []],
    ['repo --skill "*" --exclude "*"', []],
    ['repo --exclude beta', []],
    ['https://skills.sh/p/demo --exclude beta', ['alpha']],
  ] as const)('applies exclusions after initial selection for %s', (args, selected) => {
    const result = resolveSourceSelection(`skills add ${args}`, {
      skills, skillFilter: null,
      selectionResult: { matchedNames: args.includes('--skill alpha') ? ['alpha'] : [], unmatchedInputs: [], ambiguousInputs: [] },
    });
    expect(result.selectedSkillNames).toEqual(selected);
  });

  it('prefers the original name and excludes all normalized matches only as fallback', () => {
    const candidates = ['Code Review', 'code_review', 'code-review'].map(name => ({ ...skills[0], name }));
    const select = (name: string) => resolveSourceSelection(`skills add repo --all --exclude "${name}"`, {
      skills: candidates, skillFilter: null,
    }).selectedSkillNames;
    expect(select(' Code Review ')).toEqual(['code_review', 'code-review']);
    expect(select('CODE REVIEW')).toEqual(['code_review', 'code-review']);
    expect(select('code__review')).toEqual([]);
  });

  it('distinguishes explicit Agent wildcard from the implicit target expansion of --all', () => {
    const result = resolveSourceSelection('skills add repo --agent "*" --exclude draft*', { skills, skillFilter: null });
    expect(result.agentSelectionIntent).toEqual({ wildcardRequested: true, explicitAgentIds: [] });
    expect(result.selectedSkillNames).toEqual([]);
  });

  it('recognizes a padded star as a complete exclusion', () => {
    const result = resolveSourceSelection('skills add repo --all --exclude " * "', { skills, skillFilter: null });
    expect(result.selectedSkillNames).toEqual([]);
    expect(result.manualSelection).toBeFalsy();
  });

  it.each(['--exclude a*', '--copy', '--custom=value'])(
    'preserves explicitly named Agents when %s requires manual Skill selection', option => {
      const result = resolveSourceSelection(`skills add repo --agent codex cursor ${option}`, { skills, skillFilter: null });
      expect(result.agentSelectionIntent).toEqual({ wildcardRequested: false, explicitAgentIds: ['codex', 'cursor'] });
      expect(result.manualSelection).toBe(true);
    },
  );

  it.each(['--exclude a*', '--exclude a,b', '--skill a?', '--rename secret', '--unknown hidden', '--copy'])(
    'falls back to manual selection for %s', (flags) => {
      expect(resolveSourceSelection(`skills add repo --all ${flags}`, { skills, skillFilter: null }))
        .toMatchObject({ source: 'repo', selectedSkillNames: [], manualSelection: true,
          agentSelectionIntent: { explicitAgentIds: [], wildcardRequested: false } });
    });
});

describe('reconcileSelection', () => {
  const defaults = { selectedSkillNames: ['alpha'] };

  it('uses the latest defaults until the user edits, even when the user clears all', () => {
    const initial = reconcileSelection(skills, defaults);
    expect(initial.items).toEqual([skills[0]]);
    const changed = reconcileSelection(skills, { selectedSkillNames: ['beta'] }, initial);
    expect(changed.items).toEqual([skills[1]]);
    const cleared = reconcileSelection(skills, defaults, { edited: true, items: [] });
    expect(reconcileSelection(skills, defaults, cleared)).toEqual({ edited: true, items: [] });
  });

  it('keeps fresh matching objects, and never restores a dropped manual choice on the next retry', () => {
    const current = { ...skills[0], description: 'New description' };
    const moved = { ...skills[1], relativePath: 'other/SKILL.md' };
    const selection = reconcileSelection([current, moved], defaults, { edited: true, items: skills });
    expect(selection.items[0]).toBe(current);
    expect(selection.notice).toBe('changed');
    expect(reconcileSelection(skills, { selectedSkillNames: ['beta'] }, selection))
      .toEqual({ edited: true, items: [skills[0]] });
  });
});
