// src/utils/parse-skills-command.ts

/** CLI 命令解析结果 */
export interface ParsedCommand {
  exclusions?: string[];
  /** 需要用户手选 Skill，仍保留已识别的来源和选择条件。 */
  manualSelection?: boolean;
  /** 提取的 source（owner/repo 或 URL） */
  source: string;
  /** --skill / -s 指定的 skill 名称列表 */
  skills: string[];
  /** --agent / -a 指定的 agent ID 列表 */
  agents: string[];
  /** 是否通过 --skill / -s 请求了 wildcard */
  wildcardRequested: boolean;
  /** 是否通过 --agent / -a 或 --all 请求了全部 Agent */
  agentWildcardRequested: boolean;
  /** 是否识别为 CLI 命令 */
  isCommand: boolean;
}

/** 匹配 skills CLI 命令前缀 */
const COMMAND_PREFIX = /^(?:npx\s+)?skills\s+(?:add|install|a|i)(?:\s+|$)/i;

/** 不带值的 flag（遇到后直接跳过） */
const BOOLEAN_FLAGS = new Set([
  '-g', '--global',
  '-y', '--yes',
  '-l', '--list',
  '--color', '--no-color',
]);

// 只识别这些参数的边界，安装方式和目标仍由用户在界面中确认。
const MANUAL_FLAGS = new Set([
  '--copy', '--symlink', '--project', '-p', '--full-depth', '--no-full-depth',
  '--include-internal', '--no-include-internal', '--no-lockfile', '--no-telemetry',
  '--no-config', '--json', '--quiet', '-q', '--bypass-audit', '--audit', '--gitignore', '--no-gitignore',
]);
const SINGLE_VALUE_FLAGS = new Set(['--rename', '--metadata']);

/** 空格形式接收多个值，等号形式只接收一个值。 */
const VALUE_FLAGS = new Set([
  '-s', '--skill',
  '-a', '--agent', '--exclude', '--subagent',
]);

export function isSkillsShPackUrl(source: string): boolean {
  try {
    const parsed = new URL(source);
    const hostname = parsed.hostname.replace(/^www\./, '');
    return hostname === 'skills.sh' && /^\/p\/[^/]+/.test(parsed.pathname);
  } catch {
    return false;
  }
}

/** 保留引号中的空白和显式空值。引号未闭合时无法确定参数边界。 */
function tokenize(input: string): string[] | null {
  const tokens: string[] = [];
  let quote = '';
  let current = '';
  let started = false;
  for (const ch of input) {
    if (!quote && /\s/.test(ch)) {
      if (started) tokens.push(current);
      current = '';
      started = false;
      continue;
    }
    started = true;
    if (quote === ch) quote = '';
    else if (!quote && (ch === '"' || ch === "'")) quote = ch;
    else current += ch;
  }
  if (quote) return null;
  if (started) tokens.push(current);
  return tokens;
}

/** 只解析安装命令。无法识别来源时返回空地址，筛选条件不明确时留给用户手选。 */
export function parseSkillsCommand(input: string): ParsedCommand {
  const trimmed = input.trim();
  const match = COMMAND_PREFIX.exec(trimmed);
  const result: ParsedCommand = {
    source: match ? '' : trimmed,
    skills: [],
    agents: [],
    wildcardRequested: false,
    agentWildcardRequested: false,
    isCommand: Boolean(match),
  };
  if (!match) return result;
  const tokens = tokenize(trimmed.slice(match[0].length));
  if (!tokens) return result;

  let source = '';
  let allRequested = false;
  for (let i = 0; i < tokens.length;) {
    const token = tokens[i++];
    if (!token.startsWith('-')) {
      if (source || !token.trim()) return result;
      source = token;
      continue;
    }
    if (token === '--all') {
      allRequested = true;
      result.wildcardRequested = true;
      continue;
    }
    if (BOOLEAN_FLAGS.has(token)) continue;

    const equals = token.indexOf('=');
    const flag = equals < 0 ? token : token.slice(0, equals);
    if (MANUAL_FLAGS.has(token)) {
      result.manualSelection = true;
      continue;
    }
    const single = SINGLE_VALUE_FLAGS.has(flag);
    if (!single && !VALUE_FLAGS.has(flag)) {
      // 未知选项用等号给值时，后面的独立参数仍可作为来源。
      if (equals < 0) {
        if (!source) return result;
        while (i < tokens.length && !tokens[i].startsWith('-')) i++;
      } else if (!token.slice(equals + 1).trim()) return result;
      result.manualSelection = true;
      continue;
    }

    const values: string[] = [];
    if (equals >= 0) values.push(token.slice(equals + 1));
    else {
      while (i < tokens.length && !tokens[i].startsWith('-')) {
        values.push(tokens[i++]);
        if (single) break;
      }
    }
    if (!values.length || values.some(value => !value.trim())) return result;
    if (single || flag === '--subagent') {
      result.manualSelection = true;
      continue;
    }
    for (const raw of values) {
      const value = flag === '--exclude' ? raw.trim() : raw;
      if (value !== '*' && (/[*?[\]{},\\]/.test(value) || /[!+@]\(/.test(value))) {
        result.manualSelection = true;
      } else if (flag === '--exclude') {
        (result.exclusions ??= []).push(value);
      } else if (flag === '-s' || flag === '--skill') {
        if (value === '*') result.wildcardRequested = true;
        else result.skills.push(value);
      } else if (value === '*') result.agentWildcardRequested = true;
      else result.agents.push(value);
    }
  }
  // 需要手选时保留显式 Agent 条件，避免 --all 顺带扩大安装目标。
  if (allRequested && !result.manualSelection) result.agentWildcardRequested = true;
  result.source = source;
  return result;
}
