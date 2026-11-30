/* @vitest-environment jsdom */

import '@/test-utils';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { TooltipProvider } from '@/components/ui/tooltip';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { useUpdaterStore } from '@/stores/updater';
import { UpdateStatusControl } from '../UpdateStatusControl';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string, params?: Record<string, unknown>) =>
      params ? `${key}:${JSON.stringify(params)}` : key,
  }),
}));

const renderWithTooltip = (ui: React.ReactNode) => render(ui, { wrapper: TooltipProvider });

describe('UpdateStatusControl', () => {
  const showDialog = vi.fn();

  beforeEach(() => {
    vi.clearAllMocks();
    useUpdaterStore.setState({
      status: 'idle',
      newVersion: null,
      releaseNotes: null,
      publishedAtEpochMs: null,
      downloadProgress: 0,
      downloadedBytes: 0,
      totalBytes: null,
      error: null,
      lastCheckTime: null,
      lastCheckOrigin: null,
      dialogVisible: false,
      failedOperation: null,
      showDialog,
    });
  });

  it('renders nothing while idle or checking', () => {
    const { container, rerender } = renderWithTooltip(<UpdateStatusControl />);
    expect(container.innerHTML).toBe('');

    act(() => {
      useUpdaterStore.setState({ status: 'checking' });
    });
    rerender(<UpdateStatusControl />);
    expect(container.innerHTML).toBe('');
  });

  it('renders an unobtrusive indicator for available updates and opens the dialog on click', () => {
    useUpdaterStore.setState({ status: 'available', newVersion: '1.9.0' });
    renderWithTooltip(<UpdateStatusControl />);

    const button = screen.getByRole('button', { name: /settings\.update\.viewUpdatePrompt/ });
    expect(button.className).toContain('rounded-md');
    expect(button.className).not.toContain('bg-primary/10');
    fireEvent.click(button);
    expect(showDialog).toHaveBeenCalledTimes(1);
  });

  it('renders live progress while downloading in the background', () => {
    useUpdaterStore.setState({
      status: 'downloading',
      newVersion: '1.9.0',
      downloadProgress: 42,
      totalBytes: 1000,
    });
    renderWithTooltip(<UpdateStatusControl />);

    const button = screen.getByRole('button');
    expect(button.textContent).toContain('42%');
    fireEvent.click(button);
    expect(showDialog).toHaveBeenCalledTimes(1);
  });

  it('renders a ready-to-restart entry when installation finishes', () => {
    useUpdaterStore.setState({ status: 'ready', newVersion: '1.9.0' });
    renderWithTooltip(<UpdateStatusControl />);

    const button = screen.getByRole('button', { name: /settings\.update\.restartReadyShort/ });
    fireEvent.click(button);
    expect(showDialog).toHaveBeenCalledTimes(1);
  });
});
