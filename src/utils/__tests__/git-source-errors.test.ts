import { createInstance } from 'i18next';
import { describe, expect, it } from 'vitest';
import type { ErrorReport } from '@/bindings';
import zh from '@/i18n/locales/zh-CN.json';
import en from '@/i18n/locales/en.json';
import { formatMutationError } from '@/lib/mutation-results';
import { formatAppError } from '../format-app-error';

describe('Git source error guidance', () => {
  it.each([
    ['zh-CN', 'gitSourceUrlInvalid', '仓库地址无效'],
    ['en', 'gitSourceUrlInvalid', 'repository address is invalid'],
    ['zh-CN', 'gitSourceRefInvalid', '分支、标签或提交信息无效'],
    ['en', 'gitSourceRefInvalid', 'branch, tag, or commit is invalid'],
    ['zh-CN', 'sourceSubmodulesIncomplete', '请在本地获取完整仓库'],
    ['en', 'sourceSubmodulesIncomplete', 'Fetch the complete repository locally'],
  ])('explains %s %s without exposing credentials', async (language, capability, guidance) => {
    const i18n = createInstance();
    await i18n.init({ lng: language, interpolation: { escapeValue: false }, resources: { 'zh-CN': { translation: zh }, en: { translation: en } } });
    const translate = i18n.getFixedT(language);
    const path = 'https://private-token@host.test/repo';
    const direct = formatAppError({ kind: 'capabilityUnavailable', data: { capability, path } }, translate);
    const report: ErrorReport = {
      code: 'capabilityUnavailable', parameters: { capability, path }, field: null,
      severity: 'error', retryable: false, technicalDetails: 'private diagnostics',
      environment: null, context: null, unitId: 'demo', recoveryResourceId: null, displayPaths: [],
    };
    expect(direct).toContain(guidance);
    expect(direct).not.toContain('private');
    expect(formatMutationError(report, translate)).toBe(direct);
  });
});
