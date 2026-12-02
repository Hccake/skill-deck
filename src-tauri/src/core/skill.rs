// Skill 解析逻辑

use super::agent_definition::AgentId;
use super::local_lock::LocalSkillLockEntry;
use super::skill_lock::SkillLockEntry;
use super::skill_paths::find_skill_md_case_insensitive;
use super::update_metadata::{
    derive_update_capability, normalize_global_lock_entry, normalize_local_lock_entry,
};
use crate::error::AppError;
use serde::{Deserialize, Serialize};
use specta::Type;

/// Skill 元数据
/// 对应 CLI: Skill (types.ts:42-49)
#[derive(Debug, Clone, Deserialize)]
pub struct SkillMetadata {
    #[serde(default, deserialize_with = "deserialize_internal")]
    pub internal: bool,
}

fn deserialize_internal<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    let value = serde_yaml::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_yaml::Value::Bool(value) => value,
        serde_yaml::Value::String(value) => matches!(value.as_str(), "true" | "1"),
        _ => false,
    })
}

/// SKILL.md frontmatter 结构
/// 对应 CLI: parseSkillMd 返回的数据结构
#[derive(Debug, Clone, Deserialize)]
pub struct SkillFrontmatter {
    #[serde(default)]
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub metadata: Option<SkillMetadata>,
}

/// 解析已经由所属 Environment 读取的 SKILL.md 内容。
///
/// Discovery selector 通过该入口共享 Native 与 WSL 的 frontmatter 语义，
/// filesystem 访问仍由各自的 inventory collector 负责。
pub fn parse_skill_md_content(content: &str) -> Result<SkillFrontmatter, AppError> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    // 检查是否以 --- 开头
    if !content.starts_with("---") {
        return Err(AppError::InvalidSkillMd {
            message: "Missing frontmatter delimiter".to_string(),
        });
    }

    // 找到第二个 ---
    let rest = &content[3..];
    let end_pos = rest.find("---").ok_or_else(|| AppError::InvalidSkillMd {
        message: "Unclosed frontmatter delimiter".to_string(),
    })?;

    // 提取 YAML 部分（跳过开头的换行符）
    let yaml_content = rest[..end_pos].trim();

    // 解析 YAML
    let frontmatter: SkillFrontmatter = serde_yaml::from_str(yaml_content)?;

    // 验证必填字段
    if frontmatter.name.is_empty() {
        return Err(AppError::InvalidSkillMd {
            message: "Missing name field".to_string(),
        });
    }
    if frontmatter.description.is_empty() {
        return Err(AppError::InvalidSkillMd {
            message: "Missing description field".to_string(),
        });
    }

    Ok(frontmatter)
}

/// Sanitize skill 名称
/// 对应 CLI: sanitizeName (installer.ts:39-54)
pub fn sanitize_name(name: &str) -> String {
    let sanitized: String = name
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();

    // 合并连续的 -
    let mut result = String::new();
    let mut prev_hyphen = false;
    for c in sanitized.chars() {
        if c == '-' {
            if !prev_hyphen {
                result.push(c);
            }
            prev_hyphen = true;
        } else {
            result.push(c);
            prev_hyphen = false;
        }
    }

    // 去除首尾的 . 和 -
    let trimmed = result.trim_matches(|c| c == '.' || c == '-');

    if trimmed.is_empty() {
        "unnamed-skill".to_string()
    } else {
        trimmed.chars().take(255).collect()
    }
}

/// 已安装 Skill 的位置类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
#[specta(rename_all = "lowercase")]
pub enum InstalledSkillLocation {
    Global,
    Project,
}

/// 当前 Scope 引用的库版本，用于定位到对应库成员。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct InstalledLibraryVersion {
    pub library_id: String,
    pub library_name: String,
    pub skill_name: String,
}

/// 依赖安装记录提供的出处与声明者信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct SkillDependencyInfo {
    pub package_name: Option<String>,
    pub recorded_version: Option<String>,
    pub declared_by: Option<String>,
}

/// 已安装的直接 Skill 信息。
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
#[specta(rename_all = "camelCase")]
pub struct InstalledSkill {
    pub name: String,
    pub description: String,
    pub path: String,
    pub canonical_path: String,
    pub scope: InstalledSkillLocation,
    pub agents: Vec<AgentId>,
    /// 每次读取 Skill 时根据当前 runtime 和文件系统重新组装，不写入 skill-lock。
    /// 只包含当前已检测到并且实际能够读取该 Skill 的关联 Agent。
    pub associated_agents: Vec<AgentId>,
    /// 当前 Scope 中实际被引用的同名库版本。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_versions: Option<Vec<InstalledLibraryVersion>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance_error: Option<AppError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison_fingerprint: Option<String>,
    // 来自 skill-lock.json 的元数据
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_filter: Option<crate::core::source_filter::SourceFilterInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// 项目依赖提供内容或声明来源的信息；不授予依赖同步写入权限。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependency: Option<SkillDependencyInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_update: Option<bool>,
    /// 是否可直接执行更新
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_run_update: Option<bool>,
    /// 是否具备版本比较能力
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_check_for_updates: Option<bool>,
    /// 是否允许页面加载等自动触发进行检查
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_check_automatically: Option<bool>,
    /// 更新能力缺失原因
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_reason: Option<String>,
    /// 所属 plugin 名称
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_name: Option<String>,
    /// Git ref（branch/tag）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ref_kind: Option<crate::models::GitRefKind>,
    /// 来源仓库内的 Skill 相对路径，用于更新检查会话身份指纹
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_path: Option<String>,
    /// 默认可用 Agent 数量
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_available_agent_count: Option<u32>,
    /// 已独立适配 Agent 数量
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_adapted_agent_count: Option<u32>,
    /// 可清理的额外 Agent Skill 安装项数量（可能是链接或副本）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_copy_count: Option<u32>,
    /// 默认可用 Agents
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_available_agents: Option<Vec<AgentId>>,
    /// 需要/已有单独适配的 Agents
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_adapted_agents: Option<Vec<AgentId>>,
    /// 当前存在额外 Agent Skill 安装项的 Agents（可能是链接或副本）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_copy_agents: Option<Vec<AgentId>>,
    /// 当前只通过 Agent Skill 安装项使用的 Agents
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_only_agents: Option<Vec<AgentId>>,
    /// 需要额外保留到 Agent 专用 Skill 目录的默认可用 Agents
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_copy_agents: Option<Vec<AgentId>>,
}

impl InstalledSkill {
    /// 从 global lock entry 填充元数据
    pub fn with_lock_entry(
        mut self,
        entry: Option<&SkillLockEntry>,
        context: crate::core::InstallationRecordContext,
    ) -> Self {
        if let Some(e) = entry {
            let mut metadata = normalize_global_lock_entry(e);
            metadata.record_context = context;
            self.source_type = Some(e.source_type.clone());
            self.source_filter = Some(crate::core::source_filter::SourceFilterInfo::from_metadata(
                &metadata,
            ));
            self.comparison_fingerprint = Some(metadata.comparison_fingerprint(&self.name));
            self.source = Some(e.source.clone());
            self.source_url = metadata.source_url.clone();
            self.installed_at = Some(e.installed_at.clone());
            self.updated_at = Some(e.updated_at.clone());
            self.plugin_name = e.plugin_name.clone();
            self.git_ref = e.ref_name.clone();
            self.ref_kind = e.ref_kind;
            if self.ref_kind.is_none() {
                if let Some(reference) = &self.git_ref {
                    let (value, kind) = crate::models::GitRefKind::from_transport(reference);
                    self.git_ref = Some(value);
                    self.ref_kind = kind;
                }
            }
            self.skill_path = e.skill_path.clone();

            let capability = derive_update_capability(&metadata);
            self.can_run_update = Some(capability.can_run_update);
            self.can_check_for_updates = Some(capability.can_check_for_updates);
            self.can_check_automatically = Some(capability.can_check_automatically);
            self.update_reason = capability.reason;
            if e.source_type == "download" {
                self.git_ref = None;
                self.ref_kind = None;
                let display = crate::core::source_display::download_source_display(
                    &e.source,
                    Some(&e.source_url),
                );
                self.source = Some(display.label);
                self.source_url = display.openable_url;
            }
        }
        self
    }

    /// 从 local lock entry 填充元数据（项目级）
    pub fn with_local_lock_entry(
        mut self,
        entry: Option<&LocalSkillLockEntry>,
        context: crate::core::InstallationRecordContext,
    ) -> Self {
        if let Some(e) = entry {
            self.source_type = Some(e.source_type.clone());
            let mut metadata = normalize_local_lock_entry(e);
            metadata.record_context = context;
            self.source_filter = Some(crate::core::source_filter::SourceFilterInfo::from_metadata(
                &metadata,
            ));
            self.comparison_fingerprint = Some(metadata.comparison_fingerprint(&self.name));
            self.source = Some(e.source.clone());
            self.source_url = metadata.source_url.clone();
            let package_source = e.source_type == "node_modules";
            self.dependency = (package_source || e.via.is_some()).then(|| SkillDependencyInfo {
                package_name: package_source.then(|| e.source.clone()),
                recorded_version: package_source.then(|| e.version.clone()).flatten(),
                declared_by: e.via.clone(),
            });
            if package_source {
                self.source_url = None;
            }
            self.plugin_name = e.plugin_name.clone();
            self.git_ref = e.ref_name.clone();
            self.ref_kind = e.ref_kind;
            if self.ref_kind.is_none() {
                if let Some(reference) = &self.git_ref {
                    let (value, kind) = crate::models::GitRefKind::from_transport(reference);
                    self.git_ref = Some(value);
                    self.ref_kind = kind;
                }
            }
            self.skill_path = e.skill_path.clone();

            let capability = derive_update_capability(&metadata);
            self.can_run_update = Some(capability.can_run_update);
            self.can_check_for_updates = Some(capability.can_check_for_updates);
            self.can_check_automatically = Some(capability.can_check_automatically);
            self.update_reason = capability.reason;
            if e.source_type == "download" {
                self.git_ref = None;
                self.ref_kind = None;
                let display = crate::core::source_display::download_source_display(
                    &e.source,
                    e.source_url.as_deref(),
                );
                self.source = Some(display.label);
                self.source_url = display.openable_url;
            }
        }
        self
    }
}

/// Read the markdown body of SKILL.md, stripping YAML frontmatter.
/// Takes the skill's canonical directory path.
pub fn read_skill_content(canonical_path: &str) -> Result<String, AppError> {
    let canonical_dir = std::path::Path::new(canonical_path);
    let skill_md = find_skill_md_case_insensitive(canonical_dir)
        .unwrap_or_else(|| canonical_dir.join("SKILL.md"));
    let content = std::fs::read_to_string(&skill_md).map_err(|_| AppError::PathNotFound {
        path: skill_md.to_string_lossy().to_string(),
    })?;

    Ok(skill_content_from_markdown(&content))
}

pub fn skill_content_from_markdown(content: &str) -> String {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    if let Some(stripped) = content.strip_prefix("---") {
        if let Some(end) = stripped.find("---") {
            let body_start = 3 + end + 3;
            return content[body_start..]
                .trim_start_matches(['\r', '\n'])
                .to_string();
        }
    }

    content.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_parse_valid_skill_md() {
        let content = r#"---
name: test-skill
description: A test skill
---

# Test Skill

Content here.
"#;
        let result = parse_skill_md_content(content).unwrap();
        assert_eq!(result.name, "test-skill");
        assert_eq!(result.description, "A test skill");
    }

    #[test]
    fn bom_skill_metadata_and_body_support_both_line_endings() {
        for prefix in ["", "\u{feff}"] {
            for newline in ["\n", "\r\n"] {
                let document = format!(
                    "{prefix}---{newline}name: toolkit{newline}description: Toolkit{newline}---{newline}{newline}# Toolkit{newline}"
                );
                let parsed = parse_skill_md_content(&document).unwrap();
                assert_eq!(parsed.name, "toolkit");
                assert_eq!(
                    skill_content_from_markdown(&document),
                    format!("# Toolkit{newline}")
                );
            }
        }
        for invalid in [
            "\u{feff}# Missing metadata",
            "\u{feff}---\nname: toolkit\n---\n",
            "\u{feff}---\ndescription: Toolkit\n---\n",
        ] {
            assert!(parse_skill_md_content(invalid).is_err());
        }
    }

    #[test]
    fn internal_metadata_uses_cli_boolean_and_string_semantics() {
        for (value, internal) in [
            ("true", true),
            ("\"true\"", true),
            ("\"1\"", true),
            ("false", false),
            ("\"false\"", false),
            ("\"0\"", false),
            ("\"\"", false),
            ("\"True\"", false),
            ("\"TRUE\"", false),
            ("\" true \"", false),
            ("1", false),
            ("0", false),
            ("null", false),
            ("[]", false),
            ("{}", false),
        ] {
            let content = format!(
                "---\nname: demo\ndescription: Demo\nmetadata:\n  internal: {value}\n---\nbody"
            );
            let parsed = parse_skill_md_content(&content)
                .unwrap_or_else(|error| panic!("{value}: {error:?}"));
            assert_eq!(parsed.metadata.unwrap().internal, internal, "{value}");
        }
        for metadata in ["", "metadata: {}\n"] {
            let content = format!("---\nname: demo\ndescription: Demo\n{metadata}---\nbody");
            assert!(!parse_skill_md_content(&content)
                .unwrap()
                .metadata
                .is_some_and(|value| value.internal));
        }
    }

    #[test]
    fn test_parse_skill_md_with_metadata() {
        let content = r#"---
name: internal-skill
description: An internal skill
metadata:
  internal: true
---

Content.
"#;
        let result = parse_skill_md_content(content).unwrap();
        assert_eq!(result.name, "internal-skill");
        assert!(result.metadata.unwrap().internal);
    }

    #[test]
    fn test_parse_missing_frontmatter() {
        let content = "# No frontmatter\n\nJust content.";
        let result = parse_skill_md_content(content);
        assert!(result.is_err());
    }

    #[test]
    fn skill_content_from_markdown_strips_frontmatter() {
        let content = "---\nname: toolkit\ndescription: Toolkit\n---\n\n# Toolkit\n";

        assert_eq!(skill_content_from_markdown(content), "# Toolkit\n");
        assert_eq!(skill_content_from_markdown("# Plain\n"), "# Plain\n");
    }

    #[test]
    fn test_sanitize_name_basic() {
        assert_eq!(sanitize_name("Hello World"), "hello-world");
        assert_eq!(sanitize_name("my_skill.v2"), "my_skill.v2");
        assert_eq!(sanitize_name("---test---"), "test");
        assert_eq!(sanitize_name("UPPERCASE"), "uppercase");
    }

    #[test]
    fn test_sanitize_name_special_chars() {
        assert_eq!(sanitize_name("skill@v1!"), "skill-v1");
        assert_eq!(sanitize_name("../path/traversal"), "path-traversal");
        assert_eq!(sanitize_name(""), "unnamed-skill");
    }

    #[test]
    fn test_sanitize_name_consecutive_hyphens() {
        assert_eq!(sanitize_name("a  b  c"), "a-b-c");
        assert_eq!(sanitize_name("a---b"), "a-b");
    }

    #[test]
    fn test_with_local_lock_entry_prefers_explicit_source_url() {
        let entry = LocalSkillLockEntry {
            version: None,
            via: None,
            source: "owner/private-repo".to_string(),
            ref_name: None,
            ref_kind: None,
            source_type: "github".to_string(),
            source_url: Some("git@github.com:owner/private-repo.git".to_string()),
            well_known_digest: None,
            computed_hash: "abc123".to_string(),
            remote_hash: None,
            skill_path: None,
            subagents: None,
            plugin_name: None,
        };
        let skill = InstalledSkill {
            dependency: None,
            name: "ssh-skill".to_string(),
            description: "SSH skill".to_string(),
            path: String::new(),
            canonical_path: String::new(),
            scope: InstalledSkillLocation::Project,
            agents: Vec::new(),
            associated_agents: Vec::new(),
            library_versions: None,
            maintenance_error: None,
            comparison_fingerprint: None,
            source: None,
            source_type: None,
            source_filter: None,
            source_url: None,
            installed_at: None,
            updated_at: None,
            has_update: None,
            can_run_update: None,
            can_check_for_updates: None,
            can_check_automatically: None,
            update_reason: None,
            plugin_name: None,
            git_ref: None,
            ref_kind: None,
            skill_path: None,
            default_available_agent_count: None,
            private_adapted_agent_count: None,
            duplicate_copy_count: None,
            default_available_agents: None,
            private_adapted_agents: None,
            duplicate_copy_agents: None,
            private_only_agents: None,
            private_copy_agents: None,
        }
        .with_local_lock_entry(
            Some(&entry),
            crate::core::InstallationRecordContext::new(
                crate::core::ContentBaselineFormat::Project,
            ),
        );

        assert_eq!(
            skill.source_url.as_deref(),
            Some("git@github.com:owner/private-repo.git")
        );
        let previous = serde_json::to_value(&skill).unwrap();
        let mut updated_entry = entry.clone();
        updated_entry.remote_hash = Some("46f615e41015f565eddfa2846e7b32c13f4cc5a1".to_string());
        let updated = serde_json::to_value(skill.with_local_lock_entry(
            Some(&updated_entry),
            crate::core::InstallationRecordContext::new(
                crate::core::ContentBaselineFormat::Project,
            ),
        ))
        .unwrap();
        assert!(previous["comparisonFingerprint"].is_string());
        assert_ne!(
            previous["comparisonFingerprint"],
            updated["comparisonFingerprint"]
        );
    }

    #[test]
    fn test_with_local_lock_entry_does_not_invent_source_url_for_empty_source() {
        let entry = LocalSkillLockEntry {
            version: None,
            via: None,
            source: String::new(),
            ref_name: None,
            ref_kind: None,
            source_type: "github".to_string(),
            source_url: None,
            well_known_digest: None,
            computed_hash: String::new(),
            remote_hash: Some("tree123".to_string()),
            skill_path: Some("skills/demo/SKILL.md".to_string()),
            subagents: None,
            plugin_name: None,
        };

        let skill = InstalledSkill {
            name: "demo".to_string(),
            dependency: None,
            description: "Demo".to_string(),
            path: String::new(),
            canonical_path: String::new(),
            scope: InstalledSkillLocation::Project,
            agents: Vec::new(),
            associated_agents: Vec::new(),
            library_versions: None,
            maintenance_error: None,
            comparison_fingerprint: None,
            source: None,
            source_type: None,
            source_filter: None,
            source_url: None,
            installed_at: None,
            updated_at: None,
            has_update: None,
            can_run_update: None,
            can_check_for_updates: None,
            can_check_automatically: None,
            update_reason: None,
            plugin_name: None,
            git_ref: None,
            ref_kind: None,
            skill_path: None,
            default_available_agent_count: None,
            private_adapted_agent_count: None,
            duplicate_copy_count: None,
            default_available_agents: None,
            private_adapted_agents: None,
            duplicate_copy_agents: None,
            private_only_agents: None,
            private_copy_agents: None,
        }
        .with_local_lock_entry(
            Some(&entry),
            crate::core::InstallationRecordContext::new(
                crate::core::ContentBaselineFormat::Project,
            ),
        );

        assert_eq!(skill.source_url, None);
        assert_eq!(skill.skill_path.as_deref(), Some("skills/demo/SKILL.md"));
    }

    #[test]
    fn test_read_skill_content_returns_body_without_frontmatter() {
        let content =
            "---\nname: test\ndescription: A test\n---\n\n# Test Skill\n\nBody content here.\n";
        let dir = tempdir().unwrap();
        let skill_dir = dir.path().join("test-skill");
        fs::create_dir(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), content).unwrap();

        let result = read_skill_content(&skill_dir.to_string_lossy()).unwrap();
        assert!(result.starts_with("# Test Skill"));
        assert!(result.contains("Body content here."));
        assert!(!result.contains("---"));
        assert!(!result.contains("name: test"));
    }

    #[test]
    fn test_read_skill_content_missing_skill_md() {
        let dir = tempdir().unwrap();
        let result = read_skill_content(&dir.path().to_string_lossy());
        assert!(result.is_err());
    }

    #[test]
    fn test_read_skill_content_no_frontmatter() {
        let dir = tempdir().unwrap();
        let skill_dir = dir.path().join("plain");
        fs::create_dir(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "# Just content\n\nNo frontmatter.",
        )
        .unwrap();

        let result = read_skill_content(&skill_dir.to_string_lossy()).unwrap();
        assert!(result.starts_with("# Just content"));
    }
}
