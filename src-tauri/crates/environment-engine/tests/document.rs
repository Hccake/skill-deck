#![cfg(target_os = "linux")]

use environment_engine::atomic_document::PublicationState;
use environment_engine::document::{
    read_documents, remove_document_if_revision, write_document_atomic, DocumentQuery,
    DocumentRequest, DocumentState, DocumentWriteError,
};
use sha2::Digest;

#[test]
fn conditional_document_write_replaces_a_file_and_returns_its_revision() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state/projects.json");

    let bytes = br#"{"projects":[]}"#;
    let revision = write_document_atomic(&path, None, bytes, 1024).unwrap();
    let expected = format!("sha256:{:x}", sha2::Sha256::digest(bytes));
    assert_eq!(revision, expected);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    let replacement = br#"{"projects":["demo"]}"#;
    let replacement_revision =
        write_document_atomic(&path, Some(&revision), replacement, 1024).unwrap();
    assert_eq!(
        replacement_revision,
        format!("sha256:{:x}", sha2::Sha256::digest(replacement))
    );
    assert_eq!(std::fs::read(&path).unwrap(), replacement);
}

#[test]
fn conditional_document_remove_preserves_a_changed_target() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("applications/project.json");
    let revision = write_document_atomic(&path, None, b"current", 1024).unwrap();

    assert_eq!(
        remove_document_if_revision(&path, Some("sha256:wrong"), 1024).unwrap_err(),
        DocumentWriteError::Conflict
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"current");

    remove_document_if_revision(&path, Some(&revision), 1024).unwrap();
    assert!(!path.exists());
}

#[test]
fn conditional_document_write_rejects_a_changed_file_without_overwriting_it() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state/projects.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"old").unwrap();

    assert_eq!(
        write_document_atomic(&path, Some("sha256:wrong"), b"new", 1024).unwrap_err(),
        DocumentWriteError::Conflict
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    assert_eq!(
        std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
        1
    );
}

#[test]
fn conditional_document_write_checks_the_current_users_write_permission() {
    use std::os::unix::fs::PermissionsExt;
    for mode in [0o464, 0o446] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock.json");
        let revision = write_document_atomic(&path, None, b"old", 1024).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let result = write_document_atomic(&path, Some(&revision), b"new", 1024);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            "document is not writable",
            "mode {mode:o}"
        );
        assert_eq!(std::fs::read(path).unwrap(), b"old");
    }
}

#[test]
fn conditional_document_write_preserves_a_read_only_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("lock.json");
    let revision = write_document_atomic(&path, None, b"old", 1024).unwrap();
    let writable = std::fs::metadata(&path).unwrap().permissions();
    let mut readonly = writable.clone();
    readonly.set_readonly(true);
    std::fs::set_permissions(&path, readonly).unwrap();
    let result = write_document_atomic(&path, Some(&revision), b"new", 1024);
    std::fs::set_permissions(&path, writable).unwrap();
    assert_eq!(result.unwrap_err().to_string(), "document is not writable");
    assert_eq!(std::fs::read(path).unwrap(), b"old");
}

#[test]
fn conditional_document_write_rejects_directory_and_symlink_targets() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("state");
    std::fs::create_dir(&directory).unwrap();
    assert_eq!(
        write_document_atomic(&directory, None, b"new", 1024).unwrap_err(),
        DocumentWriteError::InvalidTarget
    );
    let target = temp.path().join("target");
    std::fs::write(&target, b"old").unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_eq!(
        write_document_atomic(&link, None, b"new", 1024).unwrap_err(),
        DocumentWriteError::InvalidTarget
    );
}

#[test]
fn optional_documents_are_bounded_and_isolated() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("document");
    let directory = temp.path().join("directory");
    std::fs::write(&file, b"abcdef").unwrap();
    std::fs::create_dir(&directory).unwrap();

    let response = read_documents(&DocumentRequest {
        queries: vec![
            DocumentQuery {
                path: file,
                limit: 4,
            },
            DocumentQuery {
                path: temp.path().join("missing"),
                limit: 4,
            },
            DocumentQuery {
                path: directory,
                limit: 4,
            },
        ],
        aggregate_limit: 8,
    })
    .unwrap();

    assert_eq!(
        response.facts[0].state,
        DocumentState::Bytes(b"abcd".to_vec())
    );
    assert!(response.facts[0].truncated);
    assert_eq!(response.facts[1].state, DocumentState::Missing);
    assert_eq!(response.facts[2].state, DocumentState::NotFile);
    assert_eq!(response.total_content_bytes, 4);
}

#[test]
fn conditional_writes_and_removals_reject_an_oversized_current_document() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.json");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(32).unwrap();

    assert_eq!(
        write_document_atomic(&path, None, b"new", 16).unwrap_err(),
        DocumentWriteError::Io {
            phase: environment_engine::atomic_document::WritePhase::BeforePublish,
            publication: PublicationState::NotPublished,
        }
    );
    assert_eq!(
        remove_document_if_revision(&path, None, 16).unwrap_err(),
        DocumentWriteError::Io {
            phase: environment_engine::atomic_document::WritePhase::BeforePublish,
            publication: PublicationState::NotPublished,
        }
    );
    assert_eq!(std::fs::metadata(path).unwrap().len(), 32);
}

#[test]
fn agent_history_global_lock_becomes_read_only_while_waiting() {
    use environment_engine::document::{write_document_atomic, DocumentWriteError};
    use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
    let temp = tempfile::tempdir().unwrap();
    let doc = temp.path().join(".skill-lock.json");
    let mutex = temp.path().join(".skill-lock.json.lock");
    let old = br#"{"version":3,"skills":{}}"#;
    let rev = write_document_atomic(&doc, None, old, 4096).unwrap();
    fs::write(&mutex, b"busy").unwrap();
    let path = doc.clone();
    let change = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
        fs::remove_file(mutex).unwrap();
    });
    let result = write_document_atomic(
        &doc,
        Some(&rev),
        br#"{"version":3,"skills":{},"lastSelectedAgents":["codex"]}"#,
        4096,
    );
    change.join().unwrap();
    assert!(matches!(result, Err(DocumentWriteError::NotWritable)));
    assert_eq!(fs::read(&doc).unwrap(), old);
}
