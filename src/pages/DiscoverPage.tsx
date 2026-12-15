import { getReadingReturn } from '@/lib/translation/navigation';
import { useMemo, useCallback, useState, useEffect, useRef, useLayoutEffect } from 'react';
import { useGroupRef, type Layout } from 'react-resizable-panels';
import { useLayoutStore } from '@/stores/layout';
import { SKILLS_LIST_MIN_WIDTH, SKILL_DETAIL_MIN_WIDTH } from '@/lib/skills-layout';
import { useTranslation } from 'react-i18next';
import { useShallow } from 'zustand/react/shallow';
import { canReuseSkillSnapshot, useSkillsDataStore, type ContextSkillSnapshot } from '@/stores/skills-data';
import { useWorkspaceContextStore } from '@/stores/workspace-context';
import { contextKey, globalContext } from '@/lib/context';
import { useProjectWorkspace } from '@/hooks/useProjectWorkspace';
import { useSkillDialogStore } from '@/stores/skill-dialog';
import { DiscoverListPanel } from '@/components/skills/discover/DiscoverListPanel';
import { DiscoverDetailPanel } from '@/components/skills/discover/DiscoverDetailPanel';
import '@/components/skills/discover/Discover.css';
import { Compass } from 'lucide-react';
import type { DiscoverSkillSummary, DiscoverTab } from '@/lib/discover/types';
import { getSkillInstallLocations } from '@/lib/discover-utils';
import { ResizablePanelGroup, ResizablePanel, ResizableHandle } from '@/components/ui/resizable';
import type { SkillLocationRef } from '@/bindings';

const EMPTY_SNAPSHOT: ContextSkillSnapshot = {
  skills: [],
  agents: [],
  pathExists: true,
  loading: false,
  error: null,
  requestId: 0,
};

export function DiscoverPage() {
  const { t } = useTranslation();
  const shellRef = useRef<HTMLDivElement>(null);
  const groupRef = useGroupRef();
  const separatorRef = useRef<HTMLDivElement>(null);
  const preferredWidth = useLayoutStore(state => state.discoverListWidth);
  const saveWidth = useLayoutStore(state => state.setDiscoverListWidth);
  const [availableWidth, setAvailableWidth] = useState(window.innerWidth - 6);
  const pendingLayout = useRef(true);
  const userResizing = useRef(false);
  const listWidth = Math.max(SKILLS_LIST_MIN_WIDTH, Math.min(
    preferredWidth ?? Math.min(320, availableWidth * 0.3), availableWidth - SKILL_DETAIL_MIN_WIDTH,
  ));

  useLayoutEffect(() => {
    const root = shellRef.current;
    if (!root) return;
    const measure = () => {
      const width = root.getBoundingClientRect().width;
      if (width > 0) setAvailableWidth(width - (separatorRef.current?.getBoundingClientRect().width ?? 6));
    };
    const observer = new ResizeObserver(measure);
    observer.observe(root);
    measure();
    return () => observer.disconnect();
  }, []);

  const applyLayout = useCallback(() => {
    const group = groupRef.current;
    if (!pendingLayout.current || !group || availableWidth <= 0 || Object.keys(group.getLayout()).length !== 2) return;
    pendingLayout.current = false;
    userResizing.current = false;
    const percentage = listWidth / availableWidth * 100;
    const applied = group.setLayout({ 'discover-list-fixed': percentage, 'discover-detail-fixed': 100 - percentage });
    pendingLayout.current = Math.abs(applied['discover-list-fixed'] - percentage) > 0.01;
  }, [availableWidth, groupRef, listWidth]);

  useLayoutEffect(() => {
    pendingLayout.current = true;
    applyLayout();
  }, [applyLayout]);

  const rememberLayout = (layout: Layout) => {
    if (!userResizing.current || pendingLayout.current) return;
    userResizing.current = false;
    saveWidth(layout['discover-list-fixed'] / 100 * availableWidth);
  };
  const selectedContext = useWorkspaceContextStore((state) => state.selectedContext);
  const { projects } = useProjectWorkspace(selectedContext.environment);
  const globalSkillContext = useMemo(
    () => globalContext(selectedContext.environment),
    [selectedContext.environment],
  );
  const projectContexts = useMemo<SkillLocationRef[]>(() => projects.map((project) => ({
    environment: selectedContext.environment,
    scope: { scope: 'project', project_id: project.binding.id },
  })), [projects, selectedContext.environment]);
  const projectContextKeys = useMemo(
    () => projectContexts.map(contextKey),
    [projectContexts],
  );
  const globalSnapshot = useSkillsDataStore((state) => (
    state.snapshots[contextKey(globalSkillContext)] ?? EMPTY_SNAPSHOT
  ));
  const projectSnapshots = useSkillsDataStore(useShallow((state) => (
    projectContextKeys.map((key) => state.snapshots[key] ?? EMPTY_SNAPSHOT)
  )));
  const refreshContext = useSkillsDataStore((state) => state.refreshContext);
  const openAddWithPrefill = useSkillDialogStore((s) => s.openAddWithPrefill);

  const [activeTab, setActiveTab] = useState<DiscoverTab>('popular');
  const [selectedSkill, setSelectedSkill] = useState<DiscoverSkillSummary | null>(() => getReadingReturn()?.discoverSkill ?? null);

  const previousLocations = useRef(new Set<string>());
  useEffect(() => {
    // 首次进入和新增位置需要刷新。项目目录重新发布时，复用仍有效的读取结果。
    const locations = new Set<string>();
    for (const context of [globalSkillContext, ...projectContexts]) {
      const key = contextKey(context);
      locations.add(key);
      const snapshot = useSkillsDataStore.getState().snapshots[key];
      if (snapshot?.loading || (previousLocations.current.has(key) && canReuseSkillSnapshot(snapshot))) continue;
      void refreshContext(context);
    }
    previousLocations.current = locations;
  }, [globalSkillContext, projectContexts, refreshContext]);

  const installedSkillLocations = useMemo(() => {
    const map = new Map<string, string[]>();
    const addEntry = (key: string, location: string) => {
      const existing = map.get(key);
      if (existing) {
        if (!existing.includes(location)) existing.push(location);
      } else {
        map.set(key, [location]);
      }
    };
    for (const skill of globalSnapshot.skills) {
      addEntry(`${skill.source ?? ''}::${skill.name}`, 'global');
    }
    for (let index = 0; index < projects.length; index += 1) {
      const projectPath = projects[index].binding.nativePath;
      for (const skill of projectSnapshots[index]?.skills ?? []) {
        addEntry(`${skill.source ?? ''}::${skill.name}`, projectPath);
      }
    }
    return map;
  }, [globalSnapshot.skills, projectSnapshots, projects]);

  const handleInstall = useCallback((skill: DiscoverSkillSummary) => {
    openAddWithPrefill({
      source: skill.source,
      skillName: skill.name,
    }, selectedContext);
  }, [openAddWithPrefill, selectedContext]);

  const closeDetail = () => {
    const root = shellRef.current;
    const entries = Array.from(root?.querySelectorAll<HTMLButtonElement>('button[data-skill-open]') ?? []);
    const target = entries.find(entry => entry.dataset.skillItem === selectedSkill?.detailUrl)
      ?? entries.find(entry => entry.tabIndex === 0)
      ?? entries[0]
      ?? root?.querySelector<HTMLInputElement>('input[data-skill-search]');
    setSelectedSkill(null);
    target?.focus({ preventScroll: true });
    target?.scrollIntoView?.({ block: 'nearest', inline: 'nearest' });
  };

  const installLocations = selectedSkill
    ? getSkillInstallLocations(installedSkillLocations, selectedSkill)
    : [];

  return (
    <div ref={shellRef} className="flex-1 min-w-0 flex flex-col h-full overflow-hidden bg-background"
      onKeyDown={(event) => {
        if (event.key !== 'Escape' || event.defaultPrevented || event.nativeEvent.isComposing || event.keyCode === 229 || !selectedSkill) return;
        if (!(event.target instanceof Element) || !event.currentTarget.contains(event.target)
          || event.target.closest('[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]')) return;
        event.preventDefault();
        event.stopPropagation();
        closeDetail();
      }}
    >
      <ResizablePanelGroup
        id="discover-page-layout-fixed"
        groupRef={groupRef}
        onLayoutChange={applyLayout}
        onLayoutChanged={rememberLayout}
        onPointerDownCapture={event => {
          userResizing.current = event.defaultPrevented && document.activeElement === separatorRef.current;
        }}
        orientation="horizontal"
        className="h-full"
      >
        <ResizablePanel
          id="discover-list-fixed"
          defaultSize={listWidth}
          minSize={SKILLS_LIST_MIN_WIDTH}
          onResize={applyLayout}
          className="border-r min-w-0"
        >
          <div className="h-full w-full min-w-0 flex flex-col overflow-hidden">
            <DiscoverListPanel
              installedSkillLocations={installedSkillLocations}
              onSelect={setSelectedSkill}
              selectedDetailUrl={selectedSkill?.detailUrl}
              activeTab={activeTab}
              onTabChange={setActiveTab}
            />
          </div>
        </ResizablePanel>

        <ResizableHandle
          id="discover-detail-resize"
          elementRef={separatorRef}
          aria-label={t('skills.resizePanels')}
          onKeyDownCapture={event => {
            if (['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) userResizing.current = true;
          }}
          className="relative w-1.5 bg-border/40 hover:bg-primary/50 transition-colors z-50 after:absolute after:inset-y-0 after:-left-2 after:-right-2 after:cursor-col-resize" />

        <ResizablePanel
          id="discover-detail-fixed"
          minSize={SKILL_DETAIL_MIN_WIDTH}
          className="bg-surface relative min-w-0"
        >
          {selectedSkill ? (
            <DiscoverDetailPanel
              key={selectedSkill.detailUrl}
              skill={selectedSkill}
              installLocations={installLocations}
              onClose={closeDetail}
              onInstall={handleInstall}
            />
          ) : (
            <div className="h-full min-w-0 flex flex-col items-center justify-center text-muted-foreground p-8 fading-in">
              <div className="relative mb-6">
                <div className="absolute inset-0 bg-primary/20 blur-xl rounded-full" />
                <Compass className="h-16 w-16 relative text-primary/80 z-10 animate-bounce-subtle" />
              </div>
              <h3 className="text-lg font-heading font-medium tracking-tight text-foreground/80">
                  {t('skills.discover.emptyTitle')}
              </h3>
              <p className="text-sm mt-2 text-center max-w-sm leading-relaxed text-muted-foreground/80">
                  {t('skills.discover.emptyDescription')}
              </p>
            </div>
          )}
        </ResizablePanel>
      </ResizablePanelGroup>
    </div>
  );
}
