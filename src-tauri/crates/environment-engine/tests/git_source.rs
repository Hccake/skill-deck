use environment_engine::git_source::{validate_git_source, GitSourceInputError};

#[test]
fn submodule_status_scopes_uninitialized_paths_and_rejects_unknown_records() {
    use environment_engine::git_source::IncompleteSubmodules;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let missing = root.join("vendor/lib/nested");
    std::fs::create_dir_all(&missing).unwrap();
    let other = root.join("vendor/library");
    std::fs::create_dir_all(&other).unwrap();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    for output in [
        String::new(),
        format!(" {commit} vendor/lib (heads/main)\n"),
        format!(" {commit} vendor/lib\r\n {commit} vendor/lib/nested (v1)\r\n"),
    ] {
        assert!(!IncompleteSubmodules::inspect(root, &output)
            .unwrap()
            .affects(root));
    }
    let modules =
        IncompleteSubmodules::inspect(root, &format!("-{commit} vendor/lib/nested\n")).unwrap();
    assert!(modules.affects(root));
    assert!(modules.affects(&missing));
    assert!(!modules.affects(&other));
    for output in [
        format!("-{commit} ../outside\n"),
        format!("+{commit} vendor/lib\n"),
        format!("U{commit} vendor/lib\n"),
        format!("-{commit} missing\n"),
        "unexpected diagnostic\n".into(),
        " \n".into(),
        format!(" {commit}"),
        format!(" {commit} \n"),
        " 0123 vendor/lib\n".into(),
    ] {
        assert!(
            IncompleteSubmodules::inspect(root, &output).is_none(),
            "{output:?}"
        );
    }
}

#[test]
fn git_arguments_reject_option_injection_and_control_characters() {
    for invalid in [
        "",
        " ",
        "--upload-pack=evil",
        "-c",
        "repo\0suffix",
        "ref\nnext",
        "ref\rnext",
        "ref\tpart",
        "ref\u{7f}",
    ] {
        assert_eq!(
            validate_git_source(invalid, None),
            Err(GitSourceInputError::Url),
            "{invalid:?}"
        );
        assert_eq!(
            validate_git_source("file:///repo.git", Some(invalid)),
            Err(GitSourceInputError::Reference),
            "{invalid:?}"
        );
    }
    for reference in [
        None,
        Some("main"),
        Some("feature/review"),
        Some("refs/heads/review"),
        Some("refs/tags/v1.0"),
        Some("0123456789abcdef0123456789abcdef01234567"),
        Some("commit:0123456789abcdef0123456789abcdef01234567"),
    ] {
        for url in [
            "https://host.test/team/repo.git",
            "git@host.test:repo.git",
            "ssh://host.test/repo.git",
            "file:///C:/repo%20A.git",
            "/tmp/repo A.git",
        ] {
            assert_eq!(validate_git_source(url, reference), Ok(()));
        }
    }
    for reference in [
        "refs/heads/-option",
        "refs/tags/-option",
        "refs/heads/",
        "refs/tags/",
    ] {
        assert_eq!(
            validate_git_source("file:///repo.git", Some(reference)),
            Err(GitSourceInputError::Reference)
        );
    }
}
