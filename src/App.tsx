import { lazy, Suspense, useEffect, useRef, useState } from 'react';
import {
  createBrowserRouter,
  Route,
  RouterProvider,
  Routes,
  useLocation,
} from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { toast } from 'sonner';
import { Toaster } from '@/components/ui/sonner';
import { TooltipProvider } from '@/components/ui/tooltip';
import { useUpdaterStore } from '@/stores/updater';
import { WindowLifecycleProvider } from '@/lifecycle/WindowLifecycleProvider';
import { UnsavedChangesProvider } from '@/lifecycle/UnsavedChangesProvider';

const MainLayout = lazy(() => import('@/layouts/MainLayout'));
const SkillsPage = lazy(() => import('@/pages/SkillsPage').then((module) => ({ default: module.SkillsPage })));
const LibraryPage = lazy(() => import('@/pages/LibraryPage').then((module) => ({ default: module.LibraryPage })));
const DiscoverPage = lazy(() => import('@/pages/DiscoverPage').then((module) => ({ default: module.DiscoverPage })));
const SettingsPage = lazy(() => import('@/pages/SettingsPage').then((module) => ({ default: module.SettingsPage })));
const WizardPage = lazy(() => import('@/pages/WizardPage').then((module) => ({ default: module.WizardPage })));
const UpdateDialog = lazy(() => import('@/components/update-dialog').then(module => ({ default: module.UpdateDialog })));

function UpdateDialogHost({ open }: { open: boolean }) {
  // 首次打开后保留弹窗根节点，让 Radix 完成关闭动画和焦点恢复。
  const [mounted, setMounted] = useState(open);
  if (open && !mounted) setMounted(true);
  if (!mounted) return null;
  return <Suspense fallback={null}><UpdateDialog open={open} /></Suspense>;
}

// advanced-init-once: 防止 Strict Mode 双调用
let didInit = false;

function RouteFallback() {
  const { t } = useTranslation();
  return (
    <div role="status" aria-live="polite" className="flex h-full items-center justify-center text-sm text-muted-foreground">
      {t('common.loading')}
    </div>
  );
}

function ApplicationShell() {
  const { t } = useTranslation();
  const { pathname } = useLocation();
  const isInstallWizard = pathname === '/wizard';
  const status = useUpdaterStore((state) => state.status);
  const newVersion = useUpdaterStore((state) => state.newVersion);
  const lastCheckOrigin = useUpdaterStore((state) => state.lastCheckOrigin);
  const dialogVisible = useUpdaterStore((state) => state.dialogVisible);
  const checkForUpdate = useUpdaterStore((state) => state.checkForUpdate);
  const showDialog = useUpdaterStore((state) => state.showDialog);
  const shouldAutoCheck = useUpdaterStore((state) => state.shouldAutoCheck);
  const notifiedVersionRef = useRef<string | null>(null);

  // advanced-init-once: 启动时静默检查更新，guard 防止 Strict Mode 双调用
  useEffect(() => {
    if (didInit || isInstallWizard) return;
    didInit = true;
    if (shouldAutoCheck()) {
      void checkForUpdate({ silent: true });
    }
  }, [isInstallWizard]); // eslint-disable-line react-hooks/exhaustive-deps

  // 启动静默检查发现新版本时，发一条非阻塞通知（主入口保留在标题栏）
  useEffect(() => {
    if (
      isInstallWizard
      || status !== 'available'
      || lastCheckOrigin !== 'auto'
      || dialogVisible
      || !newVersion
      || notifiedVersionRef.current === newVersion
    ) {
      return;
    }
    notifiedVersionRef.current = newVersion;
    toast.info(t('settings.update.availableBannerTitle', { version: newVersion }), {
      action: {
        label: t('settings.update.viewUpdate'),
        onClick: () => showDialog(),
      },
    });
  }, [dialogVisible, isInstallWizard, lastCheckOrigin, newVersion, showDialog, status, t]);

  // 仅在弹窗未展开且为手动检查或后台安装失败时弹 error toast，避免重复报错或打扰离线启动
  useEffect(() => {
    if (status === 'error') {
      const updater = useUpdaterStore.getState();
      if (
        updater.error
        && !updater.dialogVisible
        && (updater.failedOperation === 'install' || updater.lastCheckOrigin === 'manual')
      ) {
        toast.error(t(
          updater.failedOperation === 'install'
            ? 'settings.update.installError'
            : 'settings.update.checkError',
        ));
      }
    }
  }, [status, t]);

  const showUpdateDialog = !isInstallWizard && dialogVisible
    && ['available', 'downloading', 'cancelling', 'installing', 'ready', 'error'].includes(status);

  return (
    <UnsavedChangesProvider>
      <WindowLifecycleProvider>
        <TooltipProvider>
          <Routes>
            {/* 向导窗口路由 — 独立布局，无 Header，必须在通配符之前 */}
            <Route path="/wizard" element={(
              <Suspense fallback={<RouteFallback />}>
                <WizardPage />
              </Suspense>
            )} />

            {/* 主窗口路由 — Layout Route 包裹 */}
            <Route element={(
              <Suspense fallback={<RouteFallback />}>
                <MainLayout />
              </Suspense>
            )}>
              <Route path="/" element={<SkillsPage />} />
              <Route path="/libraries" element={<LibraryPage />} />
              <Route path="/discover" element={<DiscoverPage />} />
              <Route path="/settings" element={<SettingsPage />} />
            </Route>
          </Routes>
          {!isInstallWizard ? <UpdateDialogHost open={showUpdateDialog} /> : null}
          <Toaster />
        </TooltipProvider>
      </WindowLifecycleProvider>
    </UnsavedChangesProvider>
  );
}

const appRouter = createBrowserRouter([{
  path: '*',
  element: <ApplicationShell />,
}]);

function App() {
  return <RouterProvider router={appRouter} />;
}

export default App;
