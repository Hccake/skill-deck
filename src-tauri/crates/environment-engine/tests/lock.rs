use std::collections::BTreeMap;

use environment_engine::lock::{apply, EntryMutation, LockError, LockMutation, LockSchema};
use serde_json::json;

fn replace_fixture_entry(
    schema: LockSchema,
    bytes: &[u8],
    key: &str,
    replacement: serde_json::Value,
) -> serde_json::Value {
    let current = environment_engine::lock::read_document(bytes, schema).unwrap();
    let applied = apply(
        Some(bytes),
        None,
        &LockMutation {
            project_conversion: None,
            schema,
            entry: EntryMutation::Replace {
                key: key.into(),
                replacement,
            },
            root_replacements: BTreeMap::new(),
            expected_entries: BTreeMap::from([(key.into(), Some(current["skills"][key].clone()))]),
            expected_roots: BTreeMap::from([("version".into(), Some(current["version"].clone()))]),
        },
    )
    .unwrap();
    serde_json::from_slice(&applied.bytes).unwrap()
}

#[test]
fn global_replacement_clears_known_optional_fields_and_keeps_future_data() {
    let saved = replace_fixture_entry(
        LockSchema::Global,
        include_bytes!("../../../tests/fixtures/locks/cli-global-v3-future.json"),
        "toolkit",
        json!({"source":"owner/new-repo","sourceType":"github","sourceUrl":"https://github.com/owner/new-repo","skillFolderHash":"new-hash","installedAt":"then","updatedAt":"now"}),
    );
    let entry = &saved["skills"]["toolkit"];
    assert_eq!(entry["source"], "owner/new-repo");
    assert!(entry.get("pluginName").is_none());
    assert_eq!(entry["cliOnlyFlag"], true);
    assert_eq!(entry["futureEntry"]["revision"], 3);
    assert_eq!(saved["skills"]["review"]["futureEntry"]["keep"], true);
    assert_eq!(saved["futureRoot"]["schema"], 7);
    assert_eq!(saved["futureArray"][1]["nested"], true);
}

#[test]
fn project_replacement_clears_known_optional_fields_and_keeps_future_data() {
    let saved = replace_fixture_entry(
        LockSchema::Project,
        include_bytes!("../../../tests/fixtures/locks/cli-project-v1-future.json"),
        "toolkit",
        json!({"source":"owner/new-repo","sourceType":"github","sourceUrl":"https://github.com/owner/new-repo","computedHash":"new-hash","skillPath":"skills/toolkit"}),
    );
    let entry = &saved["skills"]["toolkit"];
    assert_eq!(entry["computedHash"], "new-hash");
    for field in ["remoteHash", "subagents", "pluginName"] {
        assert!(entry.get(field).is_none());
    }
    assert_eq!(entry["cliOnlyFlag"], true);
    assert_eq!(entry["futureEntry"]["revision"], 4);
    assert_eq!(saved["skills"]["review"]["futureEntry"]["keep"], true);
    assert_eq!(saved["futureRoot"]["schema"], 8);
}

#[test]
fn replacing_well_known_records_clears_source_fields_and_keeps_extensions() {
    for (schema, bytes) in [
        (
            LockSchema::Global,
            include_bytes!("../../../tests/fixtures/locks/cli-v1.5.22-global-well-known.json")
                .as_slice(),
        ),
        (
            LockSchema::Project,
            include_bytes!("../../../tests/fixtures/locks/cli-v1.5.22-project-well-known.json")
                .as_slice(),
        ),
    ] {
        let saved = replace_fixture_entry(
            schema,
            bytes,
            "ce:review",
            json!({
                "source":"owner/repo", "sourceType":"github", "sourceUrl":"https://github.com/owner/repo", "skillPath":"skills/review"
            }),
        );
        let entry = &saved["skills"]["ce:review"];
        assert!(entry.get("sourceBaseUrl").is_none());
        assert!(entry.get("wellKnownDigest").is_none());
        assert_eq!(entry["futureEntry"]["keep"], true);
    }
}

#[test]
fn legacy_project_reads_and_commits_reject_the_same_invalid_versions() {
    for version in [0, 4] {
        let root = json!({"version":version,"skills":{}});
        assert!(environment_engine::lock::convert_legacy_project_document(root.clone()).is_err());
        assert!(apply(
            None,
            Some(&serde_json::to_vec(&root).unwrap()),
            &LockMutation {
                project_conversion: None,
                schema: LockSchema::Project,
                entry: EntryMutation::Remove {
                    key: "missing".into()
                },
                root_replacements: BTreeMap::new(),
                expected_entries: BTreeMap::from([("missing".into(), None)]),
                expected_roots: BTreeMap::from([("version".into(), Some(json!(1)))]),
            }
        )
        .is_err());
    }
}

#[cfg(unix)]
#[test]
fn lock_write_guard_honors_effective_permissions_without_modifying_files() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("lock.json");
    std::fs::write(&path, b"original").unwrap();
    for mode in [0o464, 0o446] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let result = environment_engine::atomic_document::ensure_writable_regular_target(&path);
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    environment_engine::atomic_document::ensure_writable_regular_target(&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"original");
}

#[test]
fn global_reads_reject_damaged_and_future_formats() {
    for document in [
        json!({"skills":{}}),
        json!({"version":0,"skills":{}}),
        json!({"version":4,"skills":{}}),
        json!({"version":2,"skills":{"demo":null}}),
        json!({"version":3,"skills":{"demo":42}}),
    ] {
        assert!(
            environment_engine::lock::read_document(
                &serde_json::to_vec(&document).unwrap(),
                LockSchema::Global,
            )
            .is_err(),
            "{document}"
        );
    }
}

#[test]
fn global_legacy_records_are_normalized_before_an_entry_commit() {
    for version in [1, 2] {
        let original = json!({"version":version,"lastSelectedAgents":["codex"],"futureRoot":true,"skills":{
            "selected":{"source":"owner/repo","sourceType":"github","contentHash":"obsolete"},
            "invalid":{"source":"other/repo","skillFolderHash":42,"contentHash":"obsolete","future":7},
            "known":{"source":"kept/repo","skillFolderHash":"tree","installMode":"copy","installedAt":"then","updatedAt":"now"}
        }});
        let mutation = LockMutation {
            project_conversion: None,
            schema: LockSchema::Global,
            entry: EntryMutation::Remove {
                key: "selected".into(),
            },
            root_replacements: BTreeMap::new(),
            expected_entries: BTreeMap::from([(
                "selected".into(),
                Some(json!({
                    "source":"owner/repo","sourceType":"github","skillFolderHash":""
                })),
            )]),
            expected_roots: BTreeMap::from([("version".into(), Some(json!(3)))]),
        };
        let result = apply(
            Some(&serde_json::to_vec(&original).unwrap()),
            None,
            &mutation,
        )
        .unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&result.bytes).unwrap();
        assert_eq!(saved["version"], 3);
        assert!(saved["skills"].get("selected").is_none());
        assert_eq!(
            saved["skills"]["invalid"],
            json!({"source":"other/repo","skillFolderHash":"","future":7})
        );
        assert_eq!(saved["skills"]["known"], original["skills"]["known"]);
        assert_eq!(saved["lastSelectedAgents"], json!(["codex"]));
        assert_eq!(saved["futureRoot"], true);
        assert_eq!(result.receipt.roots["version"], Some(json!(3)));
    }
}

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
fn global_git_update_advances_the_commit_without_losing_other_fields() {
    let old = json!({"source":"owner/repo","sourceType":"github","commit":"a".repeat(40),
        "skillPath":"skills/alpha/SKILL.md","skillFolderHash":"b".repeat(40),"future":1});
    let bytes = serde_json::to_vec(&json!({"version":3,"skills":{"alpha":old}})).unwrap();
    let updated = replace_fixture_entry(
        LockSchema::Global,
        &bytes,
        "alpha",
        json!({"source":"owner/repo","sourceType":"github","commit":"c".repeat(40),
          "skillPath":"skills/alpha/SKILL.md","skillFolderHash":"d".repeat(40)}),
    );
    assert_eq!(updated["skills"]["alpha"]["commit"], "c".repeat(40));
    assert_eq!(updated["skills"]["alpha"]["future"], 1);
}

#[test]
fn protected_records_allow_placement_edits_but_reject_content_replacement() {
    for extension in [
        json!({"commit":"recorded"}),
        json!({"computedHashScope": null}),
        json!({"computedHashScope":"skill-file"}),
        json!({"computedHashScope":"future","commit":"a".repeat(40)}),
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
        mutation.entry = EntryMutation::Remove {
            key: "alias".into(),
        };
        let removed = apply(Some(&bytes), None, &mutation).unwrap();
        let document: serde_json::Value = serde_json::from_slice(&removed.bytes).unwrap();
        assert!(document["skills"].get("alias").is_none());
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

#[test]
fn writer_recovers_expired_mutex_without_removing_a_successor() {
    use environment_engine::lock::Writer;
    use std::{
        fs,
        time::{Duration, SystemTime},
    };
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("skills-lock.json");
    let mutex = temp.path().join("skills-lock.json.lock");
    let abandoned = fs::File::create_new(&mutex).unwrap();
    abandoned
        .set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    drop(abandoned);

    let writer = Writer::acquire(&target).unwrap();
    writer.check_owner().unwrap();
    fs::write(&mutex, b"another process").unwrap();
    assert!(writer.check_owner().is_err());
    drop(writer);
    assert_eq!(fs::read(&mutex).unwrap(), b"another process");
    assert!(!temp.path().join("skills-lock.json.lock.recover").exists());
}

#[test]
fn writer_preserves_a_non_file_mutex() {
    use environment_engine::lock::Writer;
    let temp = tempfile::tempdir().unwrap();
    let mutex = temp.path().join(".skill-lock.json.lock");
    std::fs::create_dir(&mutex).unwrap();
    assert!(Writer::acquire(&temp.path().join(".skill-lock.json")).is_err());
    assert!(mutex.is_dir());
}

#[test]
fn expired_writer_stops_publishing_and_releases_its_own_mutex() {
    use std::{
        fs,
        time::{Duration, SystemTime},
    };
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join(".skill-lock.json");
    let mutex = temp.path().join(".skill-lock.json.lock");
    let writer = environment_engine::lock::Writer::acquire(&target).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&mutex)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    let failure = writer
        .replace_if_unchanged(&target, None, b"stale")
        .unwrap_err();
    assert_eq!(
        failure.publication,
        environment_engine::atomic_document::PublicationState::NotPublished
    );
    assert!(!target.exists());
    drop(writer);
    assert!(!mutex.exists());
}

#[test]
fn writer_waits_for_the_previous_recovery_marker_to_be_released() {
    use environment_engine::lock::Writer;
    use std::{fs, time::Duration};
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("skills-lock.json");
    let mutex = temp.path().join("skills-lock.json.lock");
    let recovery = temp.path().join("skills-lock.json.lock.recover");
    fs::write(&mutex, b"cli:previous").unwrap();
    fs::write(&recovery, b"").unwrap();
    fs::remove_file(&mutex).unwrap();
    let writer = Writer::acquire(&target).unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(70));
        fs::remove_file(recovery).unwrap();
    });
    let result = writer.replace_if_unchanged(&target, None, b"next");
    drop(writer);
    release.join().unwrap();
    assert!(!mutex.exists());
    result.unwrap();
    assert_eq!(fs::read(target).unwrap(), b"next");
}

#[test]
fn writer_respects_a_target_that_became_read_only_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("skills-lock.json");
    std::fs::write(&target, b"original").unwrap();
    let writer = environment_engine::lock::Writer::acquire(&target).unwrap();
    let previous = std::fs::metadata(&target).unwrap().permissions();
    let mut protected = previous.clone();
    protected.set_readonly(true);
    std::fs::set_permissions(&target, protected).unwrap();
    let result = writer.replace_if_unchanged(&target, Some(b"original"), b"changed");
    std::fs::set_permissions(&target, previous).unwrap();
    assert!(result.is_err());
    assert_eq!(std::fs::read(target).unwrap(), b"original");
}

#[test]
fn migrated_git_record_keeps_tracking_the_original_source() {
    let old = json!({"source":"owner/repo","sourceType":"github","commit":"a".repeat(40),
        "skillName":"ce-review","computedHash":"1".repeat(64),"extension":42});
    let before = json!({"version":2,"skills":{"ce-review":old}});
    let mutation = LockMutation {
        schema: LockSchema::Project,
        project_conversion: None,
        entry: EntryMutation::MoveAndReplace {
            from: "ce-review".into(),
            to: "ce:review".into(),
            replacement: json!({"source":"owner/repo","sourceType":"github","commit":"b".repeat(40),"computedHash":"2".repeat(64)}),
        },
        root_replacements: BTreeMap::new(),
        expected_entries: BTreeMap::from([
            ("ce-review".into(), Some(old)),
            ("ce:review".into(), None),
        ]),
        expected_roots: BTreeMap::from([("version".into(), Some(json!(2)))]),
    };
    let applied = apply(Some(&serde_json::to_vec(&before).unwrap()), None, &mutation).unwrap();
    let next = applied.receipt.entries["ce:review"].as_ref().unwrap();
    assert_eq!(next["extension"], 42);
    assert!(next.get("skillName").is_none());
    assert_eq!(
        environment_engine::lock::tracked_git_commit("ce:review", next),
        Some("b".repeat(40).as_str())
    );
}
