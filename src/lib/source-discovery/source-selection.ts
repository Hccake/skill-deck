import type {
  AgentSelectionIntent,
  AvailableSkill,
  SourceSelectionIntent,
  SourceSelectionResult,
} from '@/bindings';
import { isSkillsShPackUrl, parseSkillsCommand, type ParsedCommand } from '@/utils/parse-skills-command';

interface SourceDiscoverySelection {
  skills: AvailableSkill[];
  skillFilter: string | null;
  selectionResult?: SourceSelectionResult | null;
}

export interface ResolvedSourceSelection {
  source: string;
  selectedSkillNames: string[];
  manualSelection?: boolean;
  sourceSelectionIntent: SourceSelectionIntent;
  agentSelectionIntent: AgentSelectionIntent;
}

/** 每个排除项优先匹配原名，只有原名未命中时才使用折叠后的名称。 */
function excludedNames(skills: AvailableSkill[], exclusions: string[]): Set<string> {
  const fold = (name: string) => name.replace(/[\s_]+/gu, '-');
  const names = new Set(skills.map(skill => skill.name.toLowerCase()));
  const exact = new Set<string>();
  const fallback = new Set<string>();
  for (const input of exclusions) {
    const name = input.toLowerCase();
    if (names.has(name)) exact.add(name);
    else fallback.add(fold(name));
  }
  return new Set(skills.filter(({ name }) => {
    const lower = name.toLowerCase();
    return exact.has(lower) || fallback.has(fold(lower));
  }).map(skill => skill.name));
}

export function sourceIntent(parsed: ParsedCommand): SourceSelectionIntent {
  return {
    wildcardRequested: parsed.wildcardRequested,
    explicitSkillNames: parsed.skills,
  };
}

export function resolveSourceSelection(
  input: string | ParsedCommand,
  result: SourceDiscoverySelection,
): ResolvedSourceSelection {
  const parsed = typeof input === 'string' ? parseSkillsCommand(input) : input;
  const { source, exclusions = [], manualSelection } = parsed;
  const hasExplicitSelection = Boolean(result.skillFilter) || parsed.skills.length > 0;
  const selectAll = parsed.wildcardRequested || (!hasExplicitSelection && isSkillsShPackUrl(source));
  let selectedSkillNames = selectAll
    ? result.skills.map(skill => skill.name)
    : result.selectionResult?.matchedNames ?? [];
  if (manualSelection || exclusions.includes('*')) selectedSkillNames = [];
  else if (exclusions.length) {
    const excluded = excludedNames(result.skills, exclusions);
    selectedSkillNames = selectedSkillNames.filter(name => !excluded.has(name));
  }

  return {
    source,
    selectedSkillNames,
    manualSelection,
    sourceSelectionIntent: sourceIntent(parsed),
    agentSelectionIntent: {
      wildcardRequested: parsed.agentWildcardRequested,
      explicitAgentIds: parsed.agents,
    },
  };
}

/** 图形化搜索已明确选中 Skill，使用显式名称语法避开版本引用。 */
export function sourceWithSkill(source: string, name: string): string {
  return /^(?:github:)?[^/:#@]+\/[^/#@]+$/.test(source)
    ? `${source}#@${encodeURIComponent(name)}`
    : `${source}@${name}`;
}

export type SelectionNotice = 'manual' | 'changed';

export interface CandidateSelection {
  items: AvailableSkill[];
  edited: boolean;
  notice?: SelectionNotice;
}

/** 手选过的名单可以为空。重新读取时，原名和来源相对路径都相同才沿用。 */
export function reconcileSelection(
  available: AvailableSkill[],
  defaults: Pick<ResolvedSourceSelection, 'selectedSkillNames' | 'manualSelection'>,
  previous?: CandidateSelection,
): CandidateSelection {
  if (!previous?.edited) {
    const names = new Set(defaults.selectedSkillNames);
    return {
      edited: false,
      items: available.filter(skill => names.has(skill.name)),
      notice: defaults.manualSelection ? 'manual' : undefined,
    };
  }

  const byName = new Map(available.map(skill => [skill.name, skill]));
  const items = previous.items.flatMap(({ name, relativePath }) => {
    const current = byName.get(name);
    return current?.relativePath === relativePath ? [current] : [];
  });
  return { items, edited: true, notice: items.length < previous.items.length ? 'changed' : undefined };
}
