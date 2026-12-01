import type { TFunction } from 'i18next';
import type { AppError } from '@/bindings';

const MAX_GIT_ERROR_DETAILS_CHARS = 2_000;

function summarizeGitErrorDetails(message: string): string {
  if (message.length <= MAX_GIT_ERROR_DETAILS_CHARS) return message;
  const prefixLength = 500;
  const suffixLength = MAX_GIT_ERROR_DETAILS_CHARS - prefixLength - 5;
  return `${message.slice(0, prefixLength)}\n...\n${message.slice(-suffixLength)}`;
}

/**
 * 将 AppError 格式化为用户可读的字符串（用于 SourceStep 等简单错误展示）
 */
export function formatAppError(error: AppError, t: TFunction): string {
  switch (error.kind) {
    case 'custom':
      return error.data.message;
    case 'noSkillsFound':
      return t('addSkill.source.error.noSkills');
    case 'gitTimeout':
      return t('addSkill.source.error.timeout', {
        timeout: error.data.timeoutSecs,
      });
    case 'gitAuthFailed':
      return t('addSkill.source.error.auth');
    case 'gitRepoNotFound':
      return t('addSkill.source.error.notFound');
    case 'gitRefNotFound':
      return t('addSkill.source.error.refNotFound');
    case 'gitCommitUnavailable':
      return t('addSkill.source.error.commitUnavailable', { commit: error.data.commit });
    case 'gitCloneFailed':
      return t('addSkill.source.error.gitFailed', {
        details: summarizeGitErrorDetails(error.data.message),
      });
    case 'gitNetworkError':
    case 'gitHubApiError':
      // GitHubApiError 主要在 update 流程出现 (检查 skill folder hash 时),
      // install 路径基本走不到。此处仅为 exhaustive match 兜底,统一归到 network 文案。
      return t('addSkill.source.error.network');
    case 'invalidSource':
      return t('addSkill.source.error.invalidSource', { value: error.data.value });
    case 'sourceAcquisitionFailed':
      return t('addSkill.source.error.acquisitionFailed', {
        wellKnownReason: t(`addSkill.source.error.acquisitionReason.${error.data.wellKnownReason}`),
        downloadReason: t(`addSkill.source.error.acquisitionReason.${error.data.downloadReason}`),
      });
    case 'wellKnownSourceFailed':
      return t(`addSkill.source.error.acquisitionReason.${error.data.reason}`);
    case 'wellKnownScopeNotFound':
      return t('addSkill.source.error.scopeNotFound', {
        scopePath: error.data.scopePath,
        rootUrl: error.data.rootUrl,
      });
    case 'directDownloadFailed':
      return t(`addSkill.source.error.downloadFailure.${error.data.reason}`);
    case 'downloadRateLimited':
      return t('addSkill.source.error.downloadRateLimited');
    case 'directDownloadConflict':
      return t('addSkill.source.error.downloadConflict', { target: error.data.target });
    case 'invalidProxySettings':
      return t(`settings.proxy.errors.${error.data.code}`);
    case 'discoveryRequestFailed':
      return t('skills.discover.error');
    case 'invalidAgent':
      return t('addSkill.error.invalidAgent', { agent: error.data.agent });
    case 'agentSelectionInvalid':
      return t(`agentSelection.error.${error.data.reason}`);
    case 'pathNotFound':
      return t('addSkill.error.pathNotFound', { path: error.data.path });
    case 'directDownloadRedirectConfirmationRequired':
      return t('addSkill.error.redirectConfirmationRequired', { host: error.data.host });
    case 'mutationBusy':
      return t('addSkill.error.mutationBusy');
    case 'installWizardActive':
      return t('addSkill.error.installWizardActive');
    case 'installWizardSessionUnavailable':
      return t('addSkill.error.installWizardSessionUnavailable');
    case 'applicationTerminating':
      return t('addSkill.error.applicationTerminating');
    case 'wslIntegrationBusy': {
      const messageKey = {
        mutation: 'settings.general.wslBusyMutation',
        lifecycle: 'settings.general.wslBusyLifecycle',
        installWizard: 'settings.general.wslBusyInstallWizard',
        wslOperation: 'settings.general.wslBusyOperation',
      }[error.data.reason];
      return t(messageKey);
    }
    case 'mutationCancelled':
      return t('addSkill.error.mutationCancelled');
    case 'environmentDiscoveryFailed':
      return t('addSkill.error.environmentDiscoveryFailed');
    case 'wslCommandTimedOut':
      return t('addSkill.error.wslCommandTimedOut');
    case 'wslOutputLimitExceeded':
      return t('addSkill.error.wslOutputLimitExceeded', {
        stream: error.data.stream,
        limit: error.data.limit,
      });
    case 'wslCommandFailed':
      return t('addSkill.error.wslCommandFailed', {
        exitCode: error.data.exitCode ?? t('common.unknown'),
      });
    case 'environmentUnavailable':
      return t('addSkill.error.environmentUnavailable');
    case 'storageMappingUnsupported':
      return t('addSkill.error.storageMappingUnsupported', {
        path: error.data.path,
      });
    case 'projectMigrationFailed':
      return error.data.message;
    case 'projectMatchesEnvironmentHome':
      return t('settings.projectHomeConflict');
    case 'configurationReadOnly':
      return t('addSkill.error.configurationReadOnly');
    case 'payloadStorageRequiresCleanup':
      return t('addSkill.error.payloadStorageRequiresCleanup');
    case 'validation':
      return error.data.message;
    case 'payloadSessionExpired':
    case 'staleContext':
    case 'staleRegistry':
    case 'staleEnvironment':
    case 'stalePayload':
    case 'staleTarget':
    case 'staleAgentRuntime':
      return t('addSkill.error.staleState');
    case 'storageUnsupported':
    case 'unsafePath':
    case 'unsafeSourceLink':
      return t('addSkill.error.storageUnsupported');
    case 'capabilityUnavailable':
      if (error.data.capability === 'installedSkillContentWrite' || error.data.capability === 'installedSkillCopy') return t(`mutation.result.errors.${error.data.capability}`);
      if (error.data.capability === 'dependencyContentTarget') return t('mutation.result.errors.dependencyContentTarget', { path: error.data.path });
      if (error.data.capability === 'libraryContentTarget') return t('mutation.result.errors.libraryContentTarget', { path: error.data.path });
      if (error.data.capability === 'installedSkillFormat') return t('mutation.result.errors.installedSkillFormat', { path: error.data.path });
      if (error.data.capability === 'sharedSkillLinkSource') return t('mutation.result.errors.sharedSkillLinkSource', { path: error.data.path });
      if (error.data.capability === 'eveSingleFile') return t('mutation.result.errors.eveSingleFile', { path: error.data.path });
      if (error.data.capability === 'installedSkillSourceAmbiguous') return t('mutation.result.errors.installedSkillSourceAmbiguous', { path: error.data.path });
      if (error.data.capability === 'sourceDirectoryLinks') return t('addSkill.source.error.acquisitionReason.directoryLinksUnsupported');
      if (error.data.capability === 'sourceSessionCapacity') return t('mutation.result.errors.sourceContentCapacity');
      if (error.data.capability === 'payloadSessionCapacity') return t('mutation.result.errors.preparedContentCapacity');
      if (error.kind === 'capabilityUnavailable'
        && (error.data.capability === 'runtimeMaintenancePending'
          || error.data.capability === 'runtimeMaintenanceFailed')) {
        return t('addSkill.error.runtimeMaintenance');
      }
      return t('addSkill.error.storageUnsupported');
    case 'selfCopy':
      return t('addSkill.error.selfCopy');
    case 'libraryReferenceConflict':
      return t('libraries.referenceConflict', { count: error.data.usages.length });
    case 'skillPlacementTargetConflict':
      return t('mutation.result.errors.skillPlacementTargetConflict', {
        skillName: error.data.skillName,
        targetPath: error.data.targetPath,
        targetKind: t(`mutation.result.targetKinds.${error.data.targetKind}`),
      });
    case 'upstreamSkillNameChanged':
      return t('libraries.updateStatus.nameChangeBlocked');
    case 'upstreamSkillDeleted':
      return t('libraries.updateStatus.deletedUpstream');
    case 'upstreamSkillAmbiguous':
      return t('mutation.result.errors.upstreamSkillAmbiguous');
    case 'configurationWriteUnconfirmed':
      return t('mutation.result.errors.configurationWriteUnconfirmed');
    case 'executionFailed':
    case 'restoreFailed':
    case 'recoveryRequired':
    case 'configurationCorrupted':
      return error.data.message;
    case 'libraryRecoveryIncomplete':
      return t('libraries.recoveryIncomplete');
    case 'lockConflict': {
      const { target } = error.data;
      return target.kind === 'skill'
        ? t('addSkill.error.lockConflict', { skill: target.skillName })
        : t('addSkill.error.agentDefaultsConflict');
    }
    case 'io':
    case 'yaml':
    case 'json':
    case 'invalidSkillMd':
    case 'path':
      return error.data.message;
    default: {
      const _exhaustive: never = error;
      void _exhaustive;
      return t('addSkill.error.unknown');
    }
  }
}
