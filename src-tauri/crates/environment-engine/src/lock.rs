mod writer;
pub use writer::Writer;

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockSchema {
    Global,
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryMutation {
    Replace {
        key: String,
        replacement: Value,
    },
    Remove {
        key: String,
    },
    MoveAndReplace {
        from: String,
        to: String,
        replacement: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockMutation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_conversion: Option<ProjectLockConversion>,
    pub schema: LockSchema,
    pub entry: EntryMutation,
    pub root_replacements: BTreeMap<String, Value>,
    pub expected_entries: BTreeMap<String, Option<Value>>,
    pub expected_roots: BTreeMap<String, Option<Value>>,
}

/// 首次保存旧项目时核对整份原记录，并同时转换所有内容摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLockConversion {
    pub original: Value,
    pub computed_hashes: BTreeMap<String, String>,
}

impl ProjectLockConversion {
    pub fn current_document(&self) -> Result<Value, LockError> {
        let invalid = || LockError::InvalidDocument {
            message: "invalid project lock conversion".into(),
        };
        if self.original.get("version").and_then(Value::as_u64) != Some(1) {
            return Err(invalid());
        }
        let mut current = self.original.clone();
        let skills = current
            .get_mut("skills")
            .and_then(Value::as_object_mut)
            .ok_or_else(invalid)?;
        if skills.len() != self.computed_hashes.len() {
            return Err(invalid());
        }
        for (name, record) in skills {
            let hash = self.computed_hashes.get(name).ok_or_else(invalid)?;
            if !hash.is_empty()
                && (hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
            {
                return Err(invalid());
            }
            record
                .as_object_mut()
                .ok_or_else(invalid)?
                .insert("computedHash".into(), Value::String(hash.clone()));
        }
        current["version"] = Value::from(2);
        Ok(current)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockReceipt {
    pub entries: BTreeMap<String, Option<Value>>,
    pub roots: BTreeMap<String, Option<Value>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedLock {
    pub bytes: Vec<u8>,
    pub receipt: LockReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockError {
    InvalidDocument { message: String },
    UnsupportedSchema { version: u64, supported: u64 },
    MissingExpectedEntry { key: String },
    MissingExpectedRoot { field: String },
    EntryConflict { key: String },
    RootConflict { field: String },
}

impl fmt::Display for LockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for LockError {}

/// CLI 别名记录使用安装名作键，skillName 保存来源中的原名。
pub fn source_alias<'a>(key: &str, record: &'a Value) -> Option<&'a str> {
    record
        .get("skillName")?
        .as_str()
        .filter(|name| !name.trim().is_empty() && *name != key)
}

/// 显式声明的摘要范围由写入方解释，空值和未知值也不能当作完整目录摘要。
pub fn has_declared_hash_scope(record: &Value) -> bool {
    record.get("computedHashScope").is_some()
}

pub fn protects_content(key: &str, record: &Value) -> bool {
    record.get("commit").is_some()
        || has_declared_hash_scope(record)
        || source_alias(key, record).is_some()
}

/// 只有普通 Git 目录安装可以随同一来源的内容一起推进提交。
pub fn tracked_git_commit<'a>(key: &str, record: &'a Value) -> Option<&'a str> {
    if !matches!(
        record.get("sourceType")?.as_str()?,
        "git" | "github" | "gitlab"
    ) || has_declared_hash_scope(record)
        || record
            .get("via")
            .is_some_and(|via| via.as_str().is_none_or(|name| name.trim().is_empty()))
        || record.get("version").is_some()
        || record.get("eveHash").is_some()
        || source_alias(key, record).is_some()
    {
        return None;
    }
    record
        .get("commit")?
        .as_str()
        .filter(|id| crate::git_ref::is_full_commit(id))
}

/// 预览和提交共用此判断。已记录的 Git 提交只能由同一来源的已验证提交替换。
pub fn can_replace_content(key: &str, record: &Value, replacement: Option<&Value>) -> bool {
    if !protects_content(key, record) {
        return true;
    }
    replacement.is_some_and(|next| {
        tracked_git_commit(key, record).is_some()
            && tracked_git_commit(key, next).is_some()
            && record.get("source") == next.get("source")
            && record.get("sourceType") == next.get("sourceType")
            && record
                .get("sourceUrl")
                .and_then(Value::as_str)
                .is_none_or(|url| next.get("sourceUrl").and_then(Value::as_str) == Some(url))
    })
}

fn placement_only(current: &Value, replacement: &Value) -> bool {
    let fields = |value: &Value| {
        value.as_object().map(|object| {
            let mut object = object.clone();
            object.remove("installMode");
            object.remove("subagents");
            object
        })
    };
    fields(current) == fields(replacement)
}

pub fn apply(
    current: Option<&[u8]>,
    legacy: Option<&[u8]>,
    mutation: &LockMutation,
) -> Result<AppliedLock, LockError> {
    let mut document = load_document(current, legacy, mutation.schema)?;
    if let Some(conversion) = &mutation.project_conversion {
        if mutation.schema != LockSchema::Project {
            return Err(LockError::InvalidDocument {
                message: "only project records can be converted".into(),
            });
        }
        if document.root != conversion.original {
            return Err(LockError::RootConflict {
                field: "skills".into(),
            });
        }
        document.root = conversion.current_document()?;
    }
    if mutation.schema == LockSchema::Project
        && mutation
            .root_replacements
            .get("version")
            .is_some_and(|version| document.root.get("version") != Some(version))
    {
        return Err(LockError::InvalidDocument {
            message: "project format changes require complete content hash conversion".into(),
        });
    }
    if mutation.schema == LockSchema::Project && !mutation.expected_roots.contains_key("version") {
        return Err(LockError::MissingExpectedRoot {
            field: "version".into(),
        });
    }
    // 旧键迁移只允许涉及本次变更的键。其他同目录记录即使在预览中出现过，也不能共用写入权限。
    let affected = affected_keys(&mutation.entry);
    let directories = guarded_directories(
        &mutation.entry,
        mutation
            .expected_entries
            .iter()
            .filter_map(|(key, value)| value.is_none().then_some(key.as_str())),
    );
    for key in document.skills().keys() {
        if !affected.contains(&key.as_str())
            && directories.contains(&crate::directory::skill_directory_name(key))
        {
            return Err(LockError::EntryConflict { key: key.clone() });
        }
    }
    for key in affected {
        let expected =
            mutation
                .expected_entries
                .get(key)
                .ok_or_else(|| LockError::MissingExpectedEntry {
                    key: key.to_string(),
                })?;
        document.validate_entry(key, expected)?;
        if let Some(record) = document
            .entry(key)
            .filter(|record| protects_content(key, record))
        {
            let allowed = match &mutation.entry {
                EntryMutation::Remove { .. } => true,
                EntryMutation::Replace { replacement, .. } => {
                    placement_only(record, replacement)
                        || can_replace_content(key, record, Some(replacement))
                }
                EntryMutation::MoveAndReplace {
                    from,
                    to,
                    replacement,
                } => {
                    key == from
                        && document.entry(to).is_none()
                        && (crate::directory::legacy_directory_name(to) == *from
                            || crate::directory::skill_directory_name(to) == *from)
                        && can_replace_content(from, record, Some(replacement))
                }
            };
            if !allowed {
                return Err(LockError::EntryConflict { key: key.into() });
            }
        }
    }
    for (field, expected) in &mutation.expected_roots {
        if document.root.get(field) != expected.as_ref() {
            return Err(LockError::RootConflict {
                field: field.clone(),
            });
        }
    }
    match &mutation.entry {
        EntryMutation::Replace { key, replacement } => {
            document.replace_entry(mutation.schema, key, replacement.clone())
        }
        EntryMutation::Remove { key } => document.remove_entry(key),
        EntryMutation::MoveAndReplace {
            from,
            to,
            replacement,
        } => document.move_and_replace(mutation.schema, from, to, replacement.clone()),
    }
    for (field, replacement) in &mutation.root_replacements {
        let expected =
            mutation
                .expected_roots
                .get(field)
                .ok_or_else(|| LockError::MissingExpectedRoot {
                    field: field.clone(),
                })?;
        document.replace_root(field, expected, replacement.clone())?;
    }
    let receipt = LockReceipt {
        entries: mutation
            .expected_entries
            .keys()
            .chain(
                mutation
                    .project_conversion
                    .iter()
                    .flat_map(|conversion| conversion.computed_hashes.keys()),
            )
            .map(|key| (key.clone(), document.entry(key).cloned()))
            .collect(),
        roots: mutation
            .expected_roots
            .keys()
            .map(|field| (field.clone(), document.root.get(field).cloned()))
            .collect(),
    };
    let mut bytes = serde_json::to_vec_pretty(&document.root).map_err(json_error)?;
    bytes.push(b'\n');
    ensure_supported_schema(&document.root, mutation.schema)?;
    Ok(AppliedLock { bytes, receipt })
}

/// 只把本项涉及的原名和旧目录键纳入复核，避免无关记录影响当前操作。
pub fn guarded_directories<'a>(
    entry: &EntryMutation,
    absent: impl Iterator<Item = &'a str>,
) -> Vec<String> {
    let keys = affected_keys(entry);
    let mut directories = keys
        .iter()
        .map(|key| crate::directory::skill_directory_name(key))
        .collect::<Vec<_>>();
    for key in absent {
        if !keys.contains(&key)
            && keys.iter().any(|name| {
                (!name.is_ascii() && crate::directory::legacy_directory_name(name) == key)
                    || (!key.is_ascii() && crate::directory::legacy_directory_name(key) == *name)
            })
        {
            directories.push(crate::directory::skill_directory_name(key));
        }
    }
    directories
}

fn affected_keys(entry: &EntryMutation) -> Vec<&str> {
    match entry {
        EntryMutation::Replace { key, .. } | EntryMutation::Remove { key } => vec![key],
        EntryMutation::MoveAndReplace { from, to, .. } => vec![from, to],
    }
}

fn load_document(
    current: Option<&[u8]>,
    legacy: Option<&[u8]>,
    schema: LockSchema,
) -> Result<Document, LockError> {
    if let Some(bytes) = current {
        return read_document(bytes, schema).map(|root| Document { root });
    }
    let Some(bytes) = legacy else {
        return Ok(Document::empty(schema));
    };
    match schema {
        LockSchema::Global => read_document(bytes, schema).map(|root| Document { root }),
        LockSchema::Project => convert_legacy_project_document(Document::parse(bytes)?.root)
            .map(|root| Document { root }),
    }
}

/// 按记录所属范围读取；旧全局记录直接转换为当前字段，不读取安装目录。
pub fn read_document(bytes: &[u8], schema: LockSchema) -> Result<Value, LockError> {
    let root = read_document_for_display(bytes, schema)?;
    if schema == LockSchema::Global
        && root["skills"]
            .as_object()
            .expect("validated skills")
            .values()
            .any(|record| !record.is_object())
    {
        return Err(LockError::InvalidDocument {
            message: "lock skill must be a JSON object".into(),
        });
    }
    Ok(root)
}

/// 展示时保留损坏的条目，让调用方标识不完整结果；写入使用严格读取入口。
pub fn read_document_for_display(bytes: &[u8], schema: LockSchema) -> Result<Value, LockError> {
    let mut document = Document::parse(bytes)?;
    ensure_supported_schema(&document.root, schema)?;
    if schema == LockSchema::Global {
        let version = document.root["version"]
            .as_u64()
            .expect("validated version");
        for fields in document
            .skills_mut()
            .values_mut()
            .filter_map(Value::as_object_mut)
        {
            if version < schema.current_version() {
                if !fields.get("skillFolderHash").is_some_and(Value::is_string) {
                    fields.insert("skillFolderHash".into(), Value::String(String::new()));
                }
                fields.remove("contentHash");
            }
        }
        document.root["version"] = Value::from(schema.current_version());
    }
    Ok(document.root)
}

fn ensure_supported_schema(value: &Value, schema: LockSchema) -> Result<(), LockError> {
    let version = value
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| LockError::InvalidDocument {
            message: "lock version is missing".to_string(),
        })?;
    let supported = schema.current_version();
    if version == 0 {
        return Err(LockError::InvalidDocument {
            message: "lock version must be positive".into(),
        });
    }
    if version > supported {
        Err(LockError::UnsupportedSchema { version, supported })
    } else {
        Ok(())
    }
}

struct Document {
    root: Value,
}

impl Document {
    fn parse(bytes: &[u8]) -> Result<Self, LockError> {
        let root: Value = serde_json::from_slice(bytes).map_err(json_error)?;
        Self::from_value(root)
    }

    fn from_value(root: Value) -> Result<Self, LockError> {
        let object = root.as_object().ok_or_else(|| LockError::InvalidDocument {
            message: "lock root must be a JSON object".to_string(),
        })?;
        if !object.get("skills").is_some_and(Value::is_object) {
            return Err(LockError::InvalidDocument {
                message: "lock skills must be a JSON object".to_string(),
            });
        }
        Ok(Self { root })
    }

    fn empty(schema: LockSchema) -> Self {
        Self {
            root: serde_json::json!({ "version": schema.current_version(), "skills": {} }),
        }
    }

    fn skills(&self) -> &Map<String, Value> {
        self.root["skills"]
            .as_object()
            .expect("validated lock skills")
    }

    fn skills_mut(&mut self) -> &mut Map<String, Value> {
        self.root["skills"]
            .as_object_mut()
            .expect("validated lock skills")
    }

    fn entry(&self, key: &str) -> Option<&Value> {
        self.skills().get(key)
    }

    fn validate_entry(&self, key: &str, expected: &Option<Value>) -> Result<(), LockError> {
        if self.entry(key) == expected.as_ref() {
            Ok(())
        } else {
            Err(LockError::EntryConflict {
                key: key.to_string(),
            })
        }
    }

    fn replace_entry(&mut self, schema: LockSchema, key: &str, replacement: Value) {
        let replacement = merge_entry_fields(schema, self.entry(key), replacement);
        self.skills_mut().insert(key.to_string(), replacement);
    }

    fn remove_entry(&mut self, key: &str) {
        self.skills_mut().remove(key);
    }

    fn move_and_replace(&mut self, schema: LockSchema, from: &str, to: &str, replacement: Value) {
        let mut merged = merge_entry_fields(schema, self.entry(from), replacement);
        // 旧键下的同名字段只重复了目录名。迁移后保留它会把普通安装变为别名。
        // 真正的别名已由 apply 在旧键上保护。
        if let Some(fields) = merged.as_object_mut() {
            if fields.get("skillName").and_then(Value::as_str) == Some(from) {
                fields.remove("skillName");
            }
        }
        self.skills_mut().remove(from);
        self.skills_mut().insert(to.to_string(), merged);
    }

    fn replace_root(
        &mut self,
        field: &str,
        expected: &Option<Value>,
        replacement: Value,
    ) -> Result<(), LockError> {
        if self.root.get(field) != expected.as_ref() {
            return Err(LockError::RootConflict {
                field: field.to_string(),
            });
        }
        self.root
            .as_object_mut()
            .expect("validated lock root")
            .insert(field.to_string(), replacement);
        Ok(())
    }
}

impl LockSchema {
    pub fn current_version(self) -> u64 {
        match self {
            Self::Global => 3,
            Self::Project => 2,
        }
    }
}

fn merge_entry_fields(schema: LockSchema, current: Option<&Value>, replacement: Value) -> Value {
    let known_fields: &[&str] = match schema {
        LockSchema::Global => &[
            "installMode",
            "source",
            "sourceType",
            "sourceUrl",
            "ref",
            "refKind",
            "skillPath",
            "skillFolderHash",
            "installedAt",
            "updatedAt",
            "pluginName",
            "sourceBaseUrl",
            "wellKnownDigest",
        ],
        LockSchema::Project => &[
            "installMode",
            "source",
            "ref",
            "refKind",
            "sourceType",
            "sourceUrl",
            "computedHash",
            "remoteHash",
            "skillPath",
            "subagents",
            "pluginName",
            "wellKnownDigest",
            "version",
            "via",
        ],
    };
    match (current.and_then(Value::as_object), replacement) {
        (current, Value::Object(replacement)) => {
            let mut merged = current.cloned().unwrap_or_default();
            for field in known_fields {
                merged.remove(*field);
            }
            merged.extend(replacement);
            Value::Object(merged)
        }
        (_, replacement) => replacement,
    }
}

/// 将旧项目路径中的全局格式记录转换为项目 v1，内容摘要由应用核验后转换。
pub fn convert_legacy_project_document(root: Value) -> Result<Value, LockError> {
    let document = Document::from_value(root)?;
    ensure_supported_schema(&document.root, LockSchema::Global)?;
    let mut root =
        document
            .root
            .as_object()
            .cloned()
            .ok_or_else(|| LockError::InvalidDocument {
                message: "lock root must be a JSON object".to_string(),
            })?;
    root.insert("version".to_string(), Value::from(1));
    for field in ["dismissed", "lastSelectedAgents", "defaultTargetAgents"] {
        root.remove(field);
    }
    let skills = root
        .get_mut("skills")
        .and_then(Value::as_object_mut)
        .expect("validated lock skills");
    for entry in skills.values_mut() {
        let Some(current) = entry.as_object().cloned() else {
            continue;
        };
        let mut replacement = Map::new();
        for field in [
            "source",
            "ref",
            "refKind",
            "sourceType",
            "sourceUrl",
            "skillPath",
            "pluginName",
        ] {
            if let Some(value) = current.get(field) {
                replacement.insert(field.to_string(), value.clone());
            }
        }
        replacement.insert("computedHash".to_string(), Value::String(String::new()));
        if let Some(remote_hash) = current
            .get("skillFolderHash")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            replacement.insert(
                "remoteHash".to_string(),
                Value::String(remote_hash.to_string()),
            );
        }
        *entry = merge_entry_fields(
            LockSchema::Global,
            Some(&Value::Object(current)),
            Value::Object(replacement),
        );
    }
    Ok(Value::Object(root))
}

fn json_error(error: serde_json::Error) -> LockError {
    LockError::InvalidDocument {
        message: error.to_string(),
    }
}
