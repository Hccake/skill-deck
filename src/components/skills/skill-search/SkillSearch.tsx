import { useState, useEffect, memo } from 'react';
import { useTranslation } from 'react-i18next';
import type { TFunction } from 'i18next';
import { Search, Download, AlertCircle } from 'lucide-react';
import { Input } from '@/components/ui/input';
import { Button } from '@/components/ui/button';
import { Skeleton } from '@/components/ui/skeleton';

import { searchDiscoverSkills } from '@/lib/discover/api';
import type { DiscoverSkillSummary } from '@/lib/discover/types';

export type SearchSkill = Pick<DiscoverSkillSummary, 'name' | 'source'>;

interface SkillSearchProps {
  /** 点击安装按钮的回调，传入选中的搜索结果 */
  onInstall: (skill: SearchSkill) => void;
  /** 调用方提供的动作名称；安装向导未传入时沿用安装文案。 */
  actionLabel?: string;
}

function formatInstalls(count: number): string {
  if (count >= 1000) return `${(count / 1000).toFixed(1)}k`;
  return String(count);
}

const SearchResultItem = memo(function SearchResultItem({
  skill,
  onInstall,
  actionLabel,
  t,
}: {
  skill: DiscoverSkillSummary;
  onInstall: (skill: SearchSkill) => void;
  actionLabel?: string;
  t: TFunction;
}) {
  const installs = skill.installs ?? 0;
  return (
    <div className="flex min-w-0 items-center justify-between gap-3 border-b px-3 py-2.5 last:border-b-0 hover:bg-muted/35">
      <div className="min-w-0 flex-1">
        <div className="truncate text-sm font-medium">
          {skill.name}
        </div>
        <div className="mt-0.5 truncate text-xs text-muted-foreground" translate="no">
          {skill.source}
        </div>
      </div>
      <div className="ml-2 flex shrink-0 items-center gap-3">
        {installs > 0 ? (
          <span className="flex items-center text-xs text-muted-foreground">
            <Download className="mr-1 size-3.5 opacity-70" aria-hidden="true" />
            {formatInstalls(installs)}
          </span>
        ) : null}
        <Button
          variant="outline"
          size="sm"
          className="h-7 px-2.5 text-xs"
          onClick={() => onInstall(skill)}
        >
          {actionLabel ?? t('skills.discover.install')}
        </Button>
      </div>
    </div>
  );
});

export function SkillSearch({ onInstall, actionLabel }: SkillSearchProps) {
  const { t } = useTranslation();
  const [query, setQuery] = useState('');
  const [results, setResults] = useState<DiscoverSkillSummary[] | 'error' | null>(null);
  const pending = query.length >= 2 && results === null;

  useEffect(() => {
    if (!pending) return;
    let cancelled = false;
    const timer = setTimeout(async () => {
      try {
        const data = await searchDiscoverSkills(query);
        if (!cancelled) setResults(data);
      } catch {
        if (!cancelled) setResults('error');
      }
    }, 300);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [pending, query]);

  return (
    <div className="flex flex-col h-full">
      {/* 搜索框 */}
      <div className="relative mb-3 shrink-0">
        <Search className="pointer-events-none absolute left-3 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" aria-hidden="true" />
        <Input
          type="search"
          name="online-skill-search"
          autoComplete="off"
          spellCheck={false}
          aria-label={t('skills.discover.searchPlaceholder')}
          placeholder={t('skills.discover.searchPlaceholder')}
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            setResults(null);
          }}
          className="h-9 pl-9"
        />
      </div>

      {/* 结果区域 */}
      <div className="min-h-0 flex-1 overflow-auto overscroll-contain rounded-md border bg-background">
        {/* 初始提示 */}
        {query.length < 2 ? (
          <div className="flex items-center justify-center h-32 text-sm text-muted-foreground">
            {t('skills.discover.minCharsHint')}
          </div>
        ) : results === null ? (
          /* 加载中骨架屏 */
          <div className="space-y-3 p-3">
            {Array.from({ length: 4 }).map((_, i) => (
              <div key={i} className="flex items-center justify-between py-2">
                <div className="space-y-2">
                  <Skeleton className="h-4 w-40" />
                  <Skeleton className="h-3 w-24" />
                </div>
                <Skeleton className="h-8 w-16" />
              </div>
            ))}
          </div>
        ) : results === 'error' ? (
          /* 错误状态 */
          <div className="flex flex-col items-center justify-center h-32 gap-3">
            <div className="flex items-center gap-2 text-sm text-destructive">
              <AlertCircle className="h-4 w-4" />
              {t('skills.discover.error')}
            </div>
            <Button variant="outline" size="sm" onClick={() => setResults(null)}>
              {t('skills.discover.retry')}
            </Button>
          </div>
        ) : results.length === 0 ? (
          /* 空结果 */
          <div className="flex flex-col items-center justify-center h-32 text-sm text-muted-foreground">
            <p>{t('skills.discover.noResults')}</p>
            <p className="text-xs mt-1">{t('skills.discover.noResultsHint')}</p>
          </div>
        ) : (
          <div>
            {results.map((skill) => (
              <SearchResultItem
                key={skill.detailUrl}
                skill={skill}
                onInstall={onInstall}
                actionLabel={actionLabel}
                t={t}
              />
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
