/* @vitest-environment jsdom */

import '@/test-utils';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { useUpdaterStore } from '@/stores/updater';
import { UpdateDialog } from '../update-dialog';
import { useInstallWizardSessionStore } from '@/stores/install-wizard-session';

const mocks = vi.hoisted(() => ({
  openUrl: vi.fn().mockResolvedValue(undefined),
  getVersion: vi.fn().mockResolvedValue('1.8.0'),
  navigate: vi.fn(),
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, params?: Record<string, unknown>) =>
      params ? `${key}:${JSON.stringify(params)}` : key,
    i18n: { language: 'zh-CN' },
  }),
}));

vi.mock('react-router-dom', async () => {
  const actual = await vi.importActual<typeof import('react-router-dom')>('react-router-dom');
  return {
    ...actual,
    useNavigate: () => mocks.navigate,
  };
});

vi.mock('@tauri-apps/api/app', () => ({
  getVersion: () => mocks.getVersion(),
}));

vi.mock('@tauri-apps/plugin-opener', () => ({
  openUrl: (url: string) => mocks.openUrl(url),
}));

vi.mock('@/lifecycle/useWindowLifecycle', () => ({
  useWindowLifecycle: () => ({ requestAction: vi.fn() }),
}));

vi.mock('@/hooks/useTauriApi', () => ({
  checkApplicationUpdate: vi.fn(),
  downloadAndInstallApplicationUpdate: vi.fn(),
  cancelApplicationUpdateDownload: vi.fn(),
}));

describe('UpdateDialog', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useInstallWizardSessionStore.setState({ revision: 0, active: false, loading: false });
    useUpdaterStore.setState({
      status: 'error',
      newVersion: '2.0.0',
      releaseNotes: null,
      publishedAtEpochMs: null,
      downloadProgress: 37,
      downloadedBytes: 37,
      totalBytes: 100,
      error: {
        kind: 'executionFailed',
        data: { message: 'private backend diagnostic' },
      },
      failedOperation: 'install',
      lastCheckTime: null,
      lastCheckOrigin: 'manual',
      dialogVisible: true,
    });
  });

  const renderDialog = async () => {
    const view = render(<MemoryRouter><UpdateDialog open /></MemoryRouter>);
    await waitFor(() => expect(mocks.getVersion).toHaveBeenCalled());
    await waitFor(() => expect(screen.getByText('v1.8.0')).toBeTruthy());
    return view;
  };

  it('renders an accessible stable error with recovery actions without exposing diagnostics', async () => {
    const retry = vi.fn().mockResolvedValue(undefined);
    useUpdaterStore.setState({
      retry,
      publishedAtEpochMs: 1_786_320_000_000,
    });
    await renderDialog();

    expect(screen.getByText('settings.update.errorDescription')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toContain('settings.update.installError');
    expect(screen.queryByText('private backend diagnostic')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'settings.update.retry' }));
    expect(retry).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: 'settings.update.openProxySettings' }));
    expect(mocks.navigate).toHaveBeenCalledWith('/settings?section=proxy');
  });

  it('announces Backend-owned download progress with byte size details', async () => {
    const cancelDownload = vi.fn().mockResolvedValue(undefined);
    useUpdaterStore.setState({
      status: 'downloading',
      error: null,
      downloadedBytes: 10 * 1024 * 1024,
      totalBytes: 20 * 1024 * 1024,
      downloadProgress: 50,
      cancelDownload,
    });
    await renderDialog();

    expect(screen.getByRole('status').getAttribute('aria-live')).toBe('polite');
    expect(screen.getByRole('progressbar').getAttribute('aria-valuenow')).toBe('50');
    expect(screen.getByText(/10(\.0)? MiB \/ 20(\.0)? MiB/)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'settings.update.cancelDownload' }));
    expect(cancelDownload).toHaveBeenCalledTimes(1);
  });

  it('renders indeterminate progress when totalBytes is unknown', async () => {
    useUpdaterStore.setState({
      status: 'downloading',
      error: null,
      downloadedBytes: 5 * 1024 * 1024,
      totalBytes: null,
      downloadProgress: 0,
    });
    await renderDialog();

    expect(screen.getByRole('progressbar').getAttribute('data-indeterminate')).toBe('true');
    expect(screen.getByText(/5(\.0)? MiB/)).toBeTruthy();
  });

  it('shows version transition, changelog sections, and release links when available', async () => {
    useUpdaterStore.setState({
      status: 'available',
      newVersion: '2.0.0',
      publishedAtEpochMs: 1_786_320_000_000,
      releaseNotes: '### Added\n\n- **New Filter** — Filter skills by `source`.\n',
      error: null,
      failedOperation: null,
    });

    await renderDialog();

    expect(screen.getByText('v2.0.0')).toBeTruthy();
    await waitFor(() => expect(screen.getByText('New Filter')).toBeTruthy());
    expect(screen.getByText('source')).toBeTruthy();
    expect(screen.getByTestId('update-dialog-body').className).toContain('overflow-y-auto');

    fireEvent.click(screen.getByRole('button', { name: /settings\.update\.viewOnGithub/ }));
    expect(mocks.openUrl).toHaveBeenCalledWith('https://github.com/hccake/skill-deck/releases/tag/v2.0.0');
  });

  it('blocks update installation and restart with an explanation while the wizard is open', async () => {
    useInstallWizardSessionStore.setState({ revision: 1, active: true });
    useUpdaterStore.setState({ status: 'available', error: null, failedOperation: null });
    const view = await renderDialog();
    expect((screen.getByRole('button', { name: 'settings.update.updateNow' }) as HTMLButtonElement).disabled)
      .toBe(true);
    expect(screen.getByText('settings.update.blockedByWizard')).toBeTruthy();

    view.unmount();
    useUpdaterStore.setState({ status: 'ready' });
    await renderDialog();
    expect((screen.getByRole('button', { name: 'settings.update.restartNow' }) as HTMLButtonElement).disabled)
      .toBe(true);
    expect(screen.getByText('settings.update.blockedByWizard')).toBeTruthy();
  });
});
