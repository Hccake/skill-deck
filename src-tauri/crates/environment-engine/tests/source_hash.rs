use environment_engine::payload::build_payload;
use environment_engine::source_hash::{
    hash_directory, hash_files_with_profile, ContentHashProfile,
};
use serde::Deserialize;
use std::cell::Cell;
use std::fs;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

#[test]
fn source_hash_matches_cli_vectors_before_install_filtering() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/cli-content-hashes.json")).unwrap();
    for vector in fixture["vectors"].as_array().unwrap() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        for (relative, content) in vector["files"].as_object().unwrap() {
            let path = relative
                .split('/')
                .fold(source.clone(), |path, part| path.join(part));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content.as_str().unwrap()).unwrap();
        }
        let built = build_payload(&source, &temp.path().join("payload")).unwrap();
        let expected = vector["expected"].as_str().unwrap();
        assert_eq!(built.computed_hash, expected, "{}", vector["name"]);
        assert_eq!(
            hash_directory(&source, || false).unwrap(),
            expected,
            "{}",
            vector["name"]
        );
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FixtureContent {
    Text(String),
    Bytes(Vec<u8>),
}

impl FixtureContent {
    fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Text(text) => text.into_bytes(),
            Self::Bytes(bytes) => bytes,
        }
    }
}

#[derive(Deserialize)]
struct PortableVector {
    name: String,
    files: Vec<(String, FixtureContent)>,
    expected: String,
}

#[derive(Deserialize)]
struct PortableDirectoryVector {
    #[serde(flatten)]
    vector: PortableVector,
    #[serde(default)]
    links: Vec<(String, String)>,
    #[serde(default)]
    outside: Vec<(String, FixtureContent)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PortableFixtures {
    file_sets: Vec<PortableVector>,
    directories: Vec<PortableDirectoryVector>,
}

fn portable_fixtures() -> PortableFixtures {
    serde_json::from_str(include_str!("fixtures/cli-portable-hashes.json")).unwrap()
}

#[test]
fn portable_file_sets_match_fixed_cli_vectors() {
    for vector in portable_fixtures().file_sets {
        let files = vector
            .files
            .into_iter()
            .map(|(path, content)| (path, content.into_bytes()))
            .collect::<Vec<_>>();
        let reversed = files.iter().cloned().rev().collect();
        for entries in [files, reversed] {
            let actual = hash_files_with_profile(
                ContentHashProfile::PortableV2,
                entries,
                |content| Ok(Cursor::new(content)),
                || false,
            )
            .unwrap();
            assert_eq!(actual, vector.expected, "{}", vector.name);
        }
    }
}

fn fixture_path(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

#[cfg(windows)]
#[allow(
    clippy::disallowed_methods,
    reason = "environment-engine 的独立测试若依赖 app 的进程封装会形成循环依赖，此处只为固定夹具创建目录联接"
)]
fn create_fixture_junction(working_dir: &Path, relative: &str, target: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let link = fixture_path(Path::new("skill"), relative);
    let target = fixture_path(link.parent().unwrap(), target);
    let output = std::process::Command::new("cmd.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/d", "/c", "mklink", "/j"])
        .arg(link)
        .arg(target)
        .current_dir(working_dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn prepare_directory(vector: PortableDirectoryVector) -> (tempfile::TempDir, String) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("skill");
    for (base, files) in [
        (root.as_path(), vector.vector.files),
        (temp.path(), vector.outside),
    ] {
        for (relative, content) in files {
            let path = fixture_path(base, &relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content.into_bytes()).unwrap();
        }
    }
    for (relative, target) in vector.links {
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            fixture_path(Path::new(""), &target),
            fixture_path(&root, &relative),
        )
        .unwrap();
        #[cfg(windows)]
        create_fixture_junction(temp.path(), &relative, &target);
        #[cfg(not(any(unix, windows)))]
        unreachable!("link fixture {relative} → {target}");
    }
    (temp, vector.vector.expected)
}

fn assert_directory_vector(name: &str) {
    let vector = portable_fixtures()
        .directories
        .into_iter()
        .find(|vector| vector.vector.name == name)
        .unwrap();
    let (temp, expected) = prepare_directory(vector);
    let root = temp.path().join("skill");
    // CLI 向量会忽略危险链接；实际安装入口要求先拒绝这些内容。
    assert!(build_payload(&root, &temp.path().join("rejected")).is_err());
    for name in ["docs/loop", "escape", "escaped.md", "broken.md", "cycle.md"] {
        let path = fixture_path(&root, name);
        if fs::symlink_metadata(&path).is_ok() {
            #[cfg(windows)]
            if path.is_dir() {
                fs::remove_dir(&path).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            #[cfg(not(windows))]
            fs::remove_file(&path).unwrap();
        }
    }
    let actual = build_payload(&root, &temp.path().join("payload"))
        .unwrap()
        .portable_hash;
    assert_eq!(actual, expected, "{name}");
}

#[test]
fn portable_directory_excludes_installer_entries() {
    let vector = portable_fixtures()
        .directories
        .into_iter()
        .find(|entry| entry.vector.name == "directory-filtering")
        .unwrap();
    let (temp, expected) = prepare_directory(vector);
    let root = temp.path().join("skill");
    let pinned = build_payload(&root, &temp.path().join("pinned")).unwrap();
    assert_eq!(pinned.portable_hash, expected);
    assert!(pinned
        .manifest
        .entries
        .iter()
        .any(|entry| entry.relative_path == "nested/.git"));
    assert!(!pinned
        .manifest
        .entries
        .iter()
        .any(|entry| entry.relative_path.contains("metadata.json")));
}

#[cfg(any(unix, windows))]
#[test]
fn portable_directory_links_count_by_alias_and_stay_inside_the_root() {
    assert_directory_vector("internal-directory-links");
}

#[cfg(unix)]
#[test]
fn portable_file_links_count_by_alias_and_reject_unusable_links() {
    assert_directory_vector("internal-file-links");
}

#[cfg(unix)]
#[test]
fn portable_file_link_to_a_socket_is_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("SKILL.md"), "demo").unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(source.join("socket")).unwrap();
    std::os::unix::fs::symlink("socket", source.join("linked-socket")).unwrap();

    assert!(build_payload(&source, &temp.path().join("payload")).is_err());
}

#[test]
fn portable_streaming_preserves_chunk_boundaries_and_late_binary_markers() {
    // 固定值由 CLI 264925d 的 hashSkillFiles 生成。
    let text = [
        vec![b'a'; 65_535],
        b"\r\n".to_vec(),
        vec![b'b'; 65_535],
        b"\r\n".to_vec(),
    ]
    .concat();
    let binary = [vec![b'a'; 65_535], b"\r\n\0b\r\n".to_vec()].concat();
    for (bytes, expected) in [
        (
            text,
            "2a443cfd188c2b1cd5a983c90caa83209dcb55c0418b47b08d9bc214f5eeaecd",
        ),
        (
            binary,
            "3252a8fc2538382480fb8077e8de669e4eee5f314fdb52db58121bf22f8ef196",
        ),
    ] {
        let actual = hash_files_with_profile(
            ContentHashProfile::PortableV2,
            vec![("SKILL.md".into(), bytes.as_slice())],
            |bytes| Ok(Cursor::new(bytes)),
            || false,
        )
        .unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn portable_hash_rejects_content_changed_while_measuring_it() {
    let mut changed = false;
    let result = hash_files_with_profile(
        ContentHashProfile::PortableV2,
        vec![("SKILL.md".into(), ())],
        |_| {
            let bytes = if changed { b"changed!" } else { b"original" };
            changed = true;
            Ok(Cursor::new(bytes))
        },
        || false,
    );
    assert!(result.is_err());
}

#[test]
fn portable_hash_can_cancel_during_streaming() {
    struct CancellingReader<'a>(&'a Cell<bool>);

    impl Read for CancellingReader<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            assert!(!self.0.replace(true), "read after cancellation");
            buffer[0] = b'a';
            Ok(1)
        }
    }

    let cancelled = Cell::new(false);
    let error = hash_files_with_profile(
        ContentHashProfile::PortableV2,
        vec![("SKILL.md".into(), ())],
        |_| Ok(CancellingReader(&cancelled)),
        || cancelled.get(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn portable_hash_returns_source_errors() {
    let error = hash_files_with_profile(
        ContentHashProfile::PortableV2,
        vec![("SKILL.md".into(), ())],
        |_| Err::<Cursor<Vec<u8>>, _>(io::ErrorKind::PermissionDenied.into()),
        || false,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}
