import { useEffect } from 'react';
import { AlertTriangle, RefreshCw } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { RecoveryActions } from '@/components/recovery/RecoveryActions';
import { Button } from '@/components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog';
import { useRecoveryStore } from '@/stores/recovery';
import { formatAppError } from '@/utils/format-app-error';

export function RecoveryCenter() {
  const { t } = useTranslation();
  const resources = useRecoveryStore((state) => state.resources);
  const state = useRecoveryStore((store) => store.state);
  const error = useRecoveryStore((store) => store.error);
  const load = useRecoveryStore((store) => store.load);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    const refresh = () => void load();
    window.addEventListener('focus', refresh);
    return () => window.removeEventListener('focus', refresh);
  }, [load]);

  const hasIssues = resources.length > 0 || error !== null;

  if (!hasIssues) return null;

  return (
    <Dialog>
      <DialogTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size="icon"
          className="relative h-7 w-7 shrink-0 cursor-pointer rounded-md text-muted-foreground transition-colors hover:bg-foreground/[0.06] hover:text-foreground dark:hover:bg-foreground/[0.08] sm:h-7.5 sm:w-7.5"
          aria-label={t('recovery.center.open')}
          title={t('recovery.center.open')}
        >
          <AlertTriangle className="h-4 w-4" aria-hidden="true" />
          <span
            className={
              resources.length > 0
                ? 'absolute top-1.5 right-1.5 h-1.5 w-1.5 rounded-full bg-amber-500'
                : 'absolute top-1.5 right-1.5 h-1.5 w-1.5 rounded-full bg-destructive'
            }
            aria-hidden="true"
          />
        </Button>
      </DialogTrigger>
      <DialogContent
        className="max-h-[min(82vh,44rem)] overflow-hidden p-0 sm:max-w-2xl"
        closeLabel={t('common.close')}
      >
        <DialogHeader className="border-b px-5 pb-4 pt-5 pr-12">
          <DialogTitle>{t('recovery.center.title')}</DialogTitle>
          <DialogDescription>{t('recovery.center.description')}</DialogDescription>
        </DialogHeader>

        <div className="overflow-y-auto overscroll-contain px-5 py-4">
          {resources.length > 1 ? (
            <div className="mb-3 flex justify-end">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={state === 'loading'}
              onClick={() => void load()}
            >
              <RefreshCw
                className={state === 'loading' ? 'animate-spin motion-reduce:animate-none' : undefined}
                aria-hidden="true"
              />
              {t('recovery.center.refreshAll')}
            </Button>
            </div>
          ) : null}

          <div className="space-y-3">
            {error ? (
              <section className="rounded-md border border-destructive/30 bg-destructive/5 p-3" role="alert">
                <h3 className="text-sm font-medium">{t('recovery.center.loadError')}</h3>
                <p className="mt-1 text-xs text-muted-foreground">{formatAppError(error, t)}</p>
              </section>
            ) : null}

            {resources.map((resource) => (
              <RecoveryActions
                key={resource.resourceId}
                recovery={{
                  resourceId: resource.resourceId,
                  suggestedActionCode: 'openRecoveryResource',
                }}
                initialStatus={resource}
                onResolved={() => void load()}
              />
            ))}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
