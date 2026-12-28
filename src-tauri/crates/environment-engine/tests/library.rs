#![cfg(target_os = "linux")]

use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use environment_engine::library::{
    commit, read_catalog, write_catalog, CatalogWrite, ContentAction, LibraryCommit, LibraryError,
    TargetExpectation,
};
use environment_engine::linux_mutation::fingerprint_path;
use environment_engine::projection::{project_targets, ProjectionRequest};

#[test]
fn member_upsert_commits_content_and_catalog_as_one_intent() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("skill-libraries");
    let destination = root.join("libraries/lib-1/skills/demo");
    std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
    let payload = payload_fixture(temp.path(), b"new content");
    let catalog = br#"{"schemaVersion":1,"libraries":[{"id":"lib-1"}]}"#.to_vec();

    commit(LibraryCommit {
        root: root.clone(),
        operation_id: "operation-1".to_string(),
        destination: destination.clone(),
        expected_target: target_expectation(&destination),
        content: ContentAction::Upsert {
            payload_root: payload,
        },
        catalog: CatalogWrite {
            expected_revision: None,
            bytes: catalog.clone(),
            max_current_bytes: 1024,
        },
    })
    .unwrap();

    assert_eq!(
        std::fs::read(destination.join("SKILL.md")).unwrap(),
        b"new content"
    );
    assert_eq!(read_catalog(&root).unwrap().bytes, Some(catalog));
    assert!(!root.join(".transactions/operation-1").exists());
}

#[test]
fn member_commit_accepts_a_managed_root_reached_through_a_symlinked_parent() {
    let temp = tempfile::tempdir().unwrap();
    let physical_home = temp.path().join("physical-home");
    std::fs::create_dir(&physical_home).unwrap();
    let alias_home = temp.path().join("home");
    std::os::unix::fs::symlink(&physical_home, &alias_home).unwrap();
    let root = alias_home.join(".skill-deck/skill-libraries");
    let destination = root.join("libraries/lib-1/skills/demo");
    std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
    let payload = payload_fixture(temp.path(), b"linked home");

    commit(LibraryCommit {
        root: root.clone(),
        operation_id: "linked-home".to_string(),
        destination: destination.clone(),
        expected_target: target_expectation(&destination),
        content: ContentAction::Upsert {
            payload_root: payload,
        },
        catalog: CatalogWrite {
            expected_revision: None,
            bytes: br#"{"schemaVersion":1}"#.to_vec(),
            max_current_bytes: 1024,
        },
    })
    .unwrap();

    assert_eq!(
        std::fs::read(destination.join("SKILL.md")).unwrap(),
        b"linked home"
    );
}

#[test]
fn committed_cleanup_ignores_a_later_destination_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("libraries");
    let transaction = root.join(".transactions/committed-cleanup");
    let destination = root.join("libraries/lib-one/skills/demo");
    std::fs::create_dir_all(transaction.join("backup")).unwrap();
    std::fs::write(transaction.join("backup/SKILL.md"), b"old").unwrap();
    std::fs::write(
        transaction.join("destination"),
        destination.as_os_str().as_bytes(),
    )
    .unwrap();
    std::fs::write(transaction.join("desired-presence"), b"1").unwrap();
    std::fs::write(transaction.join("expected-catalog-hash"), b"committed").unwrap();
    std::fs::write(transaction.join("phase"), b"catalogCommitted").unwrap();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("catalog.json"), br#"{"schemaVersion":1}"#).unwrap();

    let loaded = read_catalog(&root);

    assert!(loaded.is_ok());
    assert!(!transaction.exists());
}

#[test]
fn catalog_write_is_conditional_and_creates_declared_library_roots() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("skill-libraries");
    let first = br#"{"schemaVersion":1,"libraries":[]}"#.to_vec();
    let revision = write_catalog(
        &root,
        &[],
        CatalogWrite {
            expected_revision: None,
            bytes: first,
            max_current_bytes: 1024,
        },
    )
    .unwrap();
    let second = br#"{"schemaVersion":1,"libraries":[{"id":"lib-1"}]}"#.to_vec();

    write_catalog(
        &root,
        &["lib-1".to_string()],
        CatalogWrite {
            expected_revision: Some(revision),
            bytes: second.clone(),
            max_current_bytes: 1024,
        },
    )
    .unwrap();
    assert!(root.join("libraries/lib-1/skills").is_dir());
    assert_eq!(read_catalog(&root).unwrap().bytes, Some(second.clone()));

    assert!(matches!(
        write_catalog(
            &root,
            &[],
            CatalogWrite {
                expected_revision: Some("sha256:wrong".to_string()),
                bytes: b"stale".to_vec(),
                max_current_bytes: 1024,
            },
        ),
        Err(LibraryError::StaleTarget)
    ));
    assert_eq!(read_catalog(&root).unwrap().bytes, Some(second));
}

#[test]
fn committed_cleanup_failure_remains_retryable_across_catalog_reads() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("skill-libraries");
    let transaction = root.join(".transactions/committed-cleanup");
    let destination = root.join("libraries/lib-1");
    std::fs::create_dir_all(&transaction).unwrap();
    std::fs::write(
        transaction.join("destination"),
        destination.as_os_str().as_bytes(),
    )
    .unwrap();
    std::fs::write(transaction.join("desired-presence"), b"0").unwrap();
    std::fs::write(transaction.join("expected-catalog-hash"), b"committed").unwrap();
    std::fs::write(transaction.join("phase"), b"catalogCommitted").unwrap();
    let catalog = br#"{"schemaVersion":1,"libraries":[]}"#.to_vec();
    std::fs::write(root.join("catalog.json"), &catalog).unwrap();
    let locked = transaction.join("backup/locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("SKILL.md"), b"remaining backup").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

    let first = read_catalog(&root);
    let second = read_catalog(&root);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(first.unwrap().bytes, Some(catalog.clone()));
    assert_eq!(second.unwrap().bytes, Some(catalog.clone()));
    assert_eq!(read_catalog(&root).unwrap().bytes, Some(catalog));
    assert!(!transaction.exists());
}

#[test]
fn delete_commit_removes_the_destination_and_updates_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("skill-libraries");
    let destination = root.join("libraries/lib-1/skills/demo");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(destination.join("SKILL.md"), b"old").unwrap();
    let first = br#"{"schemaVersion":1,"libraries":[{"id":"lib-1","skills":["demo"]}]}"#.to_vec();
    let revision = write_catalog(
        &root,
        &["lib-1".to_string()],
        CatalogWrite {
            expected_revision: None,
            bytes: first,
            max_current_bytes: 1024,
        },
    )
    .unwrap();
    let second = br#"{"schemaVersion":1,"libraries":[{"id":"lib-1","skills":[]}]}"#.to_vec();

    commit(LibraryCommit {
        root: root.clone(),
        operation_id: "delete-1".to_string(),
        destination: destination.clone(),
        expected_target: target_expectation(&destination),
        content: ContentAction::Delete,
        catalog: CatalogWrite {
            expected_revision: Some(revision),
            bytes: second.clone(),
            max_current_bytes: 1024,
        },
    })
    .unwrap();

    assert!(!destination.exists());
    assert_eq!(read_catalog(&root).unwrap().bytes, Some(second));
    assert!(!root.join(".transactions/delete-1").exists());
}

#[test]
fn catalog_read_recovers_an_activated_legacy_wsl_transaction() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("skill-libraries");
    let destination = root.join("libraries/lib-1/skills/demo");
    let transaction = root.join(".transactions/interrupted");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(destination.join("SKILL.md"), b"new").unwrap();
    std::fs::create_dir_all(transaction.join("backup")).unwrap();
    std::fs::write(transaction.join("backup/SKILL.md"), b"old").unwrap();
    std::fs::write(
        transaction.join("destination"),
        destination.as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    std::fs::write(transaction.join("desired-presence"), b"1").unwrap();
    std::fs::write(transaction.join("phase"), b"activated").unwrap();
    let catalog = br#"{"schemaVersion":1,"libraries":[]}"#.to_vec();
    std::fs::write(root.join("catalog.json"), &catalog).unwrap();

    std::fs::create_dir(transaction.join("stage")).unwrap();
    assert!(matches!(
        read_catalog(&root),
        Err(LibraryError::RecoveryIncomplete)
    ));
    assert_eq!(std::fs::read(destination.join("SKILL.md")).unwrap(), b"new");
    assert_eq!(
        std::fs::read(transaction.join("backup/SKILL.md")).unwrap(),
        b"old"
    );
    std::fs::remove_dir(transaction.join("stage")).unwrap();

    // 新格式缺少激活记录时，不能沿用旧格式的推断。
    std::fs::write(transaction.join("phase"), b"memberActivated").unwrap();
    assert!(matches!(
        read_catalog(&root),
        Err(LibraryError::RecoveryIncomplete)
    ));
    assert_eq!(std::fs::read(destination.join("SKILL.md")).unwrap(), b"new");
    std::fs::write(transaction.join("phase"), b"activated").unwrap();
    assert_eq!(read_catalog(&root).unwrap().bytes, Some(catalog));
    assert_eq!(std::fs::read(destination.join("SKILL.md")).unwrap(), b"old");
    assert!(!transaction.exists());
}

#[test]
fn catalog_read_keeps_legacy_prepared_content_when_catalog_hash_matches() {
    use sha2::{Digest, Sha256};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("skill-libraries");
    let destination = root.join("libraries/lib-1/skills/demo");
    let transaction = root.join(".transactions/committed");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(destination.join("SKILL.md"), b"new").unwrap();
    std::fs::create_dir_all(transaction.join("backup")).unwrap();
    std::fs::write(transaction.join("backup/SKILL.md"), b"old").unwrap();
    std::fs::write(
        transaction.join("destination"),
        destination.as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    std::fs::write(transaction.join("desired-presence"), b"1").unwrap();
    std::fs::write(transaction.join("phase"), b"catalogPrepared").unwrap();
    let catalog = br#"{"schemaVersion":1,"libraries":[{"id":"lib-1"}]}"#.to_vec();
    std::fs::write(
        transaction.join("expected-catalog-hash"),
        format!("{:x}", Sha256::digest(&catalog)),
    )
    .unwrap();
    std::fs::write(root.join("catalog.json"), &catalog).unwrap();

    read_catalog(&root).unwrap();

    assert_eq!(std::fs::read(destination.join("SKILL.md")).unwrap(), b"new");
    assert!(!transaction.exists());
}

fn target_expectation(destination: &Path) -> TargetExpectation {
    let target = project_targets(&ProjectionRequest {
        destinations: vec![destination.to_path_buf()],
    })
    .unwrap()
    .targets
    .pop()
    .unwrap();
    TargetExpectation {
        parent: environment_engine::linux_mutation::ParentIdentity {
            device: target.anchor_device,
            inode: target.anchor_inode,
        },
        fingerprint: fingerprint_path(destination).unwrap(),
        content_hash: None,
    }
}

fn payload_fixture(parent: &Path, content: &[u8]) -> std::path::PathBuf {
    let source = parent.join("source");
    let payload = parent.join("payload");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("SKILL.md"), content).unwrap();
    environment_engine::payload::build_payload(&source, &payload).unwrap();
    payload
}

#[test]
fn legacy_member_delete_requires_an_exact_unfiltered_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("library");
    let destination = root.join("libraries/lib-1/skills/demo");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(
        destination.join("SKILL.md"),
        b"---\nname: demo\ndescription: demo\n---\nBody\n",
    )
    .unwrap();
    let extra = destination.join("metadata.json");
    let delete = || {
        let mut expected_target = target_expectation(&destination);
        // 旧版实际添加 demo 时保存的快照摘要。
        expected_target.content_hash =
            Some("7c46da9488c23310efac9c3ca7fee1b9c7a252b3b12b9877664c5e32bef971d6".into());
        commit(LibraryCommit {
            root: root.clone(),
            operation_id: "delete-legacy".into(),
            destination: destination.clone(),
            expected_target,
            content: ContentAction::Delete,
            catalog: CatalogWrite {
                expected_revision: None,
                bytes: b"{}".to_vec(),
                max_current_bytes: 1024,
            },
        })
    };
    std::fs::write(&extra, b"user").unwrap();
    assert!(matches!(
        delete(),
        Err(environment_engine::library::LibraryError::StaleTarget)
    ));
    assert_eq!(std::fs::read(&extra).unwrap(), b"user");
    std::fs::remove_file(&extra).unwrap();
    delete().unwrap();
    assert!(!destination.exists());
    assert_eq!(read_catalog(&root).unwrap().bytes, Some(b"{}".to_vec()));
}

#[test]
fn interrupted_member_delete_restores_the_unverified_backup() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("library");
    let destination = root.join("libraries/lib-1/skills/demo");
    let transaction = root.join(".transactions/interrupted");
    std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
    std::fs::create_dir_all(transaction.join("backup")).unwrap();
    std::fs::write(transaction.join("backup/metadata.json"), b"mine").unwrap();
    std::fs::write(
        transaction.join("destination"),
        destination.as_os_str().as_bytes(),
    )
    .unwrap();
    std::fs::write(transaction.join("desired-presence"), b"0").unwrap();
    std::os::unix::fs::symlink("missing", &destination).unwrap();
    std::fs::write(transaction.join("expected-catalog-hash"), b"uncommitted").unwrap();
    for phase in ["backedUp", "activated", "catalogPrepared"] {
        std::fs::write(transaction.join("phase"), phase).unwrap();
        assert!(
            matches!(read_catalog(&root), Err(LibraryError::RecoveryIncomplete)),
            "{phase}"
        );
        assert!(destination.is_symlink());
        assert!(transaction.join("backup/metadata.json").is_file());
    }
    std::fs::remove_file(&destination).unwrap();
    std::fs::write(transaction.join("phase"), b"backedUp").unwrap();
    read_catalog(&root).unwrap();
    assert_eq!(
        std::fs::read(destination.join("metadata.json")).unwrap(),
        b"mine"
    );
    assert!(!transaction.exists());
}

fn check_interrupted_rollback(phase: &str, after_restore: bool) {
    use environment_engine::library::{record_member_activation, rollback_member_activation};
    use environment_engine::payload::{compute_payload_root_hash, read_installed_entries};
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let tx = root.join(".transactions/interrupted");
    let dest = root.join("libraries/demo/skills/s1");
    let stage = tx.join("stage");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::create_dir_all(tx.join("backup")).unwrap();
    fs::write(tx.join("backup/SKILL.md"), b"old").unwrap();
    fs::create_dir_all(&stage).unwrap();
    fs::write(stage.join("SKILL.md"), b"new").unwrap();
    fs::write(tx.join("destination"), dest.as_os_str().as_encoded_bytes()).unwrap();
    fs::write(tx.join("desired-presence"), b"1").unwrap();
    fs::write(tx.join("phase"), phase).unwrap();
    fs::write(tx.join("expected-catalog-hash"), "e".repeat(64)).unwrap();
    fs::write(
        root.join("catalog.json"),
        br#"{"schemaVersion":1,"libraries":[]}"#,
    )
    .unwrap();
    let sha = compute_payload_root_hash(&read_installed_entries(&stage).unwrap());
    record_member_activation(&tx, fingerprint_path(&stage).unwrap(), sha).unwrap();
    fs::rename(&stage, &dest).unwrap();
    if after_restore {
        rollback_member_activation(&tx, &dest, |p| fingerprint_path(p).ok()).unwrap();
        assert_eq!(fs::read(dest.join("SKILL.md")).unwrap(), b"old");
    } else {
        fs::rename(&dest, &stage).unwrap();
    }
    for _ in 0..2 {
        read_catalog(root).unwrap();
        assert_eq!(fs::read(dest.join("SKILL.md")).unwrap(), b"old");
        assert!(!tx.exists());
    }
}

#[test]
fn catalog_read_resumes_interrupted_member_rollback() {
    for phase in [
        "activated",
        "catalogPrepared",
        "memberActivated",
        "memberCatalogPrepared",
    ] {
        for restored in [false, true] {
            check_interrupted_rollback(phase, restored);
        }
    }
}
