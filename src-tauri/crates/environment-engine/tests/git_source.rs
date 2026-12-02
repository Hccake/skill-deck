use environment_engine::git_source::{validate_git_source, GitSourceInputError};

#[test]
fn submodule_status_requires_every_recorded_commit_to_be_present() {
    use environment_engine::git_source::submodules_complete;
    let commit = "0123456789abcdef0123456789abcdef01234567";
    for output in [
        String::new(),
        format!(" {commit} vendor/lib (heads/main)\n"),
        format!(" {commit} vendor/lib\r\n {commit} vendor/lib/nested (v1)\r\n"),
    ] {
        assert!(submodules_complete(&output), "{output:?}");
    }
    for output in [
        format!("-{commit} vendor/lib\n"),
        format!("+{commit} vendor/lib\n"),
        format!("U{commit} vendor/lib\n"),
        format!(" {commit} vendor/lib\n-{commit} vendor/lib/nested\n"),
        "unexpected diagnostic\n".into(),
        " \n".into(),
        format!(" {commit}"),
        format!(" {commit} \n"),
        " 0123 vendor/lib\n".into(),
    ] {
        assert!(!submodules_complete(&output), "{output:?}");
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
