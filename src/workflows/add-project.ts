import { open } from '@tauri-apps/plugin-dialog';
import { toast } from 'sonner';
import type { TFunction } from 'i18next';
import type { ProjectWorkspaceView } from '@/hooks/useProjectWorkspace';

export async function addProjectFromDialog(
  add: ProjectWorkspaceView['add'],
  t: TFunction,
  section: 'context' | 'settings',
) {
  try {
    const path = await open({ directory: true, multiple: false, title: t(`${section}.addProject`) });
    if (!path || typeof path !== 'string') return;
    const result = await add(path);
    if (result.status === 'failed') {
      toast.error(t(result.error.kind === 'projectMatchesEnvironmentHome'
        ? 'settings.projectHomeConflict'
        : `${section}.addProjectError`));
    }
  } catch (error) {
    console.error('Failed to add project:', error);
    toast.error(t(`${section}.addProjectError`));
  }
}
