use std::path::Path;

use environment_engine::payload::{compute_payload_root_hash, read_installed_entries};

use crate::environment::content_manifest::{ContentManifest, ContentManifestHash};
use crate::environment::native::content_manifest::read_directory;
use crate::environment::native::tree::{inspect_entry_no_follow, project_target, NativeEntryKind};
use crate::environment::planning::ResolvedTargetFact;
use crate::error::AppError;

/// 目录清单对应本次观察。旧记录还要按原始名称、文件长度和执行位核对完整快照。
pub(super) struct NativeMemberGuard<'a> {
    pub target: &'a ResolvedTargetFact,
    pub manifest: &'a ContentManifestHash,
    pub recorded: &'a str,
}

impl NativeMemberGuard<'_> {
    pub fn verify_original(&self, path: &Path) -> Result<(), AppError> {
        let projection = project_target(path, self.target.key.backend.clone())?;
        if projection.key != self.target.key || projection.fingerprint != self.target.fingerprint {
            return Err(AppError::StaleTarget);
        }
        if self.recorded != self.manifest.as_str() {
            self.verify_legacy(path)?;
        }
        Ok(())
    }

    /// 在提交库文档前复核实际移入事务的目录，防止暂存期间发生的替换或编辑。
    pub fn verify_backup(&self, path: &Path) -> Result<(), AppError> {
        let entry = inspect_entry_no_follow(path)?;
        if entry.kind != NativeEntryKind::Directory || entry.fingerprint != self.target.fingerprint
        {
            return Err(AppError::StaleTarget);
        }
        if self.recorded != self.manifest.as_str() {
            self.verify_legacy(path)
        } else if read_directory(path)?.hash() == self.manifest {
            Ok(())
        } else {
            Err(AppError::StaleTarget)
        }
    }

    fn verify_legacy(&self, path: &Path) -> Result<(), AppError> {
        let entries = read_installed_entries(path).map_err(|_| AppError::StaleTarget)?;
        if compute_payload_root_hash(&entries) != self.recorded
            || ContentManifest::from_payload(&entries, &self.target.key.backend)?.hash()
                != self.manifest
        {
            return Err(AppError::StaleTarget);
        }
        Ok(())
    }
}
