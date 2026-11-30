import { lazy, Suspense, type ComponentProps, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { useInRouterContext, useNavigate } from 'react-router-dom';
import remarkGfm from 'remark-gfm';
import { Check, Settings2 } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { openExternalUrl } from '@/lib/application-update';
import { cn } from '@/lib/utils';

// bundle-dynamic-imports: react-markdown ~40KB gzipped，仅在展示 release notes 时加载
const Markdown = lazy(() => import('react-markdown'));

const SECTION_DOT_STYLES: Record<string, string> = {
  added: 'bg-emerald-500',
  changed: 'bg-sky-500',
  fixed: 'bg-amber-500',
  removed: 'bg-rose-500',
  deprecated: 'bg-orange-500',
  security: 'bg-violet-500',
};

function extractText(node: ReactNode): string {
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(extractText).join('');
  if (node && typeof node === 'object' && 'props' in node) {
    return extractText((node as { props?: { children?: ReactNode } }).props?.children);
  }
  return '';
}

function ReleaseSectionHeading({ children, ...props }: ComponentProps<'h3'>) {
  const { t, i18n } = useTranslation();
  const rawText = extractText(children).trim();
  const key = rawText.toLowerCase();
  const dotClass = SECTION_DOT_STYLES[key];
  const isZh = (i18n?.language ?? '').toLowerCase().startsWith('zh');
  const translatedLabel = dotClass ? t(`settings.update.sectionLabel.${key}`) : null;

  if (!dotClass) {
    return <h3 {...props}>{children}</h3>;
  }

  return (
    <h3 {...props} className="flex items-center gap-2 text-xs font-semibold tracking-wide text-foreground">
      <span className={cn('h-2 w-2 shrink-0 rounded-full', dotClass)} aria-hidden="true" />
      <span>{rawText}</span>
      {isZh && translatedLabel && translatedLabel !== rawText ? (
        <span className="text-[11px] font-medium text-muted-foreground">· {translatedLabel}</span>
      ) : null}
    </h3>
  );
}

function ReleaseLink({ href, children, ...props }: ComponentProps<'a'>) {
  return (
    <a
      {...props}
      href={href}
      onClick={(event) => {
        if (!href) return;
        event.preventDefault();
        void openExternalUrl(href);
      }}
    >
      {children}
    </a>
  );
}

export function ReleaseNotesView({ content }: { content: string }) {
  return (
    <Suspense fallback={<div className="h-24 animate-pulse rounded bg-muted" />}>
      <div className="release-notes-prose">
        <Markdown
          remarkPlugins={[remarkGfm]}
          components={{
            h3: ReleaseSectionHeading,
            a: ReleaseLink,
          }}
        >
          {content}
        </Markdown>
      </div>
    </Suspense>
  );
}

export function UpdateStageStepper({
  status,
}: {
  status: 'downloading' | 'cancelling' | 'installing' | 'ready';
}) {
  const { t } = useTranslation();
  const steps = [
    { id: 'download', label: t('settings.update.stepDownload') },
    { id: 'install', label: t('settings.update.stepInstall') },
    { id: 'restart', label: t('settings.update.stepRestart') },
  ] as const;

  const activeIndex = status === 'ready' ? 2 : status === 'installing' ? 1 : 0;

  return (
    <ol className="grid grid-cols-3 gap-2 rounded-lg border border-border/60 bg-muted/25 p-2.5">
      {steps.map((step, index) => {
        const completed = index < activeIndex;
        const active = index === activeIndex;
        return (
          <li
            key={step.id}
            aria-current={active ? 'step' : undefined}
            className={cn(
              'flex items-center gap-2 rounded-md px-2 py-1.5 text-xs transition-colors',
              active
                ? 'bg-background font-medium text-foreground shadow-xs'
                : completed
                  ? 'text-emerald-700 dark:text-emerald-300'
                  : 'text-muted-foreground',
            )}
          >
            <span
              className={cn(
                'flex h-4.5 w-4.5 shrink-0 items-center justify-center rounded-full text-[10px] font-semibold',
                completed
                  ? 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'
                  : active
                    ? 'bg-primary text-primary-foreground'
                    : 'bg-muted text-muted-foreground',
              )}
            >
              {completed ? <Check className="h-3 w-3" aria-hidden="true" /> : index + 1}
            </span>
            <span className="truncate">{step.label}</span>
          </li>
        );
      })}
    </ol>
  );
}

function RouterProxySettingsAction({
  onBeforeNavigate,
  label,
}: {
  onBeforeNavigate: () => void;
  label: string;
}) {
  const navigate = useNavigate();
  return (
    <Button
      type="button"
      variant="outline"
      className="cursor-pointer gap-1.5"
      onClick={() => {
        onBeforeNavigate();
        navigate('/settings?section=proxy');
      }}
    >
      <Settings2 className="h-4 w-4" aria-hidden="true" />
      {label}
    </Button>
  );
}

export function ProxySettingsAction({
  onBeforeNavigate,
  label,
}: {
  onBeforeNavigate: () => void;
  label: string;
}) {
  const inRouter = useInRouterContext();
  if (!inRouter) return null;
  return <RouterProxySettingsAction onBeforeNavigate={onBeforeNavigate} label={label} />;
}
