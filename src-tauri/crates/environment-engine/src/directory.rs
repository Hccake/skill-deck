use std::fmt;
use std::path::PathBuf;

use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use icu_properties::CodePointMapData;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

/// 新安装与记录分组使用同一命名规则。混合名称优先保留已有的 ASCII 拼写。
pub fn skill_directory_name(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.is_ascii() {
        return ascii_directory_name(&lower);
    }
    let normalized = lower.nfc().collect::<String>();
    let ascii = ascii_directory_name(&normalized);
    if normalized.bytes().any(|c| c.is_ascii_alphanumeric()) {
        return ascii;
    }
    let categories = CodePointMapData::<GeneralCategory>::new();
    let mut cleaned = String::new();
    for ch in normalized.chars() {
        let category = categories.get(ch);
        if GeneralCategoryGroup::Letter.contains(category)
            || GeneralCategoryGroup::Number.contains(category)
        {
            cleaned.push(ch);
        } else if !cleaned.is_empty() && !cleaned.ends_with('-') {
            cleaned.push(if GeneralCategoryGroup::Mark.contains(category) {
                ch
            } else {
                '-'
            });
        }
    }
    if cleaned.len() > 255 {
        let end = cleaned
            .grapheme_indices(true)
            .take_while(|(pos, _)| *pos <= 255)
            .last()
            .map_or(0, |(pos, _)| pos);
        cleaned.truncate(end);
    }
    if cleaned.is_empty() {
        ascii
    } else {
        cleaned.trim_end_matches('-').to_owned()
    }
}

/// 旧版 Skill 目录和 Eve 子 Agent 标识使用相同的 ASCII 规则，不做 Unicode 规范化。
pub fn legacy_directory_name(name: &str) -> String {
    ascii_directory_name(&name.to_lowercase())
}

fn ascii_directory_name(lower: &str) -> String {
    let mut result = String::new();
    for c in lower.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_') {
            result.push(c);
        } else if !result.ends_with('-') {
            result.push('-');
        }
    }
    let trimmed = result.trim_matches(['.', '-']);
    if trimmed.is_empty() {
        "unnamed-skill".to_owned()
    } else {
        trimmed[..trimmed.len().min(255)].to_owned()
    }
}

pub fn plain_descendant_directory(
    root: &std::path::Path,
    relative: &std::path::Path,
) -> std::io::Result<PathBuf> {
    if !root.is_absolute()
        || relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut path = root.to_path_buf();
    for component in std::iter::once(None).chain(relative.components().map(Some)) {
        if let Some(component) = component {
            path.push(component);
        }
        let metadata = std::fs::symlink_metadata(&path)?;
        #[cfg(windows)]
        let is_link = {
            use std::os::windows::fs::MetadataExt;
            metadata.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let is_link = metadata.file_type().is_symlink();
        if is_link {
            return Err(std::io::ErrorKind::Unsupported.into());
        }
        if !metadata.is_dir() {
            return Err(std::io::ErrorKind::NotADirectory.into());
        }
    }
    Ok(path)
}

pub fn size_no_follow(root: &std::path::Path) -> std::io::Result<u64> {
    let mut pending = vec![root.to_path_buf()];
    let mut total = 0_u64;
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path)?;
        #[cfg(windows)]
        let is_link = {
            use std::os::windows::fs::MetadataExt;
            metadata.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let is_link = metadata.file_type().is_symlink();
        total = total.saturating_add(metadata.len());
        if metadata.is_dir() && !is_link {
            for entry in std::fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(total)
}

#[cfg(target_os = "linux")]
use std::fs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryCountRequest {
    pub paths: Vec<PathBuf>,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryCountFact {
    pub path: PathBuf,
    pub observed_count: Option<u32>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryCountResponse {
    pub facts: Vec<DirectoryCountFact>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryListRequest {
    pub path: PathBuf,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryListResponse {
    pub names: Vec<PathBuf>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryCountError {
    UnsupportedPlatform,
    InvalidRequest,
    Cancelled,
}

impl fmt::Display for DirectoryCountError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                formatter.write_str("Linux directory count is unavailable")
            }
            Self::InvalidRequest => formatter.write_str("invalid bounded directory count request"),
            Self::Cancelled => formatter.write_str("directory count was cancelled"),
        }
    }
}

impl std::error::Error for DirectoryCountError {}

pub fn count_entries(
    request: &DirectoryCountRequest,
) -> Result<DirectoryCountResponse, DirectoryCountError> {
    count_entries_with_cancel(request, || false)
}

pub fn list_child_directories(
    request: &DirectoryListRequest,
) -> Result<DirectoryListResponse, DirectoryCountError> {
    list_child_directories_with_cancel(request, || false)
}

pub fn list_child_directories_with_cancel<F>(
    request: &DirectoryListRequest,
    is_cancelled: F,
) -> Result<DirectoryListResponse, DirectoryCountError>
where
    F: Fn() -> bool,
{
    if !request.path.is_absolute() || request.limit == 0 {
        return Err(DirectoryCountError::InvalidRequest);
    }
    list_platform(request, &is_cancelled)
}

#[cfg(not(target_os = "linux"))]
fn list_platform(
    _request: &DirectoryListRequest,
    _is_cancelled: &impl Fn() -> bool,
) -> Result<DirectoryListResponse, DirectoryCountError> {
    Err(DirectoryCountError::UnsupportedPlatform)
}

#[cfg(target_os = "linux")]
fn list_platform(
    request: &DirectoryListRequest,
    is_cancelled: &impl Fn() -> bool,
) -> Result<DirectoryListResponse, DirectoryCountError> {
    let mut names = match fs::read_dir(&request.path) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .map(|entry| PathBuf::from(entry.file_name()))
            .collect::<Vec<_>>(),
        Err(_) => Vec::new(),
    };
    if is_cancelled() {
        return Err(DirectoryCountError::Cancelled);
    }
    names.sort();
    let truncated = names.len() > request.limit as usize;
    names.truncate(request.limit as usize);
    Ok(DirectoryListResponse { names, truncated })
}

pub fn count_entries_with_cancel<F>(
    request: &DirectoryCountRequest,
    is_cancelled: F,
) -> Result<DirectoryCountResponse, DirectoryCountError>
where
    F: Fn() -> bool,
{
    if request.paths.is_empty()
        || request.limit == 0
        || request.paths.iter().any(|path| !path.is_absolute())
    {
        return Err(DirectoryCountError::InvalidRequest);
    }
    count_platform(request, &is_cancelled)
}

#[cfg(not(target_os = "linux"))]
fn count_platform(
    _request: &DirectoryCountRequest,
    _is_cancelled: &impl Fn() -> bool,
) -> Result<DirectoryCountResponse, DirectoryCountError> {
    Err(DirectoryCountError::UnsupportedPlatform)
}

#[cfg(target_os = "linux")]
fn count_platform(
    request: &DirectoryCountRequest,
    is_cancelled: &impl Fn() -> bool,
) -> Result<DirectoryCountResponse, DirectoryCountError> {
    let mut facts = Vec::with_capacity(request.paths.len());
    for path in &request.paths {
        if is_cancelled() {
            return Err(DirectoryCountError::Cancelled);
        }
        let observed = fs::read_dir(path).ok().and_then(|entries| {
            let mut count = 0u32;
            for entry in entries.take(request.limit as usize + 1) {
                if is_cancelled() || entry.is_err() {
                    return None;
                }
                count += 1;
            }
            Some((count.min(request.limit), count > request.limit))
        });
        facts.push(DirectoryCountFact {
            path: path.clone(),
            observed_count: observed.map(|(count, _)| count),
            truncated: observed.is_some_and(|(_, truncated)| truncated),
        });
    }
    Ok(DirectoryCountResponse { facts })
}

#[cfg(test)]
mod tests {
    use super::skill_directory_name;

    #[test]
    fn multilingual_names_match_cli_folders() {
        for (original, expected) in [
            ("代码审查", "代码审查"),
            ("文档生成", "文档生成"),
            ("代码审查-v2", "v2"),
            ("__中文__", "中文"),
            ("__🤗__", "__-__"),
            ("🤗", "unnamed-skill"),
            ("\u{301}日—\u{301}本語", "日-本語"),
            ("É", "é"),
            ("e\u{301}", "é"),
            ("СЛОВО", "слово"),
            ("CE:Review", "ce-review"),
        ] {
            assert_eq!(skill_directory_name(original), expected, "{original}");
        }
        let prefix = "名".repeat(84);
        assert_eq!(
            skill_directory_name(&format!("{prefix}汉文")),
            format!("{prefix}汉")
        );
        assert_eq!(skill_directory_name(&format!("{prefix}कि")), prefix);
    }
}
