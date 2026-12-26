import { createInstance } from 'i18next';
import { describe, expect, it } from 'vitest';
import type { AppError, ErrorReport } from '@/bindings';
import zh from '@/i18n/locales/zh-CN.json';
import en from '@/i18n/locales/en.json';
import { formatMutationError } from '@/lib/mutation-results';
import { parseInstallError } from '../parse-install-error';
import { formatAppError } from '../format-app-error';

describe('installation directory conflicts', () => {
  it.each([
    ['zh-CN', false, '只选择一个'],
    ['zh-CN', true, '核对安装位置'],
    ['en', false, 'Select only one'],
    ['en', true, 'Check the installation locations'],
  ] as const)('explains %s conflicts with an existing record: %s', async (language, existing, action) => {
    const i18n = createInstance();
    await i18n.init({ lng: language, resources: { 'zh-CN': { translation: zh }, en: { translation: en } } });
    const t = i18n.getFixedT(language);
    const names = { skillName: '代码审查-v2', otherName: '文档生成-v2', directory: 'v2' };
    const error: AppError = { kind: 'skillDirectoryConflict', data: { ...names, existing } };
    const report: ErrorReport = {
      code: 'skillDirectoryConflict', parameters: { ...names, existing: String(existing) },
      field: null, severity: 'error', retryable: false, technicalDetails: null, environment: null,
      context: null, unitId: null, recoveryResourceId: null, displayPaths: [],
    };
    const message = formatAppError(error, t);
    expect(message).toContain(action);
    expect(message).toContain(names.skillName);
    expect(message).toContain(names.otherName);
    expect(message).toContain(names.directory);
    expect(parseInstallError(error, t).message).toBe(message);
    expect(formatMutationError(report, t)).toBe(message);
  });
});
