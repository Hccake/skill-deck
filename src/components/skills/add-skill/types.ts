// src/components/skills/add-skill/types.ts

import type {
  AgentSelectionIntent,
  AppError,
  AvailableSkill,
  DiscoverySessionHandle,
  InstallResponse,
  SkillLocationRef,
} from '@/bindings';
import type {
  InstallPreparationOutcome,
} from '@/workflows/skill-install-preparation';

/** 安装错误详情（UI 视图模型，由 parseInstallError 从 AppError 转换而来） */
export interface InstallError {
  message: string;
  details?: string;
  suggestions?: string[];
}

export type InstallPreparationState =
  | { status: 'idle' | 'preparing' }
  | InstallPreparationOutcome;

/** 安装入口类型 */
export type EntryPoint = 'skills-panel' | 'discovery';

/** 核心步骤（用户需要操作的 5 步） */
export type CoreStep = 'scope' | 'source' | 'skills' | 'options' | 'confirm';

/** 结果态步骤 */
type ResultStep = 'installing' | 'complete' | 'error';

/** 所有向导步骤 */
export type WizardStep = CoreStep | ResultStep;

const DISCOVERY_STEP_FLOW: CoreStep[] = ['scope', 'source', 'skills', 'options', 'confirm'];
const CONTEXT_STEP_FLOW: CoreStep[] = ['source', 'skills', 'options', 'confirm'];

/** 获取步骤流程 */
export function getStepFlow(entryPoint: EntryPoint = 'skills-panel'): CoreStep[] {
  return entryPoint === 'discovery' ? DISCOVERY_STEP_FLOW : CONTEXT_STEP_FLOW;
}

/** AddSkillWizard 内部状态 */
export interface WizardState {
  step: WizardStep;
  entryPoint: EntryPoint;

  // Scope
  scope: 'global' | 'project';
  projectPath?: string;
  context: SkillLocationRef;
  environmentName?: string;

  // Source
  sourceInput: string;
  source: string;
  fetchStatus: 'idle' | 'loading' | 'error' | 'success';
  fetchError: AppError | null;
  gitRef: string | null;
  refKind?: import('@/bindings').GitRefKind | null;
  discoverySession?: DiscoverySessionHandle;
  redirectedDownloadHost?: string | null;
  redirectAcknowledged?: boolean;

  // Skills
  availableSkills: AvailableSkill[];
  selectedSkills: string[];
  selectionEdited?: boolean;
  selectionNotice?: import('@/lib/source-discovery/source-selection').SelectionNotice;
  skillFilter: string | null;
  sourceSelectionResult?: import('@/bindings').SourceSelectionResult | null;
  skillSearchQuery: string;

  // Confirm
  overwrites: Record<string, string[]>;
  preparation: InstallPreparationState;

  // CLI 导入的当前安装会话 Agent 选择意图
  agentSelectionIntent: AgentSelectionIntent;

  // Installing
  installResults: InstallResponse | null;
  installError?: InstallError;
}

// 更换来源或安装位置后，重新获取候选并确认写入目标。
export function emptySourceSelection() {
  return {
    source: '',
    fetchStatus: 'idle',
    fetchError: null,
    gitRef: null,
    refKind: null,
    availableSkills: [],
    selectedSkills: [],
    selectionEdited: false,
    selectionNotice: undefined,
    skillSearchQuery: '',
    skillFilter: null,
    sourceSelectionResult: null,
    discoverySession: undefined,
    preparation: { status: 'idle' },
    redirectedDownloadHost: null,
    redirectAcknowledged: false,
    overwrites: {},
    agentSelectionIntent: {
      wildcardRequested: false,
      explicitAgentIds: [],
    },
  } satisfies Partial<WizardState>;
}

export function canProceedForStep(state: WizardState): boolean {
  switch (state.step) {
    case 'source':
      return state.fetchStatus === 'success' && state.availableSkills.length > 0;
    case 'scope':
      return true;
    case 'skills':
      return state.selectedSkills.length > 0;
    case 'options':
      return true;
    case 'confirm':
      return state.preparation.status === 'ready'
        && (state.preparation.prepared.preview.skills?.every(
          (skill) => (skill.blockingReasons?.length ?? 0) === 0,
        ) ?? true)
        && (!state.redirectedDownloadHost || state.redirectAcknowledged === true);
    default:
      return false;
  }
}
