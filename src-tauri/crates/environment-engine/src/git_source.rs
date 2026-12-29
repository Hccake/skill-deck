//! Native 与 Worker 共用的 Git 输入和内容完整性规则。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitSourceInputError {
    Url,
    Reference,
}

/// 校验原始参数及实际传给 clone 的引用值，不保存或返回认证信息。
pub fn validate_git_source(url: &str, reference: Option<&str>) -> Result<(), GitSourceInputError> {
    if !safe_argument(url) {
        return Err(GitSourceInputError::Url);
    }
    if reference.is_some_and(|value| {
        !safe_argument(value) || !safe_argument(crate::git_ref::clone_branch(value))
    }) {
        return Err(GitSourceInputError::Reference);
    }
    Ok(())
}

fn safe_argument(value: &str) -> bool {
    !value.trim().is_empty()
        && !value.starts_with('-')
        && !value.bytes().any(|byte| byte.is_ascii_control())
}

/// Git 输出中的路径相对于仓库根目录，未初始化的子模块在工作树中是空目录。
#[derive(Debug, Default, Clone)]
pub struct IncompleteSubmodules(Vec<std::path::PathBuf>);

impl IncompleteSubmodules {
    pub fn inspect(root: &std::path::Path, output: &str) -> Option<Self> {
        let mut paths = Vec::new();
        for line in output.lines() {
            let (status, record) = line.split_at_checked(1)?;
            let (revision, relative) = record.split_once(' ')?;
            if !matches!(revision.len(), 40 | 64)
                || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
                || relative.trim().is_empty()
            {
                return None;
            }
            // 只有未初始化的条目有可直接定位的路径。冲突、提交不匹配及未知输出仍暂停整个来源。
            match status {
                " " => continue,
                "-" if !relative.contains('\u{fffd}') => {}
                _ => return None,
            }
            let path =
                crate::directory::plain_descendant_directory(root, std::path::Path::new(relative))
                    .ok()?;
            paths.push(path.canonicalize().ok()?);
        }
        Some(Self(paths))
    }

    pub fn affects(&self, directory: &std::path::Path) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let Ok(physical) = directory.canonicalize() else {
            return true;
        };
        self.0
            .iter()
            .any(|module| module.starts_with(&physical) || physical.starts_with(module))
    }
}
