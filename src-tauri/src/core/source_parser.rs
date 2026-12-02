//! 来源解析模块
//!
//! 支持的来源格式：
//! - GitHub shorthand: owner/repo
//! - GitHub + 子路径: owner/repo/path
//! - GitHub + @skill: owner/repo@skill-name
//! - GitHub 前缀简写: github:owner/repo
//! - GitLab 前缀简写: gitlab:owner/repo
//! - GitHub URL: https://github.com/owner/repo
//! - GitHub URL + 分支: https://github.com/owner/repo/tree/branch/path
//! - GitLab URL: https://gitlab.com/group/repo
//! - GitLab URL + 分支: https://gitlab.com/group/repo/-/tree/branch/path
//! - Azure Repos clone 或带 path/version 参数的页面 URL
//! - 本地路径: ./path, /abs/path, C:\path
//! - Well-known: https://example.com (fallback)
//! - Git URL: git@github.com:owner/repo.git (fallback)

use crate::error::AppError;
use crate::models::{ParsedSource, SourceType};
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;
use url::Url;

/// Source 别名映射
/// 对应 CLI: source-parser.ts SOURCE_ALIASES
const SOURCE_ALIASES: &[(&str, &str)] = &[
    ("coinbase/agentWallet", "coinbase/agentic-wallet-skills"),
    ("vercel-labs/vercel-skills", "vercel-labs/agent-skills"),
];

/// 解析 source 别名
fn resolve_alias(source: &str) -> String {
    SOURCE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == source)
        .map(|(_, target)| target.to_string())
        .unwrap_or_else(|| source.to_string())
}

/// Fragment ref 解析结果
struct FragmentRefResult {
    /// 去除 #fragment 后的输入
    input_without_fragment: String,
    /// 提取的 git ref（分支/tag）
    git_ref: Option<String>,
    /// 提取的 skill filter（#ref@skill 中的 skill 部分）
    skill_filter: Option<String>,
}

// Lazy regex patterns for looks_like_git_source
static GITHUB_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/[^/]+/[^/]+(?:\.git)?(?:/(?:tree|blob)/[^/]+(?:/.*)?)?/?$").unwrap()
});
static GITLAB_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/.+?/[^/]+(?:\.git)?(?:/-/tree/[^/]+(?:/.*)?)?/?$").unwrap());
static GIT_URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\.git(?:$|\?|/)").unwrap());
static SHORTHAND_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^/]+/[^/]+(?:/(.+)|@(.+))?$").unwrap());

/// 判断输入是否看起来像 git 来源（用于决定是否提取 #fragment 作为分支引用）
/// 只有 git-like 来源才应将 # 后的内容解释为分支 ref
fn looks_like_git_source(input: &str) -> bool {
    // 前缀检查
    if input.starts_with("github:")
        || input.starts_with("gitlab:")
        || input.starts_with("git@")
        || input.starts_with("ssh://")
    {
        return true;
    }
    // HTTP(S) URL
    if let Ok(parsed) = Url::parse(input) {
        if is_hosted_artifact_url(&parsed) {
            return false;
        }
        let host = parsed.host_str().unwrap_or("");
        let path = parsed.path();
        if path.split('/').any(|segment| segment == "_git") {
            return true;
        }
        if host == "github.com" || host == "www.github.com" {
            return GITHUB_PATH_RE.is_match(path);
        }
        if mirrored_repo_path(path).is_some() {
            return true;
        }
        if is_gitlab_url(&parsed) {
            return GITLAB_PATH_RE.is_match(path);
        }
        // 通用 .git URL
        if GIT_URL_RE.is_match(input) {
            return true;
        }
    }
    // GitHub shorthand: owner/repo（不含冒号，不以 . 或 / 开头）
    !input.contains(':')
        && !input.starts_with('.')
        && !input.starts_with('/')
        && SHORTHAND_RE.is_match(input)
}

/// 从输入字符串中提取 #fragment 部分作为 git ref
/// 重要：url crate 会在解析时去掉 #fragment，所以必须在 URL 解析之前提取
fn parse_fragment_ref(input: &str) -> FragmentRefResult {
    if let Some(hash_pos) = input.find('#') {
        let before = &input[..hash_pos];
        let fragment = &input[hash_pos + 1..];

        // 空 fragment 或非 git 来源 → 不提取
        if fragment.is_empty() || !looks_like_git_source(before) {
            return FragmentRefResult {
                input_without_fragment: input.to_string(),
                git_ref: None,
                skill_filter: None,
            };
        }

        // 解析 fragment：如果包含 @，拆分为 ref 和 skill_filter
        if let Some(at_pos) = fragment.find('@') {
            let git_ref = &fragment[..at_pos];
            let skill = &fragment[at_pos + 1..];
            FragmentRefResult {
                input_without_fragment: before.to_string(),
                git_ref: if git_ref.is_empty() {
                    None
                } else {
                    Some(decode_url_component(git_ref))
                },
                skill_filter: if skill.is_empty() {
                    None
                } else {
                    Some(decode_url_component(skill))
                },
            }
        } else {
            FragmentRefResult {
                input_without_fragment: before.to_string(),
                git_ref: Some(decode_url_component(fragment)),
                skill_filter: None,
            }
        }
    } else {
        FragmentRefResult {
            input_without_fragment: input.to_string(),
            git_ref: None,
            skill_filter: None,
        }
    }
}

fn decode_url_component(value: &str) -> String {
    urlencoding::decode(value)
        .map(|value| value.into_owned())
        .unwrap_or_else(|_| value.to_string())
}

/// 将 fragment ref 信息附加回输入字符串（用于递归调用 parse_source 时携带 ref）
fn append_fragment_ref(input: &str, git_ref: Option<&str>, skill_filter: Option<&str>) -> String {
    match (git_ref, skill_filter) {
        (Some(r), Some(s)) => format!(
            "{}#{}@{}",
            input,
            urlencoding::encode(r),
            urlencoding::encode(s)
        ),
        (Some(r), None) => format!("{}#{}", input, urlencoding::encode(r)),
        (None, Some(s)) => format!("{}#@{}", input, urlencoding::encode(s)),
        (None, None) => input.to_string(),
    }
}

/// 解析来源字符串
pub fn parse_source(input: &str) -> Result<ParsedSource, AppError> {
    let input = input.trim();

    // 0. 空输入检查（最先）
    if input.is_empty() {
        return Err(AppError::InvalidSource {
            value: "Empty source".to_string(),
        });
    }

    // 1. 本地路径检查（在 fragment 提取之前，本地路径不含 #ref）
    if is_local_path(input) {
        return parse_local_path(input);
    }

    // 2. 提取 #fragment ref（必须在 URL 解析之前，url crate 会吞掉 fragment）
    let frag = parse_fragment_ref(input);
    let input = &frag.input_without_fragment;
    let fragment_ref = frag.git_ref;
    let fragment_skill_filter = frag.skill_filter;

    // 3. 解析别名
    let input = &resolve_alias(input);

    // 4. github: 前缀简写 → 复用 shorthand 解析（携带 fragment ref）
    if let Some(rest) = input.strip_prefix("github:") {
        let recursive_input = append_fragment_ref(
            rest,
            fragment_ref.as_deref(),
            fragment_skill_filter.as_deref(),
        );
        return parse_source(&recursive_input);
    }

    // 5. gitlab: 前缀简写 → 转换为 GitLab URL（携带 fragment ref）
    if let Some(rest) = input.strip_prefix("gitlab:") {
        let gitlab_url = format!("https://gitlab.com/{}", rest);
        let recursive_input = append_fragment_ref(
            &gitlab_url,
            fragment_ref.as_deref(),
            fragment_skill_filter.as_deref(),
        );
        return parse_source(&recursive_input);
    }

    // 6. 检查 SSH Git URL
    if input.starts_with("ssh://") {
        let mut result = parse_git_url(input)?;
        result.git_ref = fragment_ref.or(result.git_ref);
        result.skill_filter = fragment_skill_filter;
        return Ok(result);
    }

    // 7. 检查是否是 URL
    if input.starts_with("http://") || input.starts_with("https://") {
        let mut result = parse_url(input)?;
        // 合并 fragment ref（URL 提取的 ref 优先，fragment 作为 fallback）
        // 文件下载保留原始 fragment，用于判断地址是否可以长期保存。
        if matches!(
            result.source_type,
            SourceType::GitHub | SourceType::GitLab | SourceType::Git
        ) {
            result.git_ref = result.git_ref.or(fragment_ref);
            result.skill_filter = fragment_skill_filter.or(result.skill_filter);
        }
        return Ok(result);
    }

    // 8. 检查 Git URL (git@...)
    if input.starts_with("git@") {
        let mut result = parse_git_url(input)?;
        result.git_ref = fragment_ref.or(result.git_ref);
        result.skill_filter = fragment_skill_filter;
        return Ok(result);
    }

    // 9. 尝试解析为 GitHub shorthand（支持 .git 后缀）
    let mut result = parse_github_shorthand(input)?;
    if fragment_ref.is_none() && fragment_skill_filter.is_none() && result.subpath.is_none() {
        static VERSION_REF: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?:v?\d+\.\d+(?:\.\d+)?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?|[0-9a-fA-F]{40})$").unwrap()
        });
        if result
            .skill_filter
            .as_deref()
            .is_some_and(|value| VERSION_REF.is_match(value))
        {
            result.git_ref = result.skill_filter.take();
        }
    }
    result.git_ref = result.git_ref.or(fragment_ref);
    result.skill_filter = fragment_skill_filter.or(result.skill_filter);
    Ok(result)
}

/// 检查是否是本地路径
fn is_local_path(input: &str) -> bool {
    // Unix 绝对路径
    if input.starts_with('/') {
        return true;
    }
    // 相对路径
    if input.starts_with("./") || input.starts_with("../") {
        return true;
    }
    // Windows 绝对路径 (C:\, D:\, C:/, D:/, etc.)
    if input.len() >= 3 {
        let chars: Vec<char> = input.chars().collect();
        if chars[0].is_ascii_alphabetic()
            && chars[1] == ':'
            && (chars[2] == '\\' || chars[2] == '/')
        {
            return true;
        }
    }
    false
}

/// 解析本地路径
fn parse_local_path(input: &str) -> Result<ParsedSource, AppError> {
    let path = Path::new(input);
    Ok(ParsedSource::local(path.to_path_buf()))
}

/// 按 URL 的分隔符规则提取原始路径，保留归一化前的路径证据。
fn raw_url_path(input: &str) -> Option<&str> {
    let (scheme, authority_and_path) = input.split(['?', '#']).next()?.split_once("://")?;
    let start = if matches!(scheme, "http" | "https") {
        authority_and_path.find(['/', '\\'])
    } else {
        authority_and_path.find('/')
    }?;
    Some(&authority_and_path[start..])
}

/// 在 URL 归一化消除点路径前检查原始路径，只解码一次。
fn url_has_unsafe_path(input: &str) -> bool {
    let path = raw_url_path(input).or_else(|| {
        input
            .split(['?', '#'])
            .next()?
            .strip_prefix("git@")?
            .split_once(':')
            .map(|(_, path)| path)
    });
    path.is_some_and(|path| {
        // 无效 UTF-8 不应掩盖其他片段中的编码分隔符、父目录或控制字符。
        let decoded = urlencoding::decode_binary(path.as_bytes());
        decoded
            .split(|byte| matches!(byte, b'/' | b'\\'))
            .any(|segment| segment == b"..")
            || decoded.iter().any(u8::is_ascii_control)
    })
}

/// 解析 URL
fn parse_url(input: &str) -> Result<ParsedSource, AppError> {
    let raw_path = raw_url_path(input).unwrap_or_default();
    let azure_repos = raw_path.split('/').any(|segment| segment == "_git");
    if azure_repos {
        // URL 解析会先归一化点路径；在此保留并检查原始路径证据。
        for segment in raw_path.split('/').filter(|segment| !segment.is_empty()) {
            validate_azure_path(segment, true)?;
        }
    }
    if raw_path.contains('\\') || url_has_unsafe_path(input) {
        return Err(AppError::InvalidSource {
            value: "Unsafe repository URL path".into(),
        });
    }

    let url = Url::parse(input).map_err(|e| AppError::InvalidSource {
        value: format!("Invalid URL: {}", e),
    })?;

    let host = url.host_str().unwrap_or("");

    if azure_repos {
        return parse_azure_repos_url(url);
    }

    if is_hosted_artifact_url(&url) {
        return Ok(ParsedSource {
            source_type: SourceType::Download,
            url: input.to_string(),
            subpath: None,
            local_path: None,
            git_ref: None,
            ref_kind: None,
            skill_filter: None,
        });
    }

    // GitHub URL
    if host == "github.com" || host == "www.github.com" {
        return parse_github_url(&url);
    }

    if let Some(parts) = mirrored_repo_path(url.path()) {
        let mut repository = url.clone();
        repository.set_path(parts.get(1).unwrap().as_str());
        repository.set_query(None);
        repository.set_fragment(None);
        return Ok(ParsedSource {
            source_type: SourceType::Git,
            url: repository.to_string(),
            git_ref: parts
                .get(2)
                .map(|value| decode_url_component(value.as_str())),
            subpath: parts
                .get(3)
                .map(|value| sanitize_subpath(&decode_url_component(value.as_str())))
                .transpose()?,
            local_path: None,
            ref_kind: None,
            skill_filter: None,
        });
    }

    // GitLab URL
    if is_gitlab_url(&url) {
        return parse_gitlab_url(input, &url);
    }

    if url.path().trim_end_matches('/').ends_with(".git") {
        return parse_git_url(input);
    }

    // Well-known fallback
    Ok(ParsedSource {
        source_type: SourceType::WellKnown,
        url: input.to_string(),
        subpath: None,
        local_path: None,
        git_ref: None,
        ref_kind: None,
        skill_filter: None,
    })
}

fn invalid_azure_source(reason: &str) -> AppError {
    AppError::InvalidSource {
        value: format!("Azure Repos: {reason}"),
    }
}

fn validate_azure_path(value: &str, single_segment: bool) -> Result<(), AppError> {
    let mut candidate = value.to_string();
    // 限制嵌套编码的解析次数，同时检查解码后才出现的分隔符和路径穿越。
    for _ in 0..4 {
        let drive = candidate.as_bytes().get(1) == Some(&b':')
            && candidate
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic);
        if candidate.starts_with('/')
            || candidate.contains('\\')
            || candidate.chars().any(char::is_control)
            || candidate.split('/').any(|segment| segment == "..")
            || (single_segment && candidate.contains('/'))
            || (!single_segment && drive)
        {
            return Err(invalid_azure_source("unsafe repository path"));
        }
        let decoded = urlencoding::decode(&candidate)
            .map_err(|_| invalid_azure_source("invalid path encoding"))?;
        if decoded == candidate {
            return Ok(());
        }
        candidate = decoded.into_owned();
    }
    Err(invalid_azure_source("too many path encoding layers"))
}

fn parse_azure_repos_url(mut url: Url) -> Result<ParsedSource, AppError> {
    let segments = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let marker = segments
        .iter()
        .position(|segment| *segment == "_git")
        .ok_or_else(|| invalid_azure_source("missing repository marker"))?;
    if marker + 1 >= segments.len() {
        return Err(invalid_azure_source("missing repository name"));
    }
    let mut clone_segments = segments[..=marker + 1]
        .iter()
        .map(|segment| urlencoding::decode(segment).map(|value| value.into_owned()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid_azure_source("invalid repository encoding"))?;
    let repository = clone_segments.last_mut().unwrap();
    if let Some(trimmed) = repository.strip_suffix(".git") {
        *repository = trimmed.to_string();
    }
    if repository.is_empty() {
        return Err(invalid_azure_source("missing repository name"));
    }

    let mut path = None;
    let mut version = None;
    for (key, value) in url.query_pairs() {
        let slot = match key.as_ref() {
            "path" => &mut path,
            "version" => &mut version,
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return Err(invalid_azure_source("duplicate path or version parameter"));
        }
    }
    let subpath = path
        .filter(|value| !value.is_empty())
        .map(|value| {
            let relative = value.strip_prefix('/').unwrap_or(&value);
            validate_azure_path(relative, false)?;
            Ok::<_, AppError>(relative.to_string())
        })
        .transpose()?
        .filter(|value| !value.is_empty());
    let git_ref = version
        .filter(|value| !value.is_empty())
        .map(|value| {
            let (kind, name) = value
                .get(..2)
                .zip(value.get(2..))
                .ok_or_else(|| invalid_azure_source("unsupported version parameter"))?;
            if name.is_empty() {
                return Err(invalid_azure_source("missing branch or tag name"));
            }
            if kind.eq_ignore_ascii_case("GB") {
                Ok(format!("refs/heads/{name}"))
            } else if kind.eq_ignore_ascii_case("GT") {
                Ok(format!("refs/tags/{name}"))
            } else if kind.eq_ignore_ascii_case("GC")
                && environment_engine::git_ref::is_full_commit(name)
            {
                Ok(format!("commit:{}", name.to_ascii_lowercase()))
            } else {
                Err(invalid_azure_source(
                    "version must specify a branch, tag, or complete 40-character commit SHA",
                ))
            }
        })
        .transpose()?;

    url.path_segments_mut()
        .map_err(|_| invalid_azure_source("invalid clone address"))?
        .clear()
        .extend(&clone_segments);
    url.set_query(None);
    url.set_fragment(None);
    let ref_kind = git_ref
        .as_deref()
        .and_then(environment_engine::git_ref::pinned_commit)
        .map(|_| crate::models::GitRefKind::Commit);
    let git_ref = git_ref.map(|reference| {
        reference
            .strip_prefix("commit:")
            .unwrap_or(&reference)
            .to_string()
    });
    Ok(ParsedSource {
        source_type: SourceType::Git,
        url: url.to_string(),
        subpath,
        local_path: None,
        git_ref,
        ref_kind,
        skill_filter: None,
    })
}

fn is_hosted_artifact_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let path = url.path();
    if matches!(
        host.as_str(),
        "raw.githubusercontent.com" | "codeload.github.com" | "objects.githubusercontent.com"
    ) {
        return true;
    }
    if host == "github.com" {
        let parts = path.trim_start_matches('/').split('/').collect::<Vec<_>>();
        return parts.len() >= 4 && matches!(parts[2], "archive" | "raw")
            || parts.len() >= 5 && parts[2] == "releases" && parts[3] == "download"
            || parts.len() >= 6
                && parts[2] == "releases"
                && parts[3] == "latest"
                && parts[4] == "download";
    }
    host == "gitlab.com" && (path.contains("/-/archive/") || path.contains("/-/raw/"))
}

/// 解析 Git URL (git@github.com:owner/repo.git)
fn parse_git_url(input: &str) -> Result<ParsedSource, AppError> {
    if url_has_unsafe_path(input) {
        return Err(AppError::InvalidSource {
            value: "Unsafe repository URL path".into(),
        });
    }
    let mut result = ParsedSource {
        source_type: SourceType::Git,
        url: input.to_string(),
        subpath: None,
        local_path: None,
        git_ref: None,
        ref_kind: None,
        skill_filter: None,
    };
    let github_path = input
        .strip_prefix("git@github.com:")
        .map(str::to_string)
        .or_else(|| {
            Url::parse(input)
                .ok()
                .filter(|url| url.scheme() == "ssh" && url.host_str() == Some("github.com"))
                .map(|url| url.path().trim_start_matches('/').to_string())
        });
    if let Some(path) = github_path {
        let parts = path.split('/').collect::<Vec<_>>();
        if parts.len() >= 4 && parts[2] == "tree" && !parts[3].is_empty() {
            result.url = input[..input.find("/tree/").unwrap()].to_string();
            result.git_ref = Some(decode_url_component(parts[3]));
            if parts.len() > 4 {
                result.subpath = Some(sanitize_subpath(&decode_url_component(
                    &parts[4..].join("/"),
                ))?);
            }
        }
    }
    Ok(result)
}

/// 解析 GitHub URL
fn parse_github_url(url: &Url) -> Result<ParsedSource, AppError> {
    let path = url.path().trim_start_matches('/');
    let parts: Vec<&str> = path.split('/').collect();

    if parts.len() < 2 {
        return Err(AppError::InvalidSource {
            value: "Invalid GitHub URL: missing owner/repo".to_string(),
        });
    }

    let owner = parts[0];
    let repo = parts[1].trim_end_matches(".git");
    let base_url = format!("https://github.com/{}/{}", owner, repo);

    let mut result = ParsedSource::github(base_url);

    // 检查是否有 /tree/branch/path 或 /blob/branch/path
    if parts.len() > 3 && (parts[2] == "tree" || parts[2] == "blob") {
        result.git_ref = Some(decode_url_component(parts[3]));
        if parts.len() > 4 {
            let sub = decode_url_component(&parts[4..].join("/"));
            result.subpath = Some(sanitize_subpath(&sub)?);
        }
    }

    Ok(result)
}

fn is_gitlab_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host == "gitlab.com" || host.contains("gitlab") || url.path().contains("/-/tree/")
}

/// 捕获镜像中的完整仓库前缀、引用和子路径；保留嵌入 URL 的双斜杠。
fn mirrored_repo_path(path: &str) -> Option<regex::Captures<'_>> {
    static GITHUB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^((?i:/(?:.*?/)?(?:https?://?)?(?:www\.)?github\.com)/[^/]+/[^/]+?)(?:/tree/([^/]+)(?:/(.+?))?)?/?$").unwrap()
    });
    static GITLAB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^((?i:/(?:.*?/)?(?:https?://?)?(?:www\.)?gitlab\.com)/[^/]+(?:/[^/]+)*?/[^/]+?)(?:/-/tree/([^/]+)(?:/(.+?))?)?/?$").unwrap()
    });
    GITHUB.captures(path).or_else(|| GITLAB.captures(path))
}

/// 保留自建仓库的协议、端口和认证信息，页面参数不进入仓库路径。
fn parse_gitlab_url(input: &str, url: &Url) -> Result<ParsedSource, AppError> {
    let mut result = ParsedSource {
        source_type: SourceType::GitLab,
        url: input.to_string(),
        subpath: None,
        local_path: None,
        git_ref: None,
        ref_kind: None,
        skill_filter: None,
    };
    if let Some((repository, selection)) = url.path().split_once("/-/tree/") {
        let mut repository_url = url.clone();
        repository_url.set_path(repository);
        repository_url.set_query(None);
        repository_url.set_fragment(None);
        result.url = repository_url.to_string();
        let (reference, subpath) = selection.split_once('/').unwrap_or((selection, ""));
        result.git_ref = Some(decode_url_component(reference));
        if !subpath.is_empty() {
            result.subpath = Some(sanitize_subpath(&decode_url_component(subpath))?);
        }
    }
    Ok(result)
}

/// 解析 GitHub shorthand (owner/repo, owner/repo/path, owner/repo@skill)
fn parse_github_shorthand(input: &str) -> Result<ParsedSource, AppError> {
    // 移除可能的 .git 后缀
    let input = input.trim_end_matches(".git");

    // 检查 @skill 语法 - 只在 owner/repo 之后查找 @（不在路径中）
    // 格式: owner/repo@skill 或 owner/repo/path@skill（path 不应包含 @）
    let (source, skill_filter) = if let Some(at_pos) = input.rfind('@') {
        // 确保 @ 在最后一个 / 之后（即不在子路径中间）
        let last_slash = input.rfind('/').unwrap_or(0);
        if at_pos > last_slash {
            // @ 在最后一段中，可能是 skill filter
            // 但需要确保这不是类似 owner/repo/v1.0@tag 的情况
            // CLI 的行为是：@ 后面的部分作为 skill name filter
            let source = &input[..at_pos];
            let filter = &input[at_pos + 1..];
            // 只有当 filter 不为空且不包含 / 时才视为 skill filter
            if !filter.is_empty() && !filter.contains('/') {
                (source, Some(filter.to_string()))
            } else {
                (input, None)
            }
        } else {
            (input, None)
        }
    } else {
        (input, None)
    };

    let parts: Vec<&str> = source.split('/').collect();

    if parts.len() < 2 {
        return Err(AppError::InvalidSource {
            value: format!("Invalid source format: {}. Expected owner/repo", input),
        });
    }

    let owner = parts[0];
    let repo = parts[1];
    let base_url = format!("https://github.com/{}/{}", owner, repo);

    let mut result = ParsedSource::github(base_url);

    // 设置子路径（如果有）
    if parts.len() > 2 {
        let sub = parts[2..].join("/");
        result.subpath = Some(sanitize_subpath(&sub)?);
    }

    // 设置 skill 过滤器
    if let Some(filter) = skill_filter {
        result.skill_filter = Some(filter);
    }

    Ok(result)
}

/// 仓库内路径使用 POSIX 相对路径语义，不按当前系统解释盘符或分隔符。
pub fn sanitize_subpath(subpath: &str) -> Result<String, AppError> {
    let bytes = subpath.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if subpath.starts_with('/')
        || subpath.contains('\\')
        || drive
        || bytes.iter().any(u8::is_ascii_control)
        || subpath.split('/').any(|segment| segment == "..")
    {
        return Err(AppError::InvalidSource {
            value: "Unsafe repository-relative path".into(),
        });
    }
    Ok(subpath.to_string())
}

/// 获取规范化的 owner/repo 格式（用于 lock 文件）
pub fn get_owner_repo(parsed: &ParsedSource) -> Option<String> {
    match parsed.source_type {
        SourceType::GitHub => {
            // 从 https://github.com/owner/repo 提取 owner/repo
            if let Ok(url) = Url::parse(&parsed.url) {
                let path = url.path().trim_start_matches('/').trim_end_matches(".git");
                let parts: Vec<&str> = path.split('/').take(2).collect();
                if parts.len() == 2 {
                    return Some(format!("{}/{}", parts[0], parts[1]));
                }
            }
            None
        }
        SourceType::GitLab => {
            // 从 https://gitlab.com/group/repo 提取 group/repo
            if let Ok(url) = Url::parse(&parsed.url) {
                let path = url.path().trim_start_matches('/').trim_end_matches(".git");
                return Some(path.to_string());
            }
            None
        }
        SourceType::Git => {
            // git@host:owner/repo.git → owner/repo
            static SSH_RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"^git@[^:]+:(.+)$").unwrap());
            if let Some(caps) = SSH_RE.captures(&parsed.url) {
                let path = caps[1].trim_end_matches(".git");
                if path.contains('/') {
                    return Some(path.to_string());
                }
            }
            if parsed.url.starts_with("ssh://") {
                if let Ok(url) = Url::parse(&parsed.url) {
                    let path = url.path().trim_start_matches('/').trim_end_matches(".git");
                    if path.contains('/') {
                        return Some(path.to_string());
                    }
                }
            }
            None
        }
        SourceType::Download => None,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hosted_download_fragments_remain_part_of_the_original_url() {
        for source in [
            "https://github.com/owner/repo/archive/refs/heads/main.zip#section",
            "https://github.com/owner/repo/releases/download/v1/skills.zip#@demo",
            "https://gitlab.com/owner/repo/-/archive/main/repo.tar.gz#section",
        ] {
            let parsed = parse_source(source).unwrap();
            assert_eq!(parsed.source_type, SourceType::Download);
            assert_eq!(parsed.url, source);
            assert_eq!(parsed.git_ref, None);
            assert!(crate::core::download_source::maintenance_url(Some(&parsed.url)).is_none());
        }
    }

    #[test]
    fn web_source_rejects_backslashes_before_url_normalization() {
        for input in [
            r"https://github.com\owner\repo\tree\main\..\other",
            r"https://git.corp.test\group\..\team/repo/-/tree/main/skills/review",
            r"https://mirror.test\prefix\..\github.com/team/repo/tree/main/skills/review",
            r"https://dev.azure.com\org\project/_git/repo?version=GBmain",
            r"https://git.corp.test/group/repo/-/tree/main/skills\review",
        ] {
            assert!(
                parse_source(input).is_err(),
                "accepted rewritten URL: {input}"
            );
        }
        let local = parse_source(r"C:\Code\skills\review").unwrap();
        assert_eq!(local.source_type, SourceType::Local);
        assert_eq!(
            local.local_path,
            Some(std::path::PathBuf::from(r"C:\Code\skills\review"))
        );
        let download = r"https://github.com/owner/repo/archive/main.zip?label=C:\Code";
        let parsed = parse_source(download).unwrap();
        assert_eq!(parsed.source_type, SourceType::Download);
        assert_eq!(parsed.url, download);
    }

    #[test]
    fn repository_web_paths_decode_once_and_reject_unsafe_paths_before_normalization() {
        for prefix in [
            "https://github.com/team/repo/tree/",
            "https://github.com/team/repo/blob/",
            "https://git.corp.test/group/repo/-/tree/",
            "https://mirror.test/github.com/team/repo/tree/",
            "ssh://git@github.com/team/repo/tree/",
            "git@github.com:team/repo/tree/",
        ] {
            let parsed = parse_source(&format!(
                "{prefix}feature%2Freview/%E4%B8%AD%E6%96%87%20A/%252e%252e"
            ))
            .unwrap();
            assert_eq!(
                parsed.git_ref.as_deref(),
                Some("feature/review"),
                "{prefix}"
            );
            assert_eq!(parsed.subpath.as_deref(), Some("中文 A/%2e%2e"), "{prefix}");
            for path in [
                "../secret",
                "%2e%2e/secret",
                "%2E./secret",
                "a%2f..%2fsecret",
                "%2fetc",
                "C:%2fsecret",
                "%5c%5cserver%5cshare",
                "%5c%5c?%5cC:%5csecret",
                "a%5c..%5csecret",
                "a%00b",
                "a%0ab",
                "a%7fb",
                "skills/%2e%2e/%FF",
                "%FF/%2e%2e/secret",
                "%FF/%00secret",
            ] {
                let input = format!("{prefix}main/{path}");
                assert!(
                    parse_source(&input).is_err(),
                    "accepted unsafe path: {input}"
                );
            }
        }
        for input in [
            "https://github.com/team/repo/%2e%2e/other/tree/main/skills",
            "https://git.corp.test/group/../repo/-/tree/main",
        ] {
            assert!(parse_source(input).is_err(), "{input}");
        }
        let invalid_escape =
            parse_source("https://github.com/team/repo/tree/main/percent%zz").unwrap();
        assert_eq!(invalid_escape.subpath.as_deref(), Some("percent%zz"));
    }

    #[test]
    fn mirrored_repositories_keep_transport_host_and_fragment_selection() {
        for (input, repository, reference, subpath) in [
            ("https://mirror.test/prefix/github.com/team/repo/tree/main/skills/demo#other@demo", "https://mirror.test/prefix/github.com/team/repo", "main", Some("skills/demo")),
            ("https://mirror.test/https://github.com/team/repo/tree/feature%2Fx/Skills%20A#@demo", "https://mirror.test/https://github.com/team/repo", "feature/x", Some("Skills A")),
            ("http://mirror.test:8080/https://gitlab.com/group/sub/repo/-/tree/main/skills/demo?ref_type=heads#@demo", "http://mirror.test:8080/https://gitlab.com/group/sub/repo", "main", Some("skills/demo")),
            ("https://mirror.test/gitlab.com/group/sub/repo.git#release@demo", "https://mirror.test/gitlab.com/group/sub/repo.git", "release", None),
        ] {
            let parsed = parse_source(input).unwrap();
            assert_eq!(parsed.source_type, SourceType::Git, "{input}");
            assert_eq!(parsed.url, repository);
            assert_eq!(parsed.git_ref.as_deref(), Some(reference));
            assert_eq!(parsed.subpath.as_deref(), subpath);
            assert_eq!(parsed.skill_filter.as_deref(), Some("demo"));
        }
        for input in [
            "https://example.com/docs/github.com",
            "https://github.com.fake.test/team/repo",
            "https://example.com/help/tree/main",
        ] {
            assert_eq!(
                parse_source(input).unwrap().source_type,
                SourceType::WellKnown
            );
        }
    }

    #[test]
    fn gitlab_tree_preserves_origin_and_decodes_selection_once() {
        for (input, repository, reference, subpath) in [
            ("http://git.corp.test:8080/group/team/repo/-/tree/main/skills/review?ref_type=heads#other@review", "http://git.corp.test:8080/group/team/repo", "main", "skills/review"),
            ("https://gitlab.corp.test:8443/group/repo/-/tree/feature%2Freview/Skills%20A?ref_type=heads#other@review", "https://gitlab.corp.test:8443/group/repo", "feature/review", "Skills A"),
            ("https://git.corp.test/group/repo/-/tree/main/%252e%252e#@review", "https://git.corp.test/group/repo", "main", "%2e%2e"),
        ] {
            let parsed = parse_source(input).unwrap();
            assert_eq!(parsed.source_type, SourceType::GitLab, "{input}");
            assert_eq!(parsed.url, repository);
            assert_eq!(parsed.git_ref.as_deref(), Some(reference));
            assert_eq!(parsed.subpath.as_deref(), Some(subpath));
            assert_eq!(parsed.skill_filter.as_deref(), Some("review"));
        }
    }

    #[test]
    fn version_selection_and_explicit_fragments_have_distinct_meanings() {
        for suffix in [
            "v1.2.3",
            "1.2",
            "1.2.3-beta.1+build.2",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            let parsed = super::parse_source(&format!("github:owner/repo@{suffix}")).unwrap();
            assert_eq!(parsed.git_ref.as_deref(), Some(suffix));
            assert_eq!(parsed.skill_filter, None);
        }
        for (input, reference, skill) in [
            ("owner/repo@v2", None, Some("v2")),
            ("owner/repo/sub@1.2.3", None, Some("1.2.3")),
            ("owner/repo#@1.2.3", None, Some("1.2.3")),
            ("owner/repo@1.2.3#main", Some("main"), Some("1.2.3")),
            (
                "https://github.com/team/repo/blob/main/skills/review/SKILL.md#other@review",
                Some("main"),
                Some("review"),
            ),
            (
                "github:owner/repo#release%40next@code%23review",
                Some("release@next"),
                Some("code#review"),
            ),
            (
                "github:owner/repo#release%2540next@code%2540review",
                Some("release%40next"),
                Some("code%40review"),
            ),
        ] {
            let parsed = super::parse_source(input).unwrap();
            assert_eq!(parsed.git_ref.as_deref(), reference, "{input}");
            assert_eq!(parsed.skill_filter.as_deref(), skill, "{input}");
        }
        for input in [
            "git@github.com:owner/repo/tree/main/skills/demo",
            "ssh://git@github.com/owner/repo/tree/main/skills/demo",
        ] {
            let parsed = super::parse_source(input).unwrap();
            assert_eq!(parsed.git_ref.as_deref(), Some("main"));
            assert_eq!(parsed.subpath.as_deref(), Some("skills/demo"));
            assert!(!parsed.url.contains("/tree/"));
        }
    }

    #[test]
    fn azure_complete_commit_is_an_explicit_pin() {
        let sha = "a".repeat(40);
        let parsed = super::parse_source(&format!(
            "https://dev.azure.com/org/project/_git/repo?version=GC{sha}&path=/skills/demo"
        ))
        .unwrap();
        assert_eq!(parsed.git_ref.as_deref(), Some(sha.as_str()));
        assert_eq!(parsed.ref_kind, Some(crate::models::GitRefKind::Commit));
        assert_eq!(parsed.subpath.as_deref(), Some("skills/demo"));
    }
    use super::*;

    #[test]
    fn azure_repos_pages_preserve_clone_address_ref_kind_and_subpath() {
        for (input, expected_url, expected_ref, expected_path) in [
            ("https://dev.azure.com/org/Project%20One/_git/repo?path=%2Fskills%2Freview&version=GBfeature%2Freview", "https://dev.azure.com/org/Project%20One/_git/repo", Some("refs/heads/feature/review"), Some("skills/review")),
            ("https://org.visualstudio.com/project/_git/repo?version=GTrelease&path=/", "https://org.visualstudio.com/project/_git/repo", Some("refs/tags/release"), None),
            ("http://user:secret@devops.example:8080/tfs/Collection/project/_git/repo.git?path=/Skills/Review#main@review", "http://user:secret@devops.example:8080/tfs/Collection/project/_git/repo", Some("main"), Some("Skills/Review")),
            ("https://dev.azure.com/org/project/_git/repo", "https://dev.azure.com/org/project/_git/repo", None, None),
        ] {
            let parsed = parse_source(input).unwrap();
            assert_eq!(parsed.source_type, SourceType::Git, "{input}");
            assert_eq!(parsed.url, expected_url);
            assert_eq!(parsed.git_ref.as_deref(), expected_ref);
            assert_eq!(parsed.subpath.as_deref(), expected_path);
        }
        let parsed = parse_source(
            "https://dev.azure.com/org/project/_git/repo?version=GTrelease#ignored@review",
        )
        .unwrap();
        assert_eq!(parsed.git_ref.as_deref(), Some("refs/tags/release"));
        assert_eq!(parsed.skill_filter.as_deref(), Some("review"));
    }

    #[test]
    fn azure_repos_rejects_unsafe_or_ambiguous_page_parameters() {
        for suffix in [
            "?path=/../outside",
            "?path=%2Fskills%2F..%2Foutside",
            "?path=%252e%252e%252foutside",
            "?path=%5C%5Cserver%5Cshare",
            "?path=C%3A%5Coutside",
            "?path=//server/share",
            "?path=%00",
            "?path=/one&path=/two",
            "?version=GBmain&version=GTmain",
            "?version=GC01234567",
            "?version=GCzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            "?version=main",
            "?version=GB",
        ] {
            assert!(
                matches!(
                    parse_source(&format!(
                        "https://dev.azure.com/org/project/_git/repo{suffix}"
                    )),
                    Err(AppError::InvalidSource { .. })
                ),
                "{suffix}"
            );
        }
        for input in [
            "https://dev.azure.com/org/project/_git/",
            "https://dev.azure.com/org/project/_git/%2e%2e/other",
            "https://dev.azure.com/org/project/_git/repo%2Fother",
        ] {
            assert!(parse_source(input).is_err(), "{input}");
        }
    }

    #[test]
    fn test_parse_github_shorthand() {
        let result = parse_source("owner/repo").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.url, "https://github.com/owner/repo");
        assert!(result.subpath.is_none());
        assert!(result.skill_filter.is_none());
    }

    #[test]
    fn resolves_vercel_skills_repository_alias_to_the_canonical_source() {
        let result = parse_source("vercel-labs/vercel-skills").unwrap();

        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.url, "https://github.com/vercel-labs/agent-skills");
        assert_eq!(
            get_owner_repo(&result),
            Some("vercel-labs/agent-skills".to_string())
        );
    }

    #[test]
    fn test_parse_github_shorthand_with_path() {
        let result = parse_source("owner/repo/skills/my-skill").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.subpath, Some("skills/my-skill".to_string()));
    }

    #[test]
    fn test_parse_github_shorthand_with_skill_filter() {
        let result = parse_source("owner/repo@my-skill").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.skill_filter, Some("my-skill".to_string()));
    }

    #[test]
    fn test_parse_github_url() {
        let result = parse_source("https://github.com/owner/repo").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.url, "https://github.com/owner/repo");
    }

    #[test]
    fn test_parse_github_url_with_tree() {
        let result = parse_source("https://github.com/owner/repo/tree/main/skills").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.git_ref, Some("main".to_string()));
        assert_eq!(result.subpath, Some("skills".to_string()));
    }

    #[test]
    fn test_parse_local_path_relative() {
        let result = parse_source("./skills").unwrap();
        assert_eq!(result.source_type, SourceType::Local);
        assert!(result.local_path.is_some());
    }

    #[test]
    fn test_parse_local_path_absolute_unix() {
        let result = parse_source("/home/user/skills").unwrap();
        assert_eq!(result.source_type, SourceType::Local);
    }

    #[test]
    fn test_parse_git_url() {
        let result = parse_source("git@github.com:owner/repo.git").unwrap();
        assert_eq!(result.source_type, SourceType::Git);
    }

    #[test]
    fn test_parse_direct_url_becomes_wellknown() {
        let result = parse_source("https://example.com/docs/SKILL.md").unwrap();
        assert_eq!(result.source_type, SourceType::WellKnown);
    }

    #[test]
    fn hosted_artifact_urls_are_direct_download_sources() {
        for source in [
            "https://raw.githubusercontent.com/owner/repo/main/SKILL.md",
            "https://codeload.github.com/owner/repo/tar.gz/main",
            "https://objects.githubusercontent.com/github-production-release-asset/demo.zip",
            "https://github.com/owner/repo/archive/refs/heads/main.zip",
            "https://github.com/owner/repo/raw/main/SKILL.md",
            "https://github.com/owner/repo/releases/download/v1/skills.tar.gz",
            "https://github.com/owner/repo/releases/latest/download/skills.tar.gz",
            "https://gitlab.com/owner/repo/-/raw/main/SKILL.md",
            "https://gitlab.com/owner/repo/-/archive/main/repo-main.tar.gz",
        ] {
            let parsed = parse_source(source).unwrap_or_else(|error| panic!("{source}: {error}"));
            assert_eq!(parsed.source_type, SourceType::Download, "{source}");
            assert_eq!(parsed.url, source);
        }

        assert_ne!(
            parse_source("https://github.com/owner/repo/releases/latest/tag")
                .unwrap()
                .source_type,
            SourceType::Download
        );
    }

    #[test]
    fn enterprise_https_git_requires_dot_git_suffix() {
        let git = parse_source("https://git.example.com/platform/skills.git").unwrap();
        assert_eq!(git.source_type, SourceType::Git);

        let website = parse_source("https://git.example.com/platform/skills").unwrap();
        assert_eq!(website.source_type, SourceType::WellKnown);
    }

    #[test]
    fn test_parse_gitlab_url() {
        let result = parse_source("https://gitlab.com/group/repo").unwrap();
        assert_eq!(result.source_type, SourceType::GitLab);
    }

    #[test]
    fn test_parse_gitlab_url_with_tree() {
        let result = parse_source("https://gitlab.com/group/repo/-/tree/main/skills").unwrap();
        assert_eq!(result.source_type, SourceType::GitLab);
        assert_eq!(result.git_ref, Some("main".to_string()));
        assert_eq!(result.subpath, Some("skills".to_string()));
    }

    #[test]
    fn test_get_owner_repo_github() {
        let parsed = parse_source("owner/repo").unwrap();
        assert_eq!(get_owner_repo(&parsed), Some("owner/repo".to_string()));
    }

    #[test]
    fn test_parse_github_shorthand_with_git_suffix() {
        // .git 后缀应该被正确处理为 GitHub 类型
        let result = parse_source("owner/repo.git").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.url, "https://github.com/owner/repo");
    }

    #[test]
    fn test_parse_github_shorthand_path_with_at() {
        // 路径中的 @ 不应被误判为 skill filter
        let result = parse_source("owner/repo/path@2.0").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        // 这种情况下 @2.0 被视为 skill filter（CLI 行为）
        assert_eq!(result.skill_filter, Some("2.0".to_string()));
        assert_eq!(result.subpath, Some("path".to_string()));
    }

    #[test]
    fn test_parse_windows_absolute_path() {
        let result = parse_source("C:\\Users\\skills").unwrap();
        assert_eq!(result.source_type, SourceType::Local);
        assert!(result.local_path.is_some());
    }

    #[test]
    fn test_parse_windows_absolute_path_forward_slash() {
        let result = parse_source("D:/Code/skills").unwrap();
        assert_eq!(result.source_type, SourceType::Local);
    }

    #[test]
    fn test_whitespace_trimmed() {
        let result = parse_source("  owner/repo  ").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.url, "https://github.com/owner/repo");
    }

    #[test]
    fn test_source_alias_resolution() {
        let result = parse_source("coinbase/agentWallet").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        // URL 应包含 resolved 后的 repo 名
        assert!(result.url.contains("agentic-wallet-skills"));
    }

    #[test]
    fn test_parse_github_prefix_basic() {
        let result = parse_source("github:owner/repo").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.url, "https://github.com/owner/repo");
    }

    #[test]
    fn test_parse_github_prefix_with_subpath() {
        let result = parse_source("github:owner/repo/skills/my-skill").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.url, "https://github.com/owner/repo");
        assert_eq!(result.subpath, Some("skills/my-skill".to_string()));
    }

    #[test]
    fn test_parse_github_prefix_with_skill_filter() {
        let result = parse_source("github:owner/repo@my-skill").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.skill_filter, Some("my-skill".to_string()));
    }

    #[test]
    fn test_parse_gitlab_prefix_basic() {
        let result = parse_source("gitlab:owner/repo").unwrap();
        assert_eq!(result.source_type, SourceType::GitLab);
        assert_eq!(result.url, "https://gitlab.com/owner/repo");
    }

    #[test]
    fn test_parse_gitlab_prefix_with_subgroups() {
        let result = parse_source("gitlab:group/subgroup/repo").unwrap();
        assert_eq!(result.source_type, SourceType::GitLab);
        assert!(result.url.contains("gitlab.com/group/subgroup/repo"));
    }

    #[test]
    fn test_get_owner_repo_ssh_github() {
        let parsed = parse_source("git@github.com:owner/repo.git").unwrap();
        assert_eq!(get_owner_repo(&parsed), Some("owner/repo".to_string()));
    }

    #[test]
    fn test_get_owner_repo_ssh_gitlab() {
        let parsed = parse_source("git@gitlab.com:owner/repo.git").unwrap();
        assert_eq!(get_owner_repo(&parsed), Some("owner/repo".to_string()));
    }

    #[test]
    fn test_get_owner_repo_ssh_subgroups() {
        let parsed = parse_source("git@gitlab.com:group/subgroup/repo.git").unwrap();
        assert_eq!(
            get_owner_repo(&parsed),
            Some("group/subgroup/repo".to_string())
        );
    }

    #[test]
    fn test_get_owner_repo_ssh_no_git_suffix() {
        let parsed = parse_source("git@github.com:owner/repo").unwrap();
        assert_eq!(get_owner_repo(&parsed), Some("owner/repo".to_string()));
    }

    #[test]
    fn test_get_owner_repo_ssh_custom_host() {
        let parsed = parse_source("git@git.company.com:org/team/repo.git").unwrap();
        assert_eq!(get_owner_repo(&parsed), Some("org/team/repo".to_string()));
    }

    #[test]
    fn test_sanitize_subpath_allows_normal() {
        assert!(sanitize_subpath("skills/my-skill").is_ok());
        assert!(sanitize_subpath("path/to/skill").is_ok());
        assert!(sanitize_subpath("src").is_ok());
    }

    #[test]
    fn test_sanitize_subpath_rejects_traversal() {
        assert!(sanitize_subpath("../etc").is_err());
        assert!(sanitize_subpath("../../etc/passwd").is_err());
        assert!(sanitize_subpath("skills/../../etc").is_err());
        assert!(sanitize_subpath("a/b/../../../etc").is_err());
    }

    #[test]
    fn test_sanitize_subpath_rejects_backslash_traversal() {
        assert!(sanitize_subpath("..\\etc").is_err());
        assert!(sanitize_subpath("..\\..\\secret").is_err());
    }

    #[test]
    fn test_sanitize_subpath_allows_non_traversal_dots() {
        assert!(sanitize_subpath(".hidden").is_ok());
        assert!(sanitize_subpath("file.txt").is_ok());
        assert!(sanitize_subpath("path/to/.config").is_ok());
        assert!(sanitize_subpath("..skill").is_ok());
        assert!(sanitize_subpath("skill..").is_ok());
    }

    #[test]
    fn test_parse_rejects_github_tree_traversal() {
        let result = parse_source("https://github.com/owner/repo/tree/main/../../etc");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_rejects_gitlab_tree_traversal() {
        let result = parse_source("https://gitlab.com/owner/repo/-/tree/main/../../etc");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_rejects_shorthand_traversal() {
        let result = parse_source("owner/repo/../../etc");
        assert!(result.is_err());
    }

    #[test]
    fn test_get_owner_repo_ssh_no_path_returns_none() {
        let parsed = ParsedSource {
            source_type: SourceType::Git,
            url: "git@github.com:repo.git".to_string(),
            subpath: None,
            local_path: None,
            git_ref: None,
            ref_kind: None,
            skill_filter: None,
        };
        assert_eq!(get_owner_repo(&parsed), None);
    }

    // ── Fragment ref (#branch) tests ──

    #[test]
    fn test_fragment_ref_github_shorthand() {
        let result = parse_source("owner/repo#feature-branch").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.git_ref, Some("feature-branch".to_string()));
        assert_eq!(result.url, "https://github.com/owner/repo");
    }

    #[test]
    fn test_fragment_ref_with_skill_filter() {
        let result = parse_source("owner/repo#branch@skill-name").unwrap();
        assert_eq!(result.git_ref, Some("branch".to_string()));
        assert_eq!(result.skill_filter, Some("skill-name".to_string()));
    }

    #[test]
    fn test_fragment_ref_github_url() {
        let result = parse_source("https://github.com/owner/repo#v2.0").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.git_ref, Some("v2.0".to_string()));
    }

    #[test]
    fn test_fragment_ref_git_ssh() {
        let result = parse_source("git@github.com:owner/repo.git#develop").unwrap();
        assert_eq!(result.git_ref, Some("develop".to_string()));
    }

    #[test]
    fn test_ssh_url_git_source_with_fragment_ref() {
        let result =
            parse_source("ssh://git@git.example.com:7999/owner/repo.git#release-2026").unwrap();
        assert_eq!(result.source_type, SourceType::Git);
        assert_eq!(result.url, "ssh://git@git.example.com:7999/owner/repo.git");
        assert_eq!(result.git_ref.as_deref(), Some("release-2026"));
    }

    #[test]
    fn test_ssh_url_without_git_suffix_extracts_fragment_ref() {
        let result = parse_source("ssh://git@git.example.com/owner/repo#main").unwrap();
        assert_eq!(result.source_type, SourceType::Git);
        assert_eq!(result.url, "ssh://git@git.example.com/owner/repo");
        assert_eq!(result.git_ref.as_deref(), Some("main"));
    }

    #[test]
    fn test_ssh_url_without_git_suffix_extracts_fragment_ref_and_skill_filter() {
        let result = parse_source("ssh://git@git.example.com/owner/repo#main@demo-skill").unwrap();
        assert_eq!(result.source_type, SourceType::Git);
        assert_eq!(result.url, "ssh://git@git.example.com/owner/repo");
        assert_eq!(result.git_ref.as_deref(), Some("main"));
        assert_eq!(result.skill_filter.as_deref(), Some("demo-skill"));
    }

    #[test]
    fn test_get_owner_repo_ssh_url_with_port() {
        let parsed = parse_source("ssh://git@git.example.com:7999/org/team/repo.git").unwrap();
        assert_eq!(get_owner_repo(&parsed), Some("org/team/repo".to_string()));
    }

    #[test]
    fn test_non_git_url_fragment_remains_well_known_anchor() {
        let result = parse_source("https://example.com/docs#install").unwrap();
        assert_eq!(result.source_type, SourceType::WellKnown);
        assert_eq!(result.git_ref, None);
    }

    #[test]
    fn test_fragment_ref_github_prefix() {
        let result = parse_source("github:owner/repo#my-branch").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.git_ref, Some("my-branch".to_string()));
    }

    #[test]
    fn test_fragment_ref_gitlab_prefix() {
        let result = parse_source("gitlab:group/repo#my-branch").unwrap();
        assert_eq!(result.source_type, SourceType::GitLab);
        assert_eq!(result.git_ref, Some("my-branch".to_string()));
    }

    #[test]
    fn test_fragment_ref_not_extracted_for_wellknown() {
        let result = parse_source("https://example.com#anchor").unwrap();
        assert_eq!(result.source_type, SourceType::WellKnown);
        assert_eq!(result.git_ref, None);
    }

    #[test]
    fn test_fragment_ref_empty_fragment_ignored() {
        let result = parse_source("owner/repo#").unwrap();
        assert_eq!(result.git_ref, None);
    }

    #[test]
    fn test_fragment_ref_slash_in_branch() {
        let result = parse_source("owner/repo#feature/my-branch").unwrap();
        assert_eq!(result.git_ref, Some("feature/my-branch".to_string()));
    }

    #[test]
    fn test_fragment_ref_shorthand_with_subpath() {
        let result = parse_source("owner/repo/skills/foo#my-branch").unwrap();
        assert_eq!(result.source_type, SourceType::GitHub);
        assert_eq!(result.git_ref, Some("my-branch".to_string()));
        assert_eq!(result.subpath, Some("skills/foo".to_string()));
    }
}
