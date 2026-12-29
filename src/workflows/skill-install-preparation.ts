import {
  acquireSelectedPayloads,
  getInstallAgentSelection,
  previewInstall,
} from '@/hooks/useTauriApi';
import type {
  AgentSelectionSubmission,
  AgentSelectionIntent,
  AppError,
  SkillLocationRef,
  DiscoverySessionHandle,
  InstallPreview,
  InstallRequest,
} from '@/bindings';
import { toAppError } from '@/utils/to-app-error';

export interface InstallPreparationInput {
  context: SkillLocationRef;
  source: string;
  discoverySession: DiscoverySessionHandle;
  skillPaths: string[];
  skills: string[];
  agentSelectionIntent: AgentSelectionIntent;
  agentSelection: AgentSelectionSubmission;
  acknowledgeRedirect: boolean;
  signal?: AbortSignal;
}

export interface PreparedInstall {
  request: InstallRequest;
  preview: InstallPreview;
  unavailable?: { skillName: string; error: AppError }[];
}

export interface InstallPreparationApi {
  acquireSelectedPayloads: typeof acquireSelectedPayloads;
  previewInstall: typeof previewInstall;
  getInstallAgentSelection: typeof getInstallAgentSelection;
}

export type InstallPreparationOutcome =
  | { status: 'ready'; prepared: PreparedInstall }
  | { status: 'cancelled' }
  | { status: 'selectionStale'; snapshot: import('@/bindings').InstallAgentSelectionSnapshot }
  | { status: 'failed'; stage: 'payload' | 'preview'; error: AppError };

const defaultApi: InstallPreparationApi = {
  acquireSelectedPayloads,
  previewInstall,
  getInstallAgentSelection,
};

/**
 * 固定一次安装意图对应的 payload 和 preview。调用方只接收 ready 或带阶段的失败，
 * 不会出现 request 和 preview 分别存在、彼此失配的中间状态。
 */
export async function prepareInstall(
  input: InstallPreparationInput,
  api: InstallPreparationApi = defaultApi,
): Promise<InstallPreparationOutcome> {
  if (input.signal?.aborted) return { status: 'cancelled' };
  if (input.skills.length !== input.skillPaths.length) {
    return { status: 'failed', stage: 'payload', error: { kind: 'stalePayload' } };
  }
  let items;
  try {
    items = await api.acquireSelectedPayloads({
      discoverySession: input.discoverySession,
      skillPaths: input.skillPaths,
    });
  } catch (error) {
    if (input.signal?.aborted) return { status: 'cancelled' };
    return { status: 'failed', stage: 'payload', error: toAppError(error) };
  }
  if (input.signal?.aborted) return { status: 'cancelled' };

  const unavailable: NonNullable<PreparedInstall['unavailable']> = [];
  const payloads: InstallRequest['payloads'] = [];
  const skills: string[] = [];
  for (const [index, item] of items.entries()) {
    const skillName = input.skills[index];
    if ('error' in item) {
      unavailable.push({ skillName, error: item.error });
    } else {
      skills.push(skillName);
      payloads.push(item);
    }
  }
  if (unavailable.length > 0 && payloads.length === 0) {
    return { status: 'failed', stage: 'payload', error: unavailable[0].error };
  }
  const request: InstallRequest = {
    context: input.context,
    source: input.source,
    discoverySession: input.discoverySession,
    payloads,
    skills,
    agentSelection: input.agentSelection,
    acknowledgeRedirect: input.acknowledgeRedirect,
  };

  try {
    const outcome = await api.previewInstall(request);
    if (input.signal?.aborted) return { status: 'cancelled' };
    if (outcome.status === 'selectionStale') {
      const snapshot = await api.getInstallAgentSelection(input.context, input.agentSelectionIntent);
      if (input.signal?.aborted) return { status: 'cancelled' };
      return { status: 'selectionStale', snapshot };
    }
    return { status: 'ready', prepared: { request, preview: outcome.preview, unavailable } };
  } catch (error) {
    if (input.signal?.aborted) return { status: 'cancelled' };
    return { status: 'failed', stage: 'preview', error: toAppError(error) };
  }
}
