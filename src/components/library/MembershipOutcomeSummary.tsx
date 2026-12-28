import type { ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import type {
  LibraryMembershipOutcome,
  MembershipScopeState,
  RetiredCleanupState,
} from '@/bindings';

const SCOPE_STATES: MembershipScopeState[] = [
  'synced',
  'pending',
  'unverified',
  'recoveryRequired',
  'cancelled',
];
const CLEANUP_STATES: RetiredCleanupState[] = [
  'purged',
  'retained',
  'retainedUnverified',
  'retainedForRecovery',
  'failed',
];

export function MembershipOutcomeSummary({
  outcome,
  action,
}: {
  outcome: LibraryMembershipOutcome;
  action?: ReactNode;
}) {
  const { t, i18n } = useTranslation();
  if (outcome.scopes.length === 0 && outcome.cleanup.length === 0 && !outcome.snapshotError && !action) {
    return null;
  }
  const unverified = outcome.cleanup
    .filter(item => item.state === 'failed' && item.error?.kind === 'staleTarget')
    .map(item => item.memberName);
  return (
    <div className="flex items-start justify-between gap-3" role="status">
      <div className="flex flex-wrap gap-x-3 gap-y-1 text-xs text-muted-foreground">
        {SCOPE_STATES.map((state) => {
          const count = outcome.scopes.filter((scope) => scope.state === state).length;
          return count > 0 ? (
            <span key={state}>{t(`libraries.membership.scopeResult.${state}`, { count })}</span>
          ) : null;
        })}
        {CLEANUP_STATES.map((state) => {
          const count = outcome.cleanup.filter((item) => item.state === state).length;
          return count > 0 ? (
            <span key={state}>{t(`libraries.membership.cleanupState.${state}`, { count })}</span>
          ) : null;
        })}
        {unverified.length > 0 && (
          <span className="min-w-0 break-words text-warning">
            {t('libraries.membership.unverifiedCleanup', {
              members: new Intl.ListFormat(i18n?.resolvedLanguage).format(unverified),
            })}
          </span>
        )}
        {outcome.snapshotError ? (
          <span className="text-warning">{t('libraries.membership.snapshotError')}</span>
        ) : null}
      </div>
      {action}
    </div>
  );
}
