use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde_json::{Map, Value};

use crate::error::{AppError, LockConflictTarget};

pub use environment_engine::lock::LockSchema;

#[derive(Debug, Clone, PartialEq)]
pub struct LockEntrySnapshot(Option<Value>);

#[derive(Debug, Clone, PartialEq)]
pub struct LockRootSnapshot(Option<Value>);

impl LockEntrySnapshot {
    pub(crate) fn from_value(value: Option<Value>) -> Self {
        Self(value)
    }

    pub fn value(&self) -> Option<&Value> {
        self.0.as_ref()
    }
}

impl LockRootSnapshot {
    pub(crate) fn from_value(value: Option<Value>) -> Self {
        Self(value)
    }

    pub fn value(&self) -> Option<&Value> {
        self.0.as_ref()
    }
}

#[derive(Debug, Clone)]
pub struct LosslessLockDocument {
    root: Value,
    directory_keys: OnceLock<BTreeMap<String, Vec<String>>>,
    project_conversion: Option<environment_engine::lock::ProjectLockConversion>,
}

impl LosslessLockDocument {
    pub fn parse_scoped(bytes: &[u8], schema: LockSchema) -> Result<Self, AppError> {
        let root =
            environment_engine::lock::read_document(bytes, schema).map_err(map_document_error)?;
        Ok(Self::new(root))
    }

    pub fn parse_for_display(bytes: &[u8], schema: LockSchema) -> Result<Self, AppError> {
        let root = environment_engine::lock::read_document_for_display(bytes, schema)
            .map_err(map_document_error)?;
        Ok(Self::new(root))
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, AppError> {
        let root: Value = serde_json::from_slice(bytes)?;
        let object = root.as_object().ok_or_else(|| AppError::Json {
            message: "lock root must be a JSON object".to_string(),
        })?;
        if !object.get("skills").is_some_and(Value::is_object) {
            return Err(AppError::Json {
                message: "lock skills must be a JSON object".to_string(),
            });
        }
        Ok(Self::new(root))
    }

    pub fn empty(schema: LockSchema) -> Self {
        Self::new(serde_json::json!({ "version": schema.current_version(), "skills": {} }))
    }

    fn new(root: Value) -> Self {
        Self {
            root,
            project_conversion: None,
            directory_keys: OnceLock::new(),
        }
    }

    /// 只读检查在计算旧摘要之前缩小记录范围，原名和旧目录名都参与冲突判断。
    pub(crate) fn select_for_check(&mut self, keys: &std::collections::BTreeSet<String>) {
        self.directory_keys.take();
        self.root["skills"]
            .as_object_mut()
            .expect("validated skills")
            .retain(|key, _| keys.contains(key));
    }

    pub fn convert_project_hashes(
        &mut self,
        computed_hashes: std::collections::BTreeMap<String, String>,
    ) -> Result<(), AppError> {
        let conversion = environment_engine::lock::ProjectLockConversion {
            original: self.root.clone(),
            computed_hashes,
        };
        self.root =
            conversion
                .current_document()
                .map_err(|error| AppError::ConfigurationCorrupted {
                    message: error.to_string(),
                })?;
        self.project_conversion = Some(conversion);
        Ok(())
    }

    pub fn project_conversion(&self) -> Option<&environment_engine::lock::ProjectLockConversion> {
        self.project_conversion.as_ref()
    }

    pub fn original_value(&self) -> &Value {
        self.project_conversion
            .as_ref()
            .map_or(&self.root, |conversion| &conversion.original)
    }

    pub fn version(&self) -> Result<u64, AppError> {
        self.root
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| AppError::ConfigurationCorrupted {
                message: "lock version is missing".into(),
            })
    }

    pub fn require_content_writable(
        &self,
        key: &str,
        replacement: Option<&Value>,
    ) -> Result<(), AppError> {
        if self.skills().get(key).is_some_and(|record| {
            !environment_engine::lock::can_replace_content(key, record, replacement)
        }) {
            return Err(AppError::CapabilityUnavailable {
                capability: "installedSkillContentWrite".into(),
                path: None,
            });
        }
        Ok(())
    }

    pub fn entry_snapshot(&self, skill_name: &str) -> LockEntrySnapshot {
        LockEntrySnapshot(self.skills().get(skill_name).cloned())
    }

    pub fn root_snapshot(&self, field: &str) -> LockRootSnapshot {
        LockRootSnapshot(self.root.get(field).cloned())
    }

    pub fn replace_root(
        &mut self,
        field: &str,
        expected: &LockRootSnapshot,
        replacement: Value,
    ) -> Result<(), AppError> {
        if self.root.get(field) != expected.0.as_ref() {
            return Err(AppError::LockConflict {
                target: LockConflictTarget::RootField {
                    field: field.to_string(),
                },
            });
        }
        if field == "skills" {
            self.directory_keys.take();
        }
        self.root
            .as_object_mut()
            .expect("validated lock root")
            .insert(field.to_string(), replacement);
        Ok(())
    }

    pub fn to_pretty_bytes(&self) -> Result<Vec<u8>, AppError> {
        let mut bytes = serde_json::to_vec_pretty(&self.root)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    pub fn into_value(self) -> Value {
        self.root
    }

    /// 同一份安装记录只按目录分组一次。批量预览和旧记录转换共用这一分组。
    pub(crate) fn keys_for_directory(&self, directory: &str) -> &[String] {
        self.directory_keys
            .get_or_init(|| {
                let mut keys = BTreeMap::<String, Vec<String>>::new();
                for name in self.skills().keys() {
                    keys.entry(crate::core::skill::sanitize_name(name))
                        .or_default()
                        .push(name.clone());
                }
                keys
            })
            .get(directory)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// 预览只绑定当前目录的记录。保留原始键和值，避免内存转换掩盖外部变更。
    pub(crate) fn directory_records(&self, directory: &str) -> Vec<(&str, &Value)> {
        let original = &self.original_value()["skills"];
        self.keys_for_directory(directory)
            .iter()
            .filter_map(|key| original.get(key).map(|entry| (key.as_str(), entry)))
            .collect()
    }

    pub(crate) fn skills(&self) -> &Map<String, Value> {
        self.root["skills"].as_object().expect("validated skills")
    }
}

pub fn convert_legacy_project_document(
    document: LosslessLockDocument,
) -> Result<LosslessLockDocument, AppError> {
    let root = environment_engine::lock::convert_legacy_project_document(document.root)
        .map_err(map_document_error)?;
    Ok(LosslessLockDocument::new(root))
}

fn map_document_error(error: environment_engine::lock::LockError) -> AppError {
    match error {
        environment_engine::lock::LockError::UnsupportedSchema { version, supported } => {
            AppError::ConfigurationCorrupted {
                message: format!("lock schema version {version} is newer than {supported}"),
            }
        }
        environment_engine::lock::LockError::InvalidDocument { message } => {
            AppError::Json { message }
        }
        error => AppError::Json {
            message: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{convert_legacy_project_document, LosslessLockDocument};

    #[test]
    fn legacy_project_read_rejects_zero_version_before_planning() {
        let document = LosslessLockDocument::parse(br#"{"version":0,"skills":{}}"#).unwrap();
        assert!(convert_legacy_project_document(document).is_err());
    }

    #[test]
    fn protected_content_reports_a_stable_operation_restriction() {
        for extension in [
            json!({"commit":"recorded"}),
            json!({"skillName":"original"}),
        ] {
            let bytes =
                serde_json::to_vec(&json!({"version":2,"skills":{"demo":extension}})).unwrap();
            let document = LosslessLockDocument::parse(&bytes).unwrap();
            assert!(matches!(document.require_content_writable("demo", None),
                Err(crate::error::AppError::CapabilityUnavailable {capability, path: None}) if capability == "installedSkillContentWrite"));
        }
    }

    #[test]
    fn legacy_project_conversion_maps_known_fields_without_losing_future_data() {
        let bytes = include_bytes!("../../tests/fixtures/locks/cli-legacy-project-v3-future.json");
        let document = LosslessLockDocument::parse(bytes).expect("parse legacy fixture");

        let converted = convert_legacy_project_document(document)
            .expect("convert legacy project document")
            .into_value();

        assert_eq!(converted["version"], 1);
        assert!(converted.get("dismissed").is_none());
        assert!(converted.get("lastSelectedAgents").is_none());
        assert!(converted.get("defaultTargetAgents").is_none());
        assert_eq!(converted["futureRoot"]["schema"], 9);
        let entry = &converted["skills"]["toolkit"];
        assert_eq!(entry["source"], "owner/old-repo");
        assert_eq!(entry["ref"], "legacy");
        assert_eq!(entry["computedHash"], "");
        assert_eq!(entry["remoteHash"], "old-remote-hash");
        assert_eq!(entry["pluginName"], "legacy-plugin");
        assert!(entry.get("installedAt").is_none());
        assert!(entry.get("updatedAt").is_none());
        assert!(entry.get("skillFolderHash").is_none());
        assert_eq!(entry["cliOnlyFlag"], true);
        assert_eq!(entry["futureEntry"]["revision"], 5);
        assert_eq!(converted["skills"]["review"]["futureEntry"]["keep"], true);

        let original: serde_json::Value = serde_json::from_slice(bytes).expect("parse original");
        assert_eq!(original["version"], 3);
        assert_eq!(
            original["skills"]["toolkit"]["installedAt"],
            "2026-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn rejects_non_object_root_or_skills() {
        assert!(LosslessLockDocument::parse(br#"[]"#).is_err());
        assert!(LosslessLockDocument::parse(br#"{"skills":[]}"#).is_err());
    }
}
