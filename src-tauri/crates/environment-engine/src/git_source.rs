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

/// 解释完整的 `git submodule status --recursive` 输出。空格前缀表示提交匹配；
/// 未初始化（-）、提交不匹配（+）、冲突（U）及无法解释的行均不能用于内容准备。
pub fn submodules_complete(output: &str) -> bool {
    output.lines().all(|line| {
        let Some(record) = line.strip_prefix(' ') else {
            return false;
        };
        let Some((revision, path)) = record.split_once(' ') else {
            return false;
        };
        matches!(revision.len(), 40 | 64)
            && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !path.trim().is_empty()
    })
}
