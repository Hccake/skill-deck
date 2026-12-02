import { createInstance } from 'i18next';
import { describe, expect, it } from 'vitest';
import type { ErrorReport } from '@/bindings';
import zh from '@/i18n/locales/zh-CN.json';
import en from '@/i18n/locales/en.json';
import { formatMutationError } from '@/lib/mutation-results';
import { formatAppError } from '../format-app-error';

describe('document write error guidance', () => {
  it.each([
    ['zh-CN', 'documentNotWritable', '写入权限'],
    ['en', 'documentNotWritable', 'write permission'],
    ['zh-CN', 'documentNotRegular', '链接'],
    ['en', 'documentNotRegular', 'link'],
    ['zh-CN', 'installationRecordsInvalid', '安装记录'],
    ['en', 'installationRecordsInvalid', 'Installation records'],
  ])('explains %s %s consistently in dialogs and batch results', async (language, capability, guidance) => {
    const i18n = createInstance();
    await i18n.init({ lng: language, interpolation: { escapeValue: false }, resources: { 'zh-CN': { translation: zh }, en: { translation: en } } });
    const path = '/project/skills-lock.json';
    const translate = i18n.getFixedT(language);
    const direct = formatAppError({ kind: 'capabilityUnavailable', data: { capability, path } }, translate);
    const report: ErrorReport = {
      code: 'capabilityUnavailable', parameters: { capability, path }, field: null,
      severity: 'error', retryable: false, technicalDetails: 'private diagnostics',
      environment: null, context: null, unitId: 'demo', recoveryResourceId: null, displayPaths: [],
    };
    const batch = formatMutationError(report, translate);
    expect(direct).toContain(guidance);
    expect(direct).toContain(path);
    expect(batch).toBe(direct);
  });
});
