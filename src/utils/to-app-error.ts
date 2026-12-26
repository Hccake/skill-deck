import type { AppError } from '@/bindings';

/**
 * 将 catch 块中的 unknown error 转换为 AppError
 * unwrap() 抛出的是 AppError 对象，但 TypeScript 的 catch 类型是 unknown
 */
export function toAppError(error: unknown): AppError {
  if (error != null && typeof error === 'object' && 'kind' in error) {
    return error as AppError;
  }
  return {
    kind: 'custom',
    data: { message: error instanceof Error ? error.message : String(error) },
  };
}

/** 这些问题需要用户核对安装位置或调整选择，重试同一请求无法解决。 */
export function skillPlacementError(error: unknown) {
  const appError = toAppError(error);
  if (appError.kind === 'skillDirectoryConflict') return appError;
  if (appError.kind === 'capabilityUnavailable'
    && ['installedSkillSourceAmbiguous', 'eveInstallationRecordRequired'].includes(appError.data.capability)) {
    return appError;
  }
  return undefined;
}
