import { ArrowDownToLine, Loader2, RotateCw, TriangleAlert } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip';
import { useUpdaterStore } from '@/stores/updater';
import { cn } from '@/lib/utils';

export function UpdateStatusControl() {
  const { t } = useTranslation();
  const status = useUpdaterStore((state) => state.status);
  const newVersion = useUpdaterStore((state) => state.newVersion);
  const downloadProgress = useUpdaterStore((state) => state.downloadProgress);
  const totalBytes = useUpdaterStore((state) => state.totalBytes);
  const failedOperation = useUpdaterStore((state) => state.failedOperation);
  const showDialog = useUpdaterStore((state) => state.showDialog);

  const visible =
    status === 'available'
    || status === 'downloading'
    || status === 'cancelling'
    || status === 'installing'
    || status === 'ready'
    || (status === 'error' && failedOperation === 'install');

  if (!visible) return null;

  const isBusy = status === 'downloading' || status === 'cancelling' || status === 'installing';
  const isReady = status === 'ready';
  const isError = status === 'error';

  const compactLabel = isReady
    ? t('settings.update.restartReadyShort')
    : isBusy && status === 'downloading' && totalBytes && totalBytes > 0
      ? `${downloadProgress}%`
      : null;

  const tooltip = isReady
    ? t('settings.update.readyTooltip', { version: newVersion ?? '' })
    : isBusy
      ? t('settings.update.viewProgressTooltip', { version: newVersion ?? '' })
      : isError
        ? t('settings.update.errorTooltip')
        : t('settings.update.viewUpdatePrompt', { version: newVersion ?? '' });

  const ariaLabel = compactLabel ? `${compactLabel} · ${tooltip}` : tooltip;

  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size={compactLabel ? 'sm' : 'icon'}
          aria-label={ariaLabel}
          onClick={() => showDialog()}
          className={cn(
            'relative shrink-0 cursor-pointer rounded-md transition-colors',
            compactLabel
              ? 'h-7 gap-1.5 px-2 text-xs font-medium sm:h-7.5'
              : 'h-7 w-7 sm:h-7.5 sm:w-7.5',
            isReady
              ? 'border border-emerald-500/30 bg-emerald-500/10 text-emerald-700 hover:bg-emerald-500/15 dark:text-emerald-300'
              : isBusy
                ? 'border border-border/70 bg-muted/50 text-foreground/85 hover:bg-muted'
                : 'text-muted-foreground hover:bg-foreground/[0.06] hover:text-foreground dark:hover:bg-foreground/[0.08]',
          )}
        >
          {isBusy ? (
            <Loader2 className="h-4 w-4 animate-spin text-primary motion-reduce:animate-none" aria-hidden="true" />
          ) : isReady ? (
            <RotateCw className="h-4 w-4" aria-hidden="true" />
          ) : isError ? (
            <TriangleAlert className="h-4 w-4" aria-hidden="true" />
          ) : (
            <ArrowDownToLine className="h-4 w-4" aria-hidden="true" />
          )}
          {compactLabel ? (
            <span className={cn('tabular-nums', isReady && 'hidden xl:inline')}>{compactLabel}</span>
          ) : null}
          {status === 'available' || isError ? (
            <span
              aria-hidden="true"
              className={cn(
                'absolute top-1.5 right-1.5 h-1.5 w-1.5 rounded-full',
                isError ? 'bg-destructive' : 'bg-primary',
              )}
            />
          ) : null}
        </Button>
      </TooltipTrigger>
      <TooltipContent className="max-w-72">{tooltip}</TooltipContent>
    </Tooltip>
  );
}
