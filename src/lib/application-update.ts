import { openUrl } from '@tauri-apps/plugin-opener';

export const APPLICATION_REPO_URL = 'https://github.com/hccake/skill-deck';

export function buildReleaseNotesUrl(version?: string | null): string {
  return version
    ? `${APPLICATION_REPO_URL}/releases/tag/v${version}`
    : `${APPLICATION_REPO_URL}/releases/latest`;
}

export async function openExternalUrl(url: string): Promise<void> {
  try {
    await openUrl(url);
  } catch {
    window.open(url, '_blank', 'noopener,noreferrer');
  }
}

export function formatBinaryBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

export function formatPublishedDate(epochMs: number | null, language: string): string | null {
  if (!epochMs) return null;
  try {
    return new Intl.DateTimeFormat(language, { dateStyle: 'medium' }).format(epochMs);
  } catch {
    return null;
  }
}
