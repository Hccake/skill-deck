import type { SkillUpdateInfo } from '@/bindings';

export function isDefinitiveComparison(result: SkillUpdateInfo): boolean {
  return result.status !== 'cannotCheck'
    || result.reason === 'missingRemoteHash'
    || result.reason === 'inconsistentContentBaseline'
    || result.error?.kind === 'upstreamSkillAmbiguous';
}

/** 同一安装版本遇到临时失败时保留上次比较结论，同时展示本次错误。 */
export function mergeComparison(
  previous: SkillUpdateInfo | undefined,
  incoming: SkillUpdateInfo,
  olderEvidence = false,
): SkillUpdateInfo {
  if (!previous || previous.comparisonFingerprint !== incoming.comparisonFingerprint
    || incoming.reason === 'missingRemoteHash') return incoming;
  const confirmed = previous.status !== 'cannotCheck' || previous.reason === 'inconsistentContentBaseline';
  if (!olderEvidence && (!confirmed || isDefinitiveComparison(incoming))) return incoming;
  return {
    ...incoming,
    hasUpdate: previous.hasUpdate,
    status: previous.status,
    reason: previous.reason,
    pathChange: previous.pathChange,
    error: olderEvidence ? previous.error : incoming.error,
  };
}
