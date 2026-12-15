/* @vitest-environment jsdom */

import { act, renderHook, waitFor } from '@testing-library/react';
import { describe, expect, it, vi, beforeEach } from 'vitest';
import { useWindowMaximized } from '../useWindowMaximized';

let resizeCallback: (() => void) | undefined;

const mockAppWindow = {
  isMaximized: vi.fn().mockResolvedValue(false),
  onResized: vi.fn().mockImplementation((cb: () => void) => {
    resizeCallback = cb;
    return Promise.resolve(vi.fn());
  }),
};

vi.mock('@tauri-apps/api/webviewWindow', () => ({
  getCurrentWebviewWindow: () => mockAppWindow,
}));

describe('useWindowMaximized', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    resizeCallback = undefined;
    mockAppWindow.isMaximized.mockResolvedValue(false);
  });

  it('avoids native queries and resize listeners when the system draws the window', () => {
    renderHook(() => useWindowMaximized(false));
    expect(mockAppWindow.isMaximized).not.toHaveBeenCalled();
    expect(mockAppWindow.onResized).not.toHaveBeenCalled();
  });

  it('initializes with false and updates after query resolves', async () => {
    mockAppWindow.isMaximized.mockResolvedValue(true);
    const { result } = renderHook(() => useWindowMaximized(true));

    await waitFor(() => {
      expect(result.current).toBe(true);
    });
  });

  it('ignores a delayed initial query after a newer resize result', async () => {
    let finish!: (value: boolean) => void;
    mockAppWindow.isMaximized.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
      .mockResolvedValueOnce(true);
    const { result } = renderHook(() => useWindowMaximized(true));
    await act(async () => resizeCallback?.());
    expect(result.current).toBe(true);
    await act(async () => finish(false));
    expect(result.current).toBe(true);
  });

  it('updates state when onResized fires', async () => {
    mockAppWindow.isMaximized.mockResolvedValue(false);
    const { result } = renderHook(() => useWindowMaximized(true));

    await waitFor(() => {
      expect(result.current).toBe(false);
    });

    mockAppWindow.isMaximized.mockResolvedValue(true);
    resizeCallback?.();

    await waitFor(() => {
      expect(result.current).toBe(true);
    });
  });
});
