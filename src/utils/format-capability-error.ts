type Translate = (key: string, parameters?: Partial<Record<string, string>>) => string;

/** 普通错误和批量结果共用的操作限制说明；未识别时由调用方处理。 */
export function formatCapabilityError(
  capability: string,
  path: string | null | undefined,
  t: Translate,
): string | undefined {
  switch (capability) {
    case 'documentNotWritable':
    case 'documentNotRegular':
    case 'installationRecordsInvalid':
    case 'dependencyContentTarget':
    case 'libraryContentTarget':
    case 'retiredMemberUnverified':
    case 'installedSkillFormat':
    case 'sharedSkillLinkSource':
    case 'eveSingleFile':
    case 'installedSkillSourceAmbiguous':
      return t(`mutation.result.errors.${capability}`, { path: path ?? undefined });
    case 'eveInstallationRecordRequired':
    case 'installedSkillContentWrite':
    case 'installedSkillCopy':
      return t(`mutation.result.errors.${capability}`);
    case 'sourceDirectoryLinks':
      return t('addSkill.source.error.acquisitionReason.directoryLinksUnsupported');
    case 'gitSourceUrlInvalid':
    case 'gitSourceRefInvalid':
    case 'sourceSubmodulesIncomplete':
      return t(`addSkill.source.error.acquisitionReason.${capability}`);
    case 'sourceSessionCapacity':
      return t('mutation.result.errors.sourceContentCapacity');
    case 'payloadSessionCapacity':
      return t('mutation.result.errors.preparedContentCapacity');
    default:
      return undefined;
  }
}
