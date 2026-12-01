use std::collections::BTreeMap;

use environment_engine::lock::{apply, EntryMutation, LockError, LockMutation, LockSchema};
use serde_json::json;

#[test]
fn project_conversion_saves_all_hashes_with_the_selected_operation() {
    use environment_engine::lock::ProjectLockConversion;
    let original = json!({"version":1,"futureRoot":true,"skills":{
        "demo":{"source":"old", "computedHash":"a".repeat(64)},
        "verified":{"source":"kept", "commit":"recorded", "computedHash":"b".repeat(64), "future":42},
        "unverified":{"source":"kept", "computedHash":"c".repeat(64)}
    }});
    let conversion = ProjectLockConversion {
        original: original.clone(),
        computed_hashes: BTreeMap::from([
            ("demo".into(), "d".repeat(64)),
            ("verified".into(), "e".repeat(64)),
            ("unverified".into(), String::new()),
        ]),
    };
    let current = conversion.current_document().unwrap();
    let mutation = LockMutation {
        project_conversion: Some(conversion),
        schema: LockSchema::Project,
        entry: EntryMutation::Remove { key: "demo".into() },
        root_replacements: BTreeMap::new(),
        expected_entries: BTreeMap::from([(
            "demo".into(),
            Some(current["skills"]["demo"].clone()),
        )]),
        expected_roots: BTreeMap::from([("version".into(), Some(json!(2)))]),
    };
    let bytes = serde_json::to_vec(&original).unwrap();
    let result = apply(Some(&bytes), None, &mutation).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&result.bytes).unwrap();
    assert_eq!(saved["version"], 2);
    assert!(saved["skills"].get("demo").is_none());
    assert_eq!(saved["skills"]["verified"]["computedHash"], "e".repeat(64));
    assert_eq!(saved["skills"]["verified"]["commit"], "recorded");
    assert_eq!(saved["skills"]["verified"]["future"], 42);
    assert_eq!(saved["skills"]["unverified"]["computedHash"], "");
    assert_eq!(saved["futureRoot"], true);
    assert_eq!(
        result.receipt.entries["verified"],
        Some(saved["skills"]["verified"].clone())
    );

    let mut changed = original;
    changed["skills"]["external"] = json!({"computedHash":"f".repeat(64)});
    assert!(matches!(
        apply(
            Some(&serde_json::to_vec(&changed).unwrap()),
            None,
            &mutation
        ),
        Err(LockError::RootConflict { .. })
    ));
}

#[test]
fn changing_only_the_project_version_cannot_publish_legacy_hashes_as_v2() {
    let previous = json!({"source":"owner/repo", "computedHash":"a".repeat(64)});
    let bytes = serde_json::to_vec(&json!({
        "version":1, "skills":{"demo":previous, "other":previous}
    }))
    .unwrap();
    let mutation = LockMutation {
        project_conversion: None,
        schema: LockSchema::Project,
        entry: EntryMutation::Remove { key: "demo".into() },
        root_replacements: BTreeMap::from([("version".into(), json!(2))]),
        expected_entries: BTreeMap::from([("demo".into(), Some(previous))]),
        expected_roots: BTreeMap::from([("version".into(), Some(json!(1)))]),
    };
    assert!(matches!(
        apply(Some(&bytes), None, &mutation),
        Err(LockError::InvalidDocument { .. })
    ));
}

#[test]
fn installation_mode_is_replaced_without_erasing_unrelated_extensions() {
    for (schema, version) in [(LockSchema::Global, 3), (LockSchema::Project, 1)] {
        let previous = json!({"source":"old", "installMode":"copy", "futureField":{"keep":true}});
        let bytes =
            serde_json::to_vec(&json!({"version":version, "skills":{"demo":previous}})).unwrap();
        for value in [None, Some(json!("copy")), Some(json!({"future":"mode"}))] {
            let mut replacement = json!({"source":"new"});
            if let Some(value) = value.clone() {
                replacement["installMode"] = value;
            }
            let applied = apply(
                Some(&bytes),
                None,
                &LockMutation {
                    project_conversion: None,
                    schema,
                    entry: EntryMutation::Replace {
                        key: "demo".into(),
                        replacement,
                    },
                    root_replacements: BTreeMap::new(),
                    expected_entries: BTreeMap::from([("demo".into(), Some(previous.clone()))]),
                    expected_roots: BTreeMap::from([("version".into(), Some(json!(version)))]),
                },
            )
            .unwrap();
            let document: serde_json::Value = serde_json::from_slice(&applied.bytes).unwrap();
            assert_eq!(
                document["skills"]["demo"].get("installMode"),
                value.as_ref()
            );
            assert_eq!(
                document["skills"]["demo"]["futureField"],
                previous["futureField"]
            );
        }
    }
}

#[test]
fn conditional_lock_apply_preserves_unknown_fields_and_returns_new_evidence() {
    let current = serde_json::to_vec(&json!({
        "version": 3,
        "skills": {
            "demo": {
                "source": "old",
                "skillFolderHash": "old-hash",
                "futureEntry": { "keep": true }
            },
            "other": { "source": "untouched" }
        },
        "futureRoot": [1, 2, 3]
    }))
    .unwrap();
    let mutation = LockMutation {
        project_conversion: None,
        schema: LockSchema::Global,
        entry: EntryMutation::Replace {
            key: "demo".to_string(),
            replacement: json!({
                "source": "new",
                "skillFolderHash": "new-hash"
            }),
        },
        root_replacements: BTreeMap::new(),
        expected_entries: BTreeMap::from([(
            "demo".to_string(),
            Some(json!({
                "source": "old",
                "skillFolderHash": "old-hash",
                "futureEntry": { "keep": true }
            })),
        )]),
        expected_roots: BTreeMap::new(),
    };

    let applied = apply(Some(&current), None, &mutation).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&applied.bytes).unwrap();

    assert_eq!(value["skills"]["demo"]["source"], "new");
    assert_eq!(value["skills"]["demo"]["futureEntry"]["keep"], true);
    assert_eq!(value["skills"]["other"]["source"], "untouched");
    assert_eq!(value["futureRoot"], json!([1, 2, 3]));
    assert_eq!(
        applied.receipt.entries["demo"],
        Some(value["skills"]["demo"].clone())
    );
}

#[test]
fn conditional_lock_apply_rejects_changed_selected_entry() {
    let current = serde_json::to_vec(&json!({
        "version": 1,
        "skills": { "demo": { "source": "changed" } }
    }))
    .unwrap();
    let mutation = LockMutation {
        project_conversion: None,
        schema: LockSchema::Project,
        entry: EntryMutation::Remove {
            key: "demo".to_string(),
        },
        root_replacements: BTreeMap::new(),
        expected_entries: BTreeMap::from([(
            "demo".to_string(),
            Some(json!({ "source": "expected" })),
        )]),
        expected_roots: BTreeMap::from([("version".into(), Some(json!(1)))]),
    };

    assert_eq!(
        apply(Some(&current), None, &mutation).unwrap_err(),
        LockError::EntryConflict {
            key: "demo".to_string()
        }
    );
}

#[test]
fn project_dependency_fields_follow_the_new_installation_record() {
    let previous = json!({
        "source": "@example/tools", "sourceType": "node_modules",
        "version": "1.0.0", "via": ".", "futureEntry": true
    });
    let current = serde_json::to_vec(&json!({"version": 1, "skills": {"demo": previous}})).unwrap();
    for preserve_declaration in [false, true] {
        let mut replacement =
            json!({"source": "owner/repo", "sourceType": "git", "computedHash": "new"});
        if preserve_declaration {
            replacement["via"] = json!("@example/declarer");
        }
        let mutation = LockMutation {
            project_conversion: None,
            schema: LockSchema::Project,
            entry: EntryMutation::Replace {
                key: "demo".into(),
                replacement,
            },
            root_replacements: BTreeMap::new(),
            expected_entries: BTreeMap::from([("demo".into(), Some(previous.clone()))]),
            expected_roots: BTreeMap::from([("version".into(), Some(json!(1)))]),
        };
        let applied = apply(Some(&current), None, &mutation).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&applied.bytes).unwrap();
        let entry = &value["skills"]["demo"];
        assert_eq!(entry["futureEntry"], true);
        assert!(entry.get("version").is_none());
        if preserve_declaration {
            assert_eq!(entry["via"], "@example/declarer");
        } else {
            assert!(entry.get("via").is_none());
        }
    }
}

#[test]
fn project_version_is_a_precondition_even_if_only_an_entry_is_written() {
    let mutation = LockMutation {
        project_conversion: None,
        schema: LockSchema::Project,
        entry: EntryMutation::Replace {
            key: "new".into(),
            replacement: json!({"computedHash":"legacy"}),
        },
        root_replacements: BTreeMap::new(),
        expected_entries: BTreeMap::from([("new".into(), None)]),
        expected_roots: BTreeMap::from([("version".into(), Some(json!(1)))]),
    };
    assert!(
        matches!(apply(Some(br#"{"skills":{},"version":2}"#), None, &mutation), Err(LockError::RootConflict {field}) if field == "version")
    );
}

#[test]
fn protected_records_allow_placement_edits_but_reject_content_replacement() {
    for extension in [
        json!({"commit":"recorded"}),
        json!({"skillName":"upstream"}),
    ] {
        let mut entry = json!({"source":"owner/repo","computedHash":"before"});
        entry
            .as_object_mut()
            .unwrap()
            .extend(extension.as_object().unwrap().clone());
        let bytes = serde_json::to_vec(&json!({"version":2,"skills":{"alias":entry}})).unwrap();
        let mut mutation = LockMutation {
            project_conversion: None,
            schema: LockSchema::Project,
            entry: EntryMutation::Replace {
                key: "alias".into(),
                replacement: json!({"source":"new","computedHash":"after"}),
            },
            root_replacements: BTreeMap::new(),
            expected_entries: BTreeMap::from([("alias".into(), Some(entry.clone()))]),
            expected_roots: BTreeMap::from([("version".into(), Some(json!(2)))]),
        };
        assert!(apply(Some(&bytes), None, &mutation).is_err());
        mutation.entry = EntryMutation::MoveAndReplace {
            from: "alias".into(),
            to: "moved".into(),
            replacement: entry.clone(),
        };
        mutation.expected_entries.insert("moved".into(), None);
        assert!(apply(Some(&bytes), None, &mutation).is_err());
        entry["installMode"] = json!("copy");
        mutation.entry = EntryMutation::Replace {
            key: "alias".into(),
            replacement: entry.clone(),
        };
        let updated = apply(Some(&bytes), None, &mutation).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&updated.bytes).unwrap()["skills"]["alias"],
            entry
        );
    }
}

#[test]
fn real_cli_v2_document_keeps_its_record_and_extensions_when_adding_another_skill() {
    // skills@1.9.1 使用本地 Git 仓库和 --copy 安装后生成的条目，仓库 URL 已移除测试机器路径。
    let entry = json!({"source":"file:///fixture/upstream.git","sourceUrl":"file:///fixture/upstream.git","commit":"46f615e41015f565eddfa2846e7b32c13f4cc5a1","sourceType":"git","skillPath":"skills/demo/SKILL.md","computedHash":"3fa759022752b3618efc68d503f75b3bf613a414d1b5bce87fc6c534ae867d68","installMode":"copy"});
    let mut doc = json!({"version":2,"skills":{"demo":entry},"unknown":[42]});
    let mutation = LockMutation {
        project_conversion: None,
        schema: LockSchema::Project,
        entry: EntryMutation::Replace {
            key: "other".into(),
            replacement: json!({"source":"local"}),
        },
        root_replacements: BTreeMap::new(),
        expected_entries: BTreeMap::from([("other".into(), None)]),
        expected_roots: BTreeMap::from([("version".into(), Some(json!(2)))]),
    };
    let updated = apply(Some(&serde_json::to_vec(&doc).unwrap()), None, &mutation).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&updated.bytes).unwrap();
    assert_eq!(value["skills"]["demo"], entry);
    assert_eq!(value["unknown"], doc["unknown"]);
    assert_eq!(value["version"], 2);
    doc["version"] = json!(3);
    assert!(matches!(
        apply(Some(&serde_json::to_vec(&doc).unwrap()), None, &mutation),
        Err(LockError::UnsupportedSchema {
            version: 3,
            supported: 2
        })
    ));
}

#[test]
fn project_write_requires_version_and_rejects_unknown_legacy_formats() {
    let mut mutation = LockMutation {
        project_conversion: None,
        schema: LockSchema::Project,
        entry: EntryMutation::Remove { key: "demo".into() },
        expected_entries: BTreeMap::from([("demo".into(), None)]),
        root_replacements: BTreeMap::new(),
        expected_roots: BTreeMap::new(),
    };
    assert!(
        matches!(apply(None,None,&mutation),Err(LockError::MissingExpectedRoot{field}) if field=="version")
    );
    mutation
        .expected_roots
        .insert("version".into(), Some(json!(1)));
    assert!(matches!(
        apply(None, Some(br#"{"version":4,"skills":{}}"#), &mutation),
        Err(LockError::UnsupportedSchema {
            version: 4,
            supported: 3
        })
    ));
}
