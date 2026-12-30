use crate::core::lossless_lock::LosslessLockDocument;
use crate::error::AppError;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SkillDirectoryName(String);

impl std::str::FromStr for SkillDirectoryName {
    type Err = AppError;

    fn from_str(skill_name: &str) -> Result<Self, Self::Err> {
        validate_skill_entry_name(skill_name)?;
        Ok(Self(crate::core::skill::sanitize_name(skill_name)))
    }
}

impl TryFrom<&str> for SkillDirectoryName {
    type Error = AppError;

    fn try_from(skill_name: &str) -> Result<Self, Self::Error> {
        skill_name.parse()
    }
}

impl SkillDirectoryName {
    /// 清单里的两个原名只有在新旧规则下都无法区分时才是重复记录。
    /// 新增成员及写入目标仍按当前目录名判定冲突。
    pub(crate) fn catalog_key(name: &str) -> Result<(Self, Option<String>), AppError> {
        let current = Self::try_from(name)?;
        let old = if name.is_ascii() {
            None
        } else {
            Self::old_spelling(name, current.as_ref())
        };
        Ok((current, old))
    }

    fn old_spelling(name: &str, current: &str) -> Option<String> {
        let old = environment_engine::directory::legacy_directory_name(name);
        (old != current).then_some(old)
    }
}

impl AsRef<str> for SkillDirectoryName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

pub(crate) fn validate_skill_entry_name(skill_name: &str) -> Result<(), AppError> {
    if skill_name.trim().is_empty()
        || skill_name.len() > 255
        || skill_name == "."
        || skill_name == ".."
        || skill_name.contains(['/', '\\', '\0'])
    {
        return Err(AppError::UnsafePath {
            path: skill_name.to_string(),
            reason: "Skill identity must contain one entry name".to_string(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInstalledSkill {
    pub skill_name: String,
    pub install_dir_name: String,
    pub lock_key: String,
    pub lock_entry_exists: bool,
}

impl ResolvedInstalledSkill {
    pub(crate) fn records<'a>(
        &self,
        document: &'a LosslessLockDocument,
    ) -> Vec<(&'a str, &'a serde_json::Value)> {
        let mut records = document.directory_records(&self.install_dir_name);
        if self.requires_lock_key_migration() && self.lock_key != self.install_dir_name {
            records.extend(document.directory_records(&self.lock_key));
        }
        records
    }

    /// 旧版可能以目录名保存记录。只有核对过该位置的内容后才能把记录交给写入方。
    pub(crate) fn with_legacy_record(mut self, document: &LosslessLockDocument) -> Self {
        if !self.lock_entry_exists {
            if let Some(key) = InstalledSkillResolver::legacy_directory(&self.skill_name)
                .filter(|key| document.skills().contains_key(key))
            {
                self.lock_key = key;
                self.lock_entry_exists = true;
            }
        }
        self
    }

    pub(crate) fn at_observed_targets<'a>(
        self,
        document: &LosslessLockDocument,
        targets: impl IntoIterator<Item = &'a crate::environment::planning::ResolvedTargetFact>,
        other_owner: Option<&String>,
        library_owns: impl Fn(&crate::environment::planning::ResolvedTargetFact) -> bool,
    ) -> Result<Self, AppError> {
        let Some(legacy) = InstalledSkillResolver::legacy_directory(&self.skill_name) else {
            return Ok(self);
        };
        let mut has_direct_install = false;
        for target in targets.into_iter().filter(|target| {
            target.entry_kind != crate::environment::planning::TargetEntryKind::Missing
                && target
                    .directory_component()
                    .is_ok_and(|name| name == legacy)
        }) {
            if library_owns(target) {
                if document.skills().contains_key(&legacy) && !self.lock_entry_exists {
                    return Err(AppError::SkillDirectoryConflict {
                        skill_name: self.skill_name,
                        other_name: legacy.clone(),
                        directory: legacy,
                        existing: true,
                    });
                }
            } else {
                has_direct_install = true;
            }
        }
        if !has_direct_install {
            return Ok(self);
        }
        // 不同 Agent 下的同名旧目录可能属于不同 Skill，不能只根据其中一个目录认领记录。
        let resolved = self.with_legacy_record(document);
        if let Some(other) = other_owner.or_else(|| {
            document
                .keys_for_directory(&legacy)
                .iter()
                .find(|key| *key != &resolved.lock_key)
        }) {
            return Err(AppError::SkillDirectoryConflict {
                skill_name: resolved.skill_name,
                other_name: other.clone(),
                directory: legacy,
                existing: true,
            });
        }
        Ok(resolved)
    }

    pub fn requires_lock_key_migration(&self) -> bool {
        self.lock_entry_exists && self.lock_key != self.skill_name
    }
}

pub struct InstalledSkillResolver;

impl InstalledSkillResolver {
    /// 旧版按目录名写记录时使用规范化前的 ASCII 拼写。
    pub(crate) fn legacy_lock_key(name: &str) -> Result<String, AppError> {
        validate_skill_entry_name(name)?;
        Ok(environment_engine::directory::legacy_directory_name(name))
    }

    pub(crate) fn legacy_directory(name: &str) -> Option<String> {
        if name.is_ascii() {
            return None;
        }
        SkillDirectoryName::old_spelling(name, &crate::core::skill::sanitize_name(name))
    }

    pub fn install_dir_name(skill_name: &str) -> Result<String, AppError> {
        Ok(SkillDirectoryName::try_from(skill_name)?
            .as_ref()
            .to_string())
    }

    pub fn resolve(
        skill_name: &str,
        document: &LosslessLockDocument,
    ) -> Result<ResolvedInstalledSkill, AppError> {
        let install_dir_name = Self::install_dir_name(skill_name)?;
        if document.entry_snapshot(skill_name).value().is_some() {
            return Ok(ResolvedInstalledSkill {
                skill_name: skill_name.to_string(),
                install_dir_name,
                lock_key: skill_name.to_string(),
                lock_entry_exists: true,
            });
        }
        // 新拼写可能恰好是另一项的原名。旧拼写不同的记录须先核对旧目录的实际归属。
        let legacy_entry_exists = install_dir_name != skill_name
            && document.skills().contains_key(&install_dir_name)
            && Self::legacy_directory(skill_name).is_none();
        let lock_key = if legacy_entry_exists {
            install_dir_name.clone()
        } else {
            skill_name.to_string()
        };
        Ok(ResolvedInstalledSkill {
            skill_name: skill_name.to_string(),
            install_dir_name,
            lock_entry_exists: legacy_entry_exists,
            lock_key,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::core::lossless_lock::LosslessLockDocument;

    use super::{InstalledSkillResolver, SkillDirectoryName};

    fn document(keys: &[&str]) -> LosslessLockDocument {
        let skills = keys
            .iter()
            .map(|key| ((*key).to_string(), serde_json::json!({ "source": "test" })))
            .collect::<serde_json::Map<_, _>>();
        LosslessLockDocument::parse(
            &serde_json::to_vec(&serde_json::json!({ "version": 1, "skills": skills })).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn equivalent_raw_names_share_one_orderable_skill_directory_name() {
        let first = "CE:Review"
            .parse::<SkillDirectoryName>()
            .expect("first directory name");
        let second = SkillDirectoryName::try_from("ce-review").expect("second directory name");
        let third = SkillDirectoryName::try_from("CE Review").expect("third directory name");

        assert_eq!(first, second);
        assert_eq!(second, third);
        assert_eq!(first.as_ref(), "ce-review");

        let dto_value = first.as_ref().to_string();
        assert_eq!(dto_value, "ce-review");

        assert_eq!(
            std::collections::BTreeSet::from([first, second, third]).len(),
            1
        );
    }

    #[test]
    fn skill_directory_name_rejects_unsafe_entry_names() {
        for invalid in [
            "",
            " ",
            ".",
            "..",
            "nested/skill",
            "nested\\skill",
            "nul\0skill",
        ] {
            assert!(matches!(
                invalid.parse::<SkillDirectoryName>(),
                Err(crate::error::AppError::UnsafePath { path, .. }) if path == invalid
            ));
        }
    }

    #[test]
    fn exact_raw_name_and_unique_legacy_key_resolve_to_one_disk_directory() {
        let exact = InstalledSkillResolver::resolve("ce:review", &document(&["ce:review"]))
            .expect("exact raw name");
        assert_eq!(exact.skill_name, "ce:review");
        assert_eq!(exact.install_dir_name, "ce-review");
        assert_eq!(exact.lock_key, "ce:review");

        let legacy = InstalledSkillResolver::resolve("ce:review", &document(&["ce-review"]))
            .expect("unique legacy key");
        assert_eq!(legacy.install_dir_name, "ce-review");
        assert_eq!(legacy.lock_key, "ce-review");
        assert!(legacy.requires_lock_key_migration());
    }

    #[test]
    fn exact_match_is_case_sensitive_and_missing_lock_still_resolves_the_disk_name() {
        let missing =
            InstalledSkillResolver::resolve("CE:Review", &document(&[])).expect("unlocked Skill");
        assert_eq!(missing.skill_name, "CE:Review");
        assert_eq!(missing.install_dir_name, "ce-review");
        assert_eq!(missing.lock_key, "CE:Review");
        assert!(!missing.lock_entry_exists);
    }

    #[test]
    fn only_the_raw_name_and_deterministic_legacy_key_participate_in_resolution() {
        let legacy = InstalledSkillResolver::resolve(
            "CE:Review",
            &document(&["ce:review", "ce-review", "ce review"]),
        )
        .expect("the deterministic legacy key must win");
        assert_eq!(legacy.lock_key, "ce-review");
        assert!(legacy.lock_entry_exists);

        let missing =
            InstalledSkillResolver::resolve("CE:Review", &document(&["ce:review", "ce review"]))
                .expect("unrelated colliding names must be ignored");
        assert_eq!(missing.lock_key, "CE:Review");
        assert!(!missing.lock_entry_exists);
    }

    #[test]
    fn exact_raw_lock_key_wins_before_legacy_fallback() {
        let resolved =
            InstalledSkillResolver::resolve("ce:review", &document(&["ce:review", "ce-review"]))
                .expect("exact key");

        assert_eq!(resolved.lock_key, "ce:review");
        assert!(!resolved.requires_lock_key_migration());
    }
}
