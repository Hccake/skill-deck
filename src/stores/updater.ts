import { create } from 'zustand';
import {
  cancelApplicationUpdateDownload,
  checkApplicationUpdate,
  downloadAndInstallApplicationUpdate,
} from '@/hooks/useTauriApi';
import { runBusinessWrite } from '@/workflows/install-session-feedback';
import { toAppError } from '@/utils/to-app-error';
import type { AppError, ApplicationUpdateProgress } from '@/bindings';
import { isBusinessWriteBlocked } from '@/hooks/useBusinessWriteBlocked';

const LAST_CHECK_KEY = 'updater_last_check_v2';
const LEGACY_CHECK_TIME = 'updater_last_check';
const LEGACY_CHECK_ERROR = 'updater_last_check_error';
const CHECK_INTERVAL_MS = 24 * 60 * 60 * 1000;
const ERROR_RETRY_INTERVAL_MS = 4 * 60 * 60 * 1000;

type UpdateStatus =
  | 'idle'
  | 'checking'
  | 'available'
  | 'downloading'
  | 'cancelling'
  | 'installing'
  | 'ready'
  | 'error';
type FailedOperation = 'check' | 'install';
type CheckOrigin = 'auto' | 'manual';
type CheckResult = 'upToDate' | 'available' | 'failed';

interface CheckForUpdateOptions {
  silent?: boolean;
}

interface UpdaterState {
  status: UpdateStatus;
  newVersion: string | null;
  releaseNotes: string | null;
  publishedAtEpochMs: number | null;
  downloadProgress: number;
  downloadedBytes: number;
  totalBytes: number | null;
  error: AppError | null;
  lastCheckTime: number | null;
  lastCheckResult: CheckResult | null;
  lastCheckOrigin: CheckOrigin | null;
  dialogVisible: boolean;
  failedOperation: FailedOperation | null;
  checkForUpdate: (options?: CheckForUpdateOptions) => Promise<void>;
  downloadAndInstall: () => Promise<void>;
  cancelDownload: () => Promise<void>;
  retry: () => Promise<void>;
  dismiss: () => void;
  showDialog: () => void;
  shouldAutoCheck: () => boolean;
}

function readLastCheck(): Pick<UpdaterState, 'lastCheckTime' | 'lastCheckResult'> {
  try {
    const stored = localStorage.getItem(LAST_CHECK_KEY);
    const { time, result } = stored ? JSON.parse(stored) : {
      time: Number(localStorage.getItem(LEGACY_CHECK_TIME)),
      result: localStorage.getItem(LEGACY_CHECK_ERROR) === 'true' ? 'failed' : null,
    };
    if (Number.isSafeInteger(time) && time > 0 && time <= Date.now()) {
      return {
        lastCheckTime: time,
        lastCheckResult: result === 'upToDate' || result === 'available' || result === 'failed' ? result : null,
      };
    }
  } catch {
    // 无法读取上次结果时，启动后重新检查。
  }
  return { lastCheckTime: null, lastCheckResult: null };
}

function saveCheck(time: number, result: CheckResult) {
  try {
    localStorage.setItem(LAST_CHECK_KEY, JSON.stringify({ time, result }));
  } catch {
    // 写入失败时清除旧结果，避免下次启动误用旧版本的检查时间。
    try {
      localStorage.removeItem(LAST_CHECK_KEY);
      localStorage.removeItem(LEGACY_CHECK_TIME);
      localStorage.removeItem(LEGACY_CHECK_ERROR);
    } catch {
      // 存储完全不可用时，当前窗口仍可使用本次结果。
    }
  }
  return { lastCheckTime: time, lastCheckResult: result };
}

export const useUpdaterStore = create<UpdaterState>((set, get) => ({
  status: 'idle',
  newVersion: null,
  releaseNotes: null,
  publishedAtEpochMs: null,
  downloadProgress: 0,
  downloadedBytes: 0,
  totalBytes: null,
  error: null,
  ...readLastCheck(),
  lastCheckOrigin: null,
  dialogVisible: false,
  failedOperation: null,

  shouldAutoCheck: () => {
    const { lastCheckTime, lastCheckResult } = get();
    if (!lastCheckTime || !lastCheckResult || lastCheckResult === 'available') return true;
    const interval = lastCheckResult === 'failed' ? ERROR_RETRY_INTERVAL_MS : CHECK_INTERVAL_MS;
    return Date.now() - lastCheckTime >= interval;
  },

  checkForUpdate: async (options) => {
    const silent = options?.silent ?? false;
    const origin: CheckOrigin = silent ? 'auto' : 'manual';
    if (!['idle', 'error'].includes(get().status)) {
      if (['available', 'downloading', 'cancelling', 'installing', 'ready'].includes(get().status) && !silent) {
        set({ dialogVisible: true });
      }
      return;
    }
    set({ status: 'checking', error: null, failedOperation: null, lastCheckOrigin: origin });
    try {
      const update = await checkApplicationUpdate();
      const now = Date.now();
      if (!update) {
        set({
          status: 'idle',
          newVersion: null,
          releaseNotes: null,
          publishedAtEpochMs: null,
          ...saveCheck(now, 'upToDate'),
          lastCheckOrigin: origin,
          dialogVisible: false,
          failedOperation: null,
        });
        return;
      }
      set({
        status: 'available',
        newVersion: update.version,
        releaseNotes: update.body,
        publishedAtEpochMs: update.publishedAtEpochMs ?? null,
        ...saveCheck(now, 'available'),
        lastCheckOrigin: origin,
        dialogVisible: !silent,
        failedOperation: null,
      });
    } catch (error) {
      const now = Date.now();
      set({
        status: 'error',
        ...saveCheck(now, 'failed'),
        lastCheckOrigin: origin,
        error: toAppError(error),
        dialogVisible: get().dialogVisible,
        failedOperation: 'check',
      });
    }
  },

  downloadAndInstall: async () => {
    if (isBusinessWriteBlocked()) return;
    const version = get().newVersion;
    if (get().status !== 'available' || !version) return;
    set({
      status: 'downloading', downloadProgress: 0, downloadedBytes: 0, totalBytes: null,
      error: null, failedOperation: null,
    });
    const onProgress = (event: ApplicationUpdateProgress) => {
      if (event.event === 'started') {
        set({ totalBytes: event.data.content_length });
      } else if (event.event === 'progress') {
        set((state) => {
          const downloadedBytes = state.downloadedBytes + event.data.chunk_length;
          return {
            downloadedBytes,
            downloadProgress: state.totalBytes && state.totalBytes > 0
              ? Math.min(100, Math.round(downloadedBytes / state.totalBytes * 100)) : state.downloadProgress,
          };
        });
      } else if (event.event === 'downloaded' || event.event === 'installing') {
        set({ status: 'installing', downloadProgress: 100 });
      }
    };
    try {
      const outcome = await runBusinessWrite(() => (
        downloadAndInstallApplicationUpdate(version, onProgress)
      ));
      if (outcome.status === 'notRun') {
        set({ status: 'available', error: null, failedOperation: null });
        return;
      }
      const result = outcome.value;
      set({
        status: result.installed ? 'ready' : 'error',
        downloadProgress: result.installed ? 100 : get().downloadProgress,
        error: result.installed ? null : {
          kind: 'custom',
          data: { message: 'application update did not install' },
        },
        failedOperation: result.installed ? null : 'install',
      });
    } catch (error) {
      const appError = toAppError(error);
      if (appError.kind === 'mutationCancelled') {
        set({
          status: 'available', error: null, dialogVisible: true,
          failedOperation: null, downloadProgress: 0, downloadedBytes: 0, totalBytes: null,
        });
        return;
      }
      set({
        status: 'error', error: appError, dialogVisible: true,
        failedOperation: 'install',
      });
    }
  },

  cancelDownload: async () => {
    if (get().status !== 'downloading') return;
    set({ status: 'cancelling' });
    try {
      const cancelled = await cancelApplicationUpdateDownload();
      if (!cancelled && get().status === 'cancelling') {
        set({ status: 'downloading' });
      }
    } catch {
      if (get().status === 'cancelling') set({ status: 'downloading' });
    }
  },

  retry: async () => {
    const { status, newVersion, failedOperation } = get();
    if (status !== 'error') return;
    if (failedOperation === 'install' && newVersion) {
      set({ status: 'available', error: null, dialogVisible: true });
      await get().downloadAndInstall();
      return;
    }
    await get().checkForUpdate();
  },

  dismiss: () => set({ dialogVisible: false }),
  showDialog: () => set({ dialogVisible: true }),
}));
