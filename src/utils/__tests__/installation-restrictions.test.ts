import { createInstance } from 'i18next';
import { describe, expect, it } from 'vitest';
import zh from '@/i18n/locales/zh-CN.json';
import en from '@/i18n/locales/en.json';
import { formatMutationError } from '@/lib/mutation-results';
import { formatAppError } from '../format-app-error';
import { parseInstallError } from '../parse-install-error';

describe('installation restriction feedback', () => {
  it.each([
    ['installedSkillContentWrite', '当前无法覆盖或更新此 Skill。', 'This Skill cannot be overwritten or updated right now.'],
    ['installedSkillCopy', '当前无法将此 Skill 复制到其他项目。', 'This Skill cannot be copied to other projects right now.'],
  ])('explains %s consistently in previews and operation results', async (capability, chinese, english) => {
    const i18n = createInstance();
    await i18n.init({ resources: { 'zh-CN': { translation: zh }, en: { translation: en } }, lng: 'zh-CN' });
    for (const [language, expected] of [['zh-CN', chinese], ['en', english]]) {
      const t = i18n.getFixedT(language);
      const error = { kind: 'capabilityUnavailable' as const, data: { capability, path: null } };
      expect(formatAppError(error, t)).toBe(expected);
      expect(parseInstallError(error, t)).toEqual({ message: expected });
      expect(formatMutationError({
        code: 'capabilityUnavailable', parameters: { capability }, field: null,
        severity: 'error', retryable: false, technicalDetails: null,
        environment: null, context: null, unitId: null, recoveryResourceId: null, displayPaths: [],
      }, t)).toBe(expected);
    }
  });
});
