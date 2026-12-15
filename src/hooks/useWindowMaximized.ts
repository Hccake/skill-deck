import { useEffect, useState } from 'react';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';

export function useWindowMaximized(enabled: boolean): boolean {
  const [isMaximized, setIsMaximized] = useState(false);

  useEffect(() => {
    if (!enabled) return;
    try {
      const appWindow = getCurrentWebviewWindow();
      let unlisten: (() => void) | undefined;
      let active = true;

      let revision = 0;
      const refresh = () => {
        const request = ++revision;
        void appWindow.isMaximized().then((max) => {
          if (active && request === revision) setIsMaximized(max);
        }).catch(() => {});
      };

      refresh();
      void appWindow.onResized(refresh).then((stop) => {
        if (active) unlisten = stop;
        else stop();
      }).catch(() => {});

      return () => {
        active = false;
        unlisten?.();
      };
    } catch {
      return;
    }
  }, [enabled]);

  return isMaximized;
}
