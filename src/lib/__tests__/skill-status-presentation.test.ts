import { describe, expect, it, vi } from 'vitest';
import { skillStatusPresentation, updateCheckFailureKey } from '../skill-status-presentation';
import { resolveUpdateStatusLabelI18nKey } from '@/stores/skills-utils';
import i18n from '@/i18n';

vi.unmock('@/i18n');

describe('Skill status presentation', () => {
  it('allows reacquisition when a project hash conflicts with its declared format', () => {
    const status = skillStatusPresentation({ source: 'owner/repo', updateReason: 'inconsistentContentBaseline', canRunUpdate: true });
    expect(status.reacquire).toBe(true);
    expect(status.sourceHintKey).toBe('skills.updateHint.inconsistentContentBaseline');
  });

  it('keeps downloaded content neutral and out of failed-check summaries', () => {
    const skill = { source: 'downloads.example', sourceType: 'download', canCheckForUpdates: false, canCheckAutomatically: false, canRunUpdate: false, updateReason: 'download-source', hasUpdate: true };
    const presentation = skillStatusPresentation(skill);
    expect(presentation.local).toBe(false);
    expect(presentation.notice).toBeNull();
    expect(presentation.available).toBe(false);
    expect(presentation.sourceLabel).toBe('downloads.example');
    expect(presentation.sourceHintKey).toBe('skills.updateHint.downloadSource');
    expect(resolveUpdateStatusLabelI18nKey(skill)).toBeNull();
    expect(skillStatusPresentation({ ...skill, source: '' }).notice).toBeNull();
  });
  it('treats package content as a dependency rather than a missing or failed remote source', () => {
    const presentation = skillStatusPresentation({ source: '@example/tools', updateReason: 'dependency-source' });
    expect(presentation.packageSource).toBe(true);
    expect(presentation.local).toBe(false);
    expect(presentation.notice).toBeNull();
    expect(resolveUpdateStatusLabelI18nKey({ canCheckForUpdates: false, canRunUpdate: false, updateReason: 'dependency-source' })).toBeNull();
  });
  it('uses failure-specific feedback without suggesting retries for authentication or unknown errors', () => {
    expect(updateCheckFailureKey({ kind: 'gitNetworkError', data: { message: 'offline' } })).toBe('skills.checkUpdatesNetworkFailed');
    expect(updateCheckFailureKey({ kind: 'gitAuthFailed', data: { message: 'denied' } })).toBe('skills.checkUpdatesAccessFailed');
    expect(updateCheckFailureKey({ kind: 'custom', data: { message: 'unknown' } })).toBe('skills.checkUpdatesFailed');
    expect(updateCheckFailureKey({ skills: [], sources: [] })).toBe('skills.checkUpdatesFailed');
  });

  it('uses a neutral fallback for mixed failures in one batch', () => {
    const source = { source: 'owner/repo', requestedRef: null, resolvedRef: null, refRevision: null, checkedAtEpochMs: null,
      expiresAtEpochMs: null, freshness: 'unavailable' as const, lastAttempt: null };
    expect(updateCheckFailureKey({ skills: [], sources: [
      { ...source, error: { kind: 'gitNetworkError', data: { message: 'offline' } } },
      { ...source, error: { kind: 'gitAuthFailed', data: { message: 'denied' } } },
    ] })).toBe('skills.checkUpdatesFailed');
    expect(updateCheckFailureKey({
      skills: [{ name: 'unknown', source: 'other/repo', sourceKey: 'other', hasUpdate: false, status: 'cannotCheck',
        capability: { canRunUpdate: true, canCheckForUpdates: true, canCheckAutomatically: true, reason: null }, reason: 'upstreamUnavailable',
        gitRef: null, sourceUrl: null, skillPath: null, freshness: 'unavailable' }],
      sources: [{ ...source, sourceKey: 'known', error: { kind: 'gitNetworkError', data: { message: 'offline' } } }],
    })).toBe('skills.checkUpdatesFailed');
  });
  it('identifies local content from its source, not update capability alone', () => {
    expect(skillStatusPresentation({ source: '/work/toolkit', updateReason: 'local-source' }).local).toBe(true);
    expect(skillStatusPresentation({ source: '/work/toolkit', sourceType: 'local' }).local).toBe(true);
    expect(skillStatusPresentation({ source: null, sourceUrl: null }).local).toBe(true);
    expect(skillStatusPresentation({ source: 'owner/repo', canCheckForUpdates: false }).local).toBe(false);
    expect(skillStatusPresentation({ source: null, updateReason: 'missingSource' }).local).toBe(false);
    const invalidMember = skillStatusPresentation({ source: '', sourceType: '' });
    expect(invalidMember.local).toBe(false);
    expect(invalidMember.notice?.labelKey).toBe('skills.card.sourceIncomplete');
  });

  it('keeps a known update visible without displaying a transient check error', () => {
    const presentation = skillStatusPresentation({ source: 'owner/repo', hasUpdate: true, updateStatus: 'updateAvailable',
      updateError: { kind: 'gitNetworkError', data: { message: 'connection failed' } },
    });
    expect(presentation.available).toBe(true);
    expect(presentation.notice).toBeNull();
    expect(skillStatusPresentation({ source: 'owner/repo' }).available).toBe(false);
  });

  it('shows the installation record restriction on a maintained download', () => {
    const result = skillStatusPresentation({ sourceType: 'download', source: 'downloads.example', canRunUpdate: false, canCheckForUpdates: true, updateReason: 'unsupportedInstallationMetadata' });
    expect(result.sourceHintKey).toBe('skills.updateHint.unsupportedInstallationMetadata');
  });

  it.each([
    { canCheckForUpdates: true, zh: '当前无法更新此 Skill。', en: 'This Skill cannot be updated right now.' },
    { canCheckForUpdates: false, zh: '当前无法检查或更新此 Skill。', en: 'Updates cannot be checked or applied for this Skill right now.' },
  ])('describes available operations when checking is $canCheckForUpdates', ({ canCheckForUpdates, zh, en }) => {
    const capability = { canCheckForUpdates, canCheckAutomatically: canCheckForUpdates, canRunUpdate: false, reason: 'unsupportedInstallationMetadata' as const };
    for (const input of [
      { source: 'owner/repo', canCheckForUpdates, canRunUpdate: false, updateReason: capability.reason },
      { source: 'owner/repo', updateCapability: capability },
    ]) {
      const status = skillStatusPresentation(input);
      expect(i18n.getFixedT('zh-CN')(status.sourceHintKey!)).toBe(zh);
      expect(i18n.getFixedT('en')(status.sourceHintKey!)).toBe(en);
      expect(status.notice).toBeNull();
      expect(status.reacquire).toBe(false);
    }
  });

  it('uses the latest check capability when describing an update restriction', () => {
    const status = skillStatusPresentation({ source: 'owner/repo', canCheckForUpdates: true, canRunUpdate: false }, {
      name: 'demo', source: 'owner/repo', sourceKey: null, hasUpdate: false, status: 'cannotCheck',
      capability: { canRunUpdate: false, canCheckForUpdates: false, canCheckAutomatically: false, reason: 'unsupportedInstallationMetadata' },
      reason: 'unsupportedInstallationMetadata', gitRef: null, sourceUrl: null, skillPath: null, freshness: 'unavailable',
    });
    expect(i18n.getFixedT('zh-CN')(status.sourceHintKey!)).toBe('当前无法检查或更新此 Skill。');
  });

  it('keeps source problems distinct from ordinary local content and network failures', () => {
    expect(skillStatusPresentation({ updateReason: 'missingSource' }).notice?.labelKey).toBe('skills.card.sourceIncomplete');
    expect(skillStatusPresentation({ source: 'downloads.example', sourceType: 'download', canRunUpdate: false, updateReason: 'missingSource' }).notice?.labelKey).toBe('skills.card.sourceIncomplete');
    expect(skillStatusPresentation({ source: 'owner/repo', hasUpdate: true, updateStatus: 'deletedUpstream' }).available).toBe(false);
    expect(skillStatusPresentation({ source: 'owner/repo', updateStatus: 'deletedUpstream' }).notice?.labelKey).toBe('skills.card.sourceMissingUpstream');
    expect(skillStatusPresentation({ source: 'owner/repo', updateError: { kind: 'gitAuthFailed', data: { message: 'denied' } } }).notice?.labelKey).toBe('skills.updateEvidence.failure.authenticationRequired');
    expect(skillStatusPresentation({ source: 'owner/repo', updateError: { kind: 'gitRefNotFound', data: { refName: 'main' } } }).notice?.labelKey).toBe('skills.updateEvidence.failure.refNotFound');
  });

  it('explains missing comparison information on demand without another status label', () => {
    const presentation = skillStatusPresentation({ source: 'owner/repo', updateReason: 'missingRemoteHash', canRunUpdate: true });
    expect(presentation.notice).toBeNull();
    expect(presentation.sourceHintKey).toBe('skills.updateHint.missingRemoteHashCanUpdate');
    expect(presentation.available).toBe(false);
  });
});
