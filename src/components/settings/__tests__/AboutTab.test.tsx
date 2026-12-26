/* @vitest-environment jsdom */

import '@/test-utils';
import { fireEvent, render, screen } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { useUpdaterStore } from '@/stores/updater';
import { AboutTab } from '../AboutTab';

vi.mock('../../../../package.json', () => ({ devDependencies: { skills: '1.2.3-test' } }));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));

vi.mock('@tauri-apps/api/app', () => ({
  getVersion: vi.fn(() => new Promise(() => {})),
}));

vi.mock('@/lifecycle/useWindowLifecycle', () => ({
  useWindowLifecycle: () => ({ requestAction: vi.fn() }),
}));

describe('AboutTab updater actions', () => {
  const checkForUpdate = vi.fn().mockResolvedValue(undefined);
  const showDialog = vi.fn();

  beforeEach(() => {
    vi.clearAllMocks();
    useUpdaterStore.setState({
      status: 'idle',
      newVersion: null,
      releaseNotes: null,
      downloadProgress: 0,
      downloadedBytes: 0,
      totalBytes: null,
      error: null,
      failedOperation: null,
      lastCheckTime: null,
      dialogVisible: false,
      checkForUpdate,
      showDialog,
    });
  });

  it('reopens a hidden install failure so the same version can be retried', () => {
    useUpdaterStore.setState({
      status: 'error',
      newVersion: '2.0.0',
      failedOperation: 'install',
      error: { kind: 'custom', data: { message: 'install failed' } },
    });

    render(<AboutTab />);
    fireEvent.click(screen.getByRole('button', { name: 'settings.update.viewUpdate' }));

    expect(showDialog).toHaveBeenCalledTimes(1);
    expect(checkForUpdate).not.toHaveBeenCalled();
    expect(screen.getByText('settings.update.installError')).toBeTruthy();
  });

  it('keeps a failed update check on the check-again path', () => {
    useUpdaterStore.setState({
      status: 'error',
      failedOperation: 'check',
      error: { kind: 'custom', data: { message: 'check failed' } },
    });

    render(<AboutTab />);
    fireEvent.click(screen.getByRole('button', { name: 'settings.update.checkForUpdates' }));

    expect(checkForUpdate).toHaveBeenCalledTimes(1);
    expect(showDialog).not.toHaveBeenCalled();
  });

  it('shows the third-party skills CLI reference version without squeezing card icons', () => {
    render(<AboutTab />);

    expect(screen.getByText('settings.links.cliReferenceVersion v1.2.3-test')).toBeTruthy();
    const cliLink = screen.getByRole('link', { name: /settings\.links\.vercelSkills/ });
    expect(cliLink.className).toContain('min-h-24');
    expect(cliLink.className).not.toContain(' sm:h-[104px]');
    expect(cliLink.querySelector('div')?.className).toContain('shrink-0');
  });

  it.each([null, 'available', 'failed'] as const)('does not claim the app is current for a %s result', (lastCheckResult) => {
    useUpdaterStore.setState({ lastCheckResult, lastCheckTime: Date.now() - 120_000 });
    render(<AboutTab />);
    expect(screen.queryByText('settings.update.upToDate')).toBeNull();
    expect(screen.getByText(/settings.update.lastChecked/)).toBeTruthy();
  });

  it('displays relative last checked time when up to date', () => {
    useUpdaterStore.setState({
      status: 'idle',
      lastCheckTime: Date.now() - 120_000,
      lastCheckResult: 'upToDate',
    });

    render(<AboutTab />);
    expect(screen.getByText('settings.update.upToDate')).toBeTruthy();

    expect(screen.getByText(/settings\.update\.lastChecked/)).toBeTruthy();
  });
});
