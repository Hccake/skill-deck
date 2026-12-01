import { useState } from 'react';
import { Loader2, LockKeyhole, TriangleAlert } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { toast } from 'sonner';
import { Button } from '@/components/ui/button';
import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip';
import { useInstallWizardSessionStore } from '@/stores/install-wizard-session';
import { continueInstallFlow } from '@/workflows/install-session-feedback';
import { cn } from '@/lib/utils';

export function InstallWizardStatusControl() {
  const { t } = useTranslation();
  const active = useInstallWizardSessionStore((state) => state.active);
  const syncError = useInstallWizardSessionStore((state) => state.syncError);
  const refreshSession = useInstallWizardSessionStore((state) => state.refreshSession);
  const retryMonitoring = useInstallWizardSessionStore((state) => state.retryMonitoring);
  const [busy, setBusy] = useState(false);

  if (!active && syncError === null) return null;

  const unavailable = syncError !== null;
  const labelKey = unavailable
    ? 'installWizardSession.syncFailedTitle'
    : 'installWizardSession.writeUnavailable';
  const descriptionKey = unavailable
    ? 'installWizardSession.syncFailedDescription'
    : 'installWizardSession.writeUnavailableDescription';
  const StatusIcon = unavailable ? TriangleAlert : LockKeyhole;

  const activate = async () => {
    if (busy) return;
    if (syncError === 'monitor') {
      retryMonitoring();
      return;
    }

    setBusy(true);
    try {
      if (syncError === 'refresh') {
        await refreshSession();
      } else {
        await continueInstallFlow();
      }
    } catch (error) {
      console.error('Failed to activate install session status control:', error);
      if (!unavailable) {
        toast.error(t('installWizardSession.focusFailed'));
      }
    } finally {
      setBusy(false);
    }
  };

  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className={cn(
            'h-7 min-w-7 shrink-0 cursor-pointer gap-1.5 rounded-md px-2 transition-colors sm:h-7.5 sm:min-w-7.5',
            unavailable
              ? 'text-amber-700 hover:bg-amber-500/10 hover:text-amber-800 dark:text-amber-300 dark:hover:text-amber-200'
              : 'text-muted-foreground hover:bg-foreground/[0.06] hover:text-foreground dark:hover:bg-foreground/[0.08]',
          )}
          aria-label={t(labelKey)}
          disabled={busy}
          onClick={() => void activate()}
        >
          {busy ? (
            <Loader2 className="h-4 w-4 animate-spin motion-reduce:animate-none" aria-hidden="true" />
          ) : (
            <StatusIcon className="h-4 w-4" aria-hidden="true" />
          )}
          <span className="hidden max-w-36 truncate text-xs xl:inline">
            {t(labelKey)}
          </span>
        </Button>
      </TooltipTrigger>
      <TooltipContent className="max-w-72">
        {t(descriptionKey)}
      </TooltipContent>
    </Tooltip>
  );
}
