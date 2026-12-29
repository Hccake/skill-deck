import type {
  AppError,
  EnvironmentRef,
  FetchResult,
  LibraryAddPreview,
  LibraryAddSkillResult,
  LibraryId,
  PreviewAddLibrarySkillsRequest,
} from '@/bindings';
import { acquireSelectedPayloads, previewAddLibrarySkills } from '@/hooks/useTauriApi';
import { toAppError } from '@/utils/to-app-error';

export interface AddPreviewId {
  readonly libraryId: LibraryId;
  readonly operation: number;
  readonly revision: number;
}

export type LibraryAddSession =
  | { status: 'preparing' | 'executing' | 'unknown'; id: AddPreviewId }
  | { status: 'ready'; id: AddPreviewId; request: PreviewAddLibrarySkillsRequest; preview: LibraryAddPreview }
  | { status: 'expired'; id: AddPreviewId; error: AppError }
  | { status: 'retry'; id: AddPreviewId; request: PreviewAddLibrarySkillsRequest; error: AppError };

export type LibraryAddCommand =
  | {
    kind: 'addSkills';
    environment: EnvironmentRef;
    libraryId: LibraryId;
    discovery: FetchResult;
    skillPaths?: readonly string[];
  }
  | { kind: 'confirmAddSkills'; environment: EnvironmentRef; id: AddPreviewId; acknowledgeRedirect: boolean }
  | { kind: 'retryAddPreview'; environment: EnvironmentRef; id: AddPreviewId }
  | { kind: 'discardAddSkills'; environment: EnvironmentRef; id: AddPreviewId };

export function matchesAddPreview(session: LibraryAddSession | null, id: AddPreviewId) {
  return session?.id.operation === id.operation
    && session.id.libraryId === id.libraryId
    && session.id.revision === id.revision;
}

export function afterAddFailure(
  current: Extract<LibraryAddSession, { status: 'ready' }>,
  error: AppError,
): LibraryAddSession {
  const { id, request } = current;
  switch (error.kind) {
    case 'stalePayload':
      return { status: 'expired', id, error };
    case 'staleContext':
    case 'staleTarget':
    case 'validation':
    case 'directDownloadRedirectConfirmationRequired':
    case 'mutationBusy':
    case 'installWizardActive':
      return { status: 'retry', id, request, error };
    default:
      return { status: 'unknown', id };
  }
}

export async function acquireAddRequest(
  command: Extract<LibraryAddCommand, { kind: 'addSkills' }>,
): Promise<PreviewAddLibrarySkillsRequest> {
  const { discovery, libraryId, environment, skillPaths } = command;
  const selected = discovery.skills.filter(skill => !skillPaths?.length || skillPaths.includes(skill.relativePath));
  const payloads = await acquireSelectedPayloads({
    discoverySession: discovery.discoverySession,
    skillPaths: selected.map(skill => skill.relativePath),
  });
  return {
    environment,
    libraryId,
    discoverySession: discovery.discoverySession,
    skills: selected.map((skill, index) => {
      const payload = payloads[index];
      if ('error' in payload) throw payload.error;
      return { skillName: skill.name, payload };
    }),
  };
}

export async function refreshAddPreview(id: AddPreviewId, request: PreviewAddLibrarySkillsRequest) {
  try {
    const preview = await previewAddLibrarySkills(request);
    return { status: 'ready', id, request, preview } as const;
  } catch (cause) {
    const error = toAppError(cause);
    return error.kind === 'stalePayload'
      ? { status: 'expired', id, error } as const
      : { status: 'retry', id, request, error } as const;
  }
}

export function mergeAddResults(previous: LibraryAddSkillResult[], results: LibraryAddSkillResult[]) {
  const byName = new Map(previous.map(item => [item.skillName, item]));
  for (const item of results) byName.set(item.skillName, item);
  return [...byName.values()];
}
