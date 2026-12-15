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

const LAST_CHECK_KEY = 'updater_last_check';
const LAST_CHECK_ERROR_KEY = 'updater_last_check_error';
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

function readLastCheckTime(): number | null {
  try {
    const stored = localStorage.getItem(LAST_CHECK_KEY);
    return stored ? parseInt(stored, 10) : null;
  } catch {
    return null;
  }
}

function saveCheckTime(now: number, failed: boolean) {
  try {
    localStorage.setItem(LAST_CHECK_KEY, String(now));
    if (failed) localStorage.setItem(LAST_CHECK_ERROR_KEY, 'true');
    else localStorage.removeItem(LAST_CHECK_ERROR_KEY);
  } catch {
    // 本地存储只影响下次启动时的检查间隔。
  }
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
  lastCheckTime: readLastCheckTime(),
  lastCheckOrigin: null,
  dialogVisible: false,
  failedOperation: null,

  shouldAutoCheck: () => {
    const { lastCheckTime } = get();
    if (!lastCheckTime) return true;
    try {
      const interval = localStorage.getItem(LAST_CHECK_ERROR_KEY) === 'true'
        ? ERROR_RETRY_INTERVAL_MS : CHECK_INTERVAL_MS;
      return Date.now() - lastCheckTime > interval;
    } catch {
      return true;
    }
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
      saveCheckTime(now, false);
      if (!update) {
        set({
          status: 'idle',
          newVersion: null,
          releaseNotes: null,
          publishedAtEpochMs: null,
          lastCheckTime: now,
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
        lastCheckTime: now,
        lastCheckOrigin: origin,
        dialogVisible: !silent,
        failedOperation: null,
      });
    } catch (error) {
      const now = Date.now();
      saveCheckTime(now, true);
      set({
        status: 'error',
        lastCheckTime: now,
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
