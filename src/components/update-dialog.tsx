import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { getVersion } from '@tauri-apps/api/app';
import {
  ArrowRight,
  CheckCircle2,
  Download,
  ExternalLink,
  LockKeyhole,
  RefreshCw,
  Sparkles,
  TriangleAlert,
} from 'lucide-react';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Progress } from '@/components/ui/progress';
import { useUpdaterStore } from '@/stores/updater';
import { useWindowLifecycle } from '@/lifecycle/useWindowLifecycle';
import { useBusinessWriteBlocked } from '@/hooks/useBusinessWriteBlocked';
import {
  buildReleaseNotesUrl,
  formatBinaryBytes,
  formatPublishedDate,
  openExternalUrl,
} from '@/lib/application-update';
import {
  ProxySettingsAction,
  ReleaseNotesView,
  UpdateStageStepper,
} from '@/components/update-dialog-parts';
import { cn } from '@/lib/utils';

export function UpdateDialog({ open }: { open: boolean }) {
  const { t, i18n } = useTranslation();
  const writeBlocked = useBusinessWriteBlocked();
  const { requestAction } = useWindowLifecycle();
  const [currentVersion, setCurrentVersion] = useState<string | null>(null);
  const {
    status,
    newVersion,
    releaseNotes,
    publishedAtEpochMs,
    downloadProgress,
    downloadedBytes,
    totalBytes,
    failedOperation,
    downloadAndInstall,
    cancelDownload,
    retry,
    dismiss,
  } = useUpdaterStore();

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    void getVersion()
      .then((version) => {
        if (!cancelled) setCurrentVersion(version);
      })
      .catch(() => {
        // 浏览器预览或测试环境未注入 Tauri app plugin 时静默跳过
      });
    return () => {
      cancelled = true;
    };
  }, [open]);

  const handleOpenChange = (nextOpen: boolean) => {
    if (!nextOpen) dismiss();
  };

  const releaseUrl = buildReleaseNotesUrl(newVersion);
  const publishedDate = formatPublishedDate(publishedAtEpochMs, i18n?.language ?? 'en');
  const hasKnownSize = totalBytes !== null && totalBytes > 0;
  const isBusy = ['downloading', 'cancelling', 'installing'].includes(status);

  const headerTitle = status === 'available'
    ? t('settings.update.newVersionShortTitle')
    : isBusy
      ? t('settings.update.updatingShortTitle')
      : status === 'ready'
        ? t('settings.update.readyTitle')
        : t('settings.update.errorTitle');

  const HeaderIcon = status === 'ready'
    ? CheckCircle2
    : status === 'error'
      ? TriangleAlert
      : status === 'available'
        ? Sparkles
        : Download;

  const headerIconClass = status === 'ready'
    ? 'bg-emerald-500/12 text-emerald-600 dark:text-emerald-400'
    : status === 'error'
      ? 'bg-destructive/12 text-destructive'
      : 'bg-primary/10 text-primary';

  const showBlockedHint = writeBlocked && (
    status === 'available'
    || status === 'ready'
    || (status === 'error' && failedOperation === 'install')
  );

  const renderBody = () => {
    switch (status) {
      case 'available':
        return releaseNotes ? (
          <ReleaseNotesView content={releaseNotes} />
        ) : (
          <div className="flex items-center justify-between gap-3 rounded-lg border border-dashed border-border/70 px-4 py-5 text-sm text-muted-foreground">
            <span>{t('settings.update.availableDesc')}</span>
            <Button
              type="button"
              variant="link"
              size="sm"
              className="h-auto shrink-0 cursor-pointer gap-1 p-0"
              onClick={() => void openExternalUrl(releaseUrl)}
            >
              {t('settings.update.noReleaseNotes')}
              <ExternalLink className="h-3.5 w-3.5" aria-hidden="true" />
            </Button>
          </div>
        );

      case 'downloading':
      case 'cancelling':
        return (
          <div className="space-y-4">
            <UpdateStageStepper status={status} />
            <div className="space-y-2.5 rounded-lg border border-border/60 bg-muted/20 p-4" role="status" aria-live="polite">
              <div className="flex items-center justify-between gap-2 text-xs">
                <span className="font-medium text-foreground">
                  {status === 'cancelling'
                    ? t('settings.update.cancellingDownload')
                    : t('settings.update.downloadingPackage')}
                </span>
                <span className="font-mono text-muted-foreground tabular-nums">
                  {hasKnownSize
                    ? `${formatBinaryBytes(downloadedBytes)} / ${formatBinaryBytes(totalBytes!)} · ${downloadProgress}%`
                    : downloadedBytes > 0
                      ? t('settings.update.downloadedBytesOnly', { size: formatBinaryBytes(downloadedBytes) })
                      : null}
                </span>
              </div>
              <Progress
                value={hasKnownSize ? downloadProgress : undefined}
                indeterminate={!hasKnownSize}
                aria-label={t('settings.update.downloadProgressLabel')}
                aria-valuenow={hasKnownSize ? downloadProgress : undefined}
                className="h-2"
              />
            </div>
          </div>
        );

      case 'installing':
        return (
          <div className="space-y-4">
            <UpdateStageStepper status="installing" />
            <div className="space-y-2.5 rounded-lg border border-border/60 bg-muted/20 p-4" role="status" aria-live="polite">
              <div className="flex items-center justify-between gap-2 text-xs">
                <span className="font-medium text-foreground">
                  {t('settings.update.installing')}
                </span>
                <RefreshCw className="h-3.5 w-3.5 animate-spin text-primary motion-reduce:animate-none" aria-hidden="true" />
              </div>
              <Progress
                indeterminate
                aria-label={t('settings.update.installing')}
                className="h-2"
              />
              <p className="text-xs text-muted-foreground">
                {t('settings.update.installingDetail')}
              </p>
            </div>
          </div>
        );

      case 'ready':
        return (
          <div className="space-y-4">
            <UpdateStageStepper status="ready" />
            <div className="flex items-start gap-3 rounded-lg border border-emerald-500/25 bg-emerald-500/8 p-4 text-sm">
              <CheckCircle2 className="mt-0.5 h-4.5 w-4.5 shrink-0 text-emerald-600 dark:text-emerald-400" aria-hidden="true" />
              <div className="space-y-1">
                <p className="font-medium text-foreground">
                  {t('settings.update.readyDesc', { version: newVersion })}
                </p>
                <p className="text-xs text-muted-foreground">
                  {t('settings.update.readyDetail', { version: newVersion })}
                </p>
              </div>
            </div>
          </div>
        );

      case 'error':
        return (
          <div role="alert" className="space-y-2 rounded-lg border border-destructive/30 bg-destructive/5 p-4">
            <p className="text-sm font-medium text-destructive">
              {failedOperation === 'install'
                ? t('settings.update.installError')
                : t('settings.update.checkError')}
            </p>
            <p className="text-xs text-muted-foreground">
              {failedOperation === 'install'
                ? t('settings.update.errorInstallHint')
                : t('settings.update.errorCheckHint')}
            </p>
          </div>
        );

      default:
        return null;
    }
  };

  const renderFooter = () => {
    switch (status) {
      case 'available':
        return (
          <DialogFooter className={newVersion ? 'sm:items-center sm:justify-between' : undefined}>
            {newVersion ? (
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-8 cursor-pointer gap-1.5 self-start px-2 text-xs text-muted-foreground hover:text-foreground sm:self-auto"
                onClick={() => void openExternalUrl(releaseUrl)}
              >
                <span>{t('settings.update.viewOnGithub')}</span>
                <ExternalLink className="h-3 w-3" aria-hidden="true" />
              </Button>
            ) : null}
            <div className="flex flex-col-reverse gap-2 sm:flex-row">
              <Button
                type="button"
                variant="ghost"
                className="cursor-pointer"
                onClick={() => dismiss()}
              >
                {t('settings.update.later')}
              </Button>
              <Button
                type="button"
                className="cursor-pointer"
                disabled={writeBlocked}
                onClick={() => void downloadAndInstall()}
              >
                {t('settings.update.updateNow')}
              </Button>
            </div>
          </DialogFooter>
        );

      case 'downloading':
      case 'cancelling':
        return (
          <DialogFooter>
            <Button
              type="button"
              variant="ghost"
              className="cursor-pointer"
              onClick={() => dismiss()}
            >
              {t('settings.update.moveToBackground')}
            </Button>
            <Button
              type="button"
              variant="outline"
              className="cursor-pointer"
              disabled={status === 'cancelling'}
              onClick={() => void cancelDownload()}
            >
              {status === 'cancelling'
                ? t('settings.update.cancelling')
                : t('settings.update.cancelDownload')}
            </Button>
          </DialogFooter>
        );

      case 'installing':
        return (
          <DialogFooter>
            <Button
              type="button"
              variant="ghost"
              className="cursor-pointer"
              onClick={() => dismiss()}
            >
              {t('settings.update.moveToBackground')}
            </Button>
          </DialogFooter>
        );

      case 'ready':
        return (
          <DialogFooter>
            <Button
              type="button"
              variant="ghost"
              className="cursor-pointer"
              onClick={() => dismiss()}
            >
              {t('settings.update.laterRestart')}
            </Button>
            <Button
              type="button"
              className="cursor-pointer bg-emerald-600 text-white hover:bg-emerald-700"
              disabled={writeBlocked}
              onClick={() => void requestAction('restartApplication')}
            >
              {t('settings.update.restartNow')}
            </Button>
          </DialogFooter>
        );

      case 'error':
        return (
          <DialogFooter className="sm:items-center sm:justify-between">
            <div className="flex flex-wrap items-center gap-2">
              <ProxySettingsAction
                onBeforeNavigate={dismiss}
                label={t('settings.update.openProxySettings')}
              />
              <Button
                type="button"
                variant="ghost"
                className="cursor-pointer gap-1.5"
                onClick={() => void openExternalUrl(releaseUrl)}
              >
                {t('settings.update.goToDownload')}
                <ExternalLink className="h-4 w-4" aria-hidden="true" />
              </Button>
            </div>
            <div className="flex flex-col-reverse gap-2 sm:flex-row">
              <Button
                type="button"
                variant="ghost"
                className="cursor-pointer"
                onClick={() => dismiss()}
              >
                {t('settings.update.hide')}
              </Button>
              <Button
                type="button"
                className="cursor-pointer"
                disabled={writeBlocked && failedOperation === 'install'}
                onClick={() => void retry()}
              >
                {t('settings.update.retry')}
              </Button>
            </div>
          </DialogFooter>
        );

      default:
        return null;
    }
  };

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent
        className="max-h-[calc(100dvh-3rem)] grid-rows-[auto_minmax(0,1fr)_auto] gap-0 overflow-hidden bg-surface p-0 sm:max-w-[560px]"
        dismissible={!isBusy}
        closeLabel={t('common.close')}
        aria-busy={isBusy}
      >
        <DialogHeader className="border-b border-border/60 px-6 py-4 pr-12 text-left">
          <div className="flex items-start gap-3">
            <div
              className={cn(
                'mt-0.5 flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border border-border/50',
                headerIconClass,
              )}
              aria-hidden="true"
            >
              <HeaderIcon className="h-4.5 w-4.5" />
            </div>
            <div className="min-w-0 flex-1 space-y-1.5">
              <DialogTitle className="text-base font-semibold tracking-tight">
                {headerTitle}
              </DialogTitle>

              <DialogDescription asChild>
                <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground">
                  {newVersion ? (
                    <span className="inline-flex items-center gap-1.5">
                      {currentVersion ? (
                        <>
                          <span className="rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] font-medium text-foreground/80">
                            v{currentVersion}
                          </span>
                          <ArrowRight className="h-3 w-3 text-muted-foreground/70" aria-hidden="true" />
                        </>
                      ) : null}
                      <Badge
                        variant="outline"
                        className="rounded border-primary/25 bg-primary/10 px-1.5 py-0 font-mono text-[11px] font-semibold text-primary"
                      >
                        v{newVersion}
                      </Badge>
                    </span>
                  ) : null}

                  {status === 'error' ? (
                    <>
                      {newVersion ? <span aria-hidden="true" className="opacity-40">·</span> : null}
                      <span>{t('settings.update.errorDescription')}</span>
                    </>
                  ) : publishedDate ? (
                    <>
                      {newVersion ? <span aria-hidden="true" className="opacity-40">·</span> : null}
                      <span>{t('settings.update.publishedAt', { date: publishedDate })}</span>
                    </>
                  ) : null}
                </div>
              </DialogDescription>
            </div>
          </div>
        </DialogHeader>

        <div
          data-testid="update-dialog-body"
          className="min-h-0 overflow-y-auto overscroll-contain px-6 py-4"
        >
          {renderBody()}
        </div>

        <div className="border-t border-border/60 px-6 py-3.5">
          {showBlockedHint ? (
            <div className="mb-3 flex items-center gap-2 rounded-md border border-amber-500/25 bg-amber-500/10 px-3 py-2 text-xs text-amber-800 dark:text-amber-300">
              <LockKeyhole className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
              <span>{t('settings.update.blockedByWizard')}</span>
            </div>
          ) : null}

          {renderFooter()}
        </div>
      </DialogContent>
    </Dialog>
  );
}
