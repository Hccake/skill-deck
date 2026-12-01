//! 来源版本摘要，供 Native 与 Worker 共用。

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use icu_collator::{Collator, CollatorBorrowed};
use sha2::{Digest, Sha256};

static COLLATOR: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
    Collator::try_new(icu_locale_core::locale!("en-US").into(), Default::default())
        .expect("compiled English collation data")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentHashProfile {
    LegacyV1,
    PortableV2,
}

/// 版本比较保留原始文件名；只跳过这两种目录中的内容。
pub fn includes_file(relative_path: &str) -> bool {
    let mut parts = relative_path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() && matches!(part, ".git" | "node_modules") {
            return false;
        }
    }
    true
}

/// 文件读取可来自磁盘或内容存储，摘要始终使用同一排序、路径和字节规则。
pub fn hash_files<T, R: Read>(
    mut files: Vec<(String, T)>,
    mut open: impl FnMut(T) -> io::Result<R>,
    is_cancelled: impl Fn() -> bool,
) -> io::Result<String> {
    files.retain(|(path, _)| includes_file(path));
    files.sort_by(|left, right| COLLATOR.compare(&left.0, &right.0));
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    for (path, file) in files {
        check_cancelled(&is_cancelled)?;
        hash.update(path.as_bytes());
        let mut reader = open(file)?;
        loop {
            check_cancelled(&is_cancelled)?;
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
    }
    check_cancelled(&is_cancelled)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// 按记录使用的算法处理文件。文件集合的路径使用 CLI 的相对路径规则。
pub fn hash_files_with_profile<T: Clone, R: Read>(
    profile: ContentHashProfile,
    mut files: Vec<(String, T)>,
    open: impl FnMut(T) -> io::Result<R>,
    is_cancelled: impl Fn() -> bool,
) -> io::Result<String> {
    match profile {
        ContentHashProfile::LegacyV1 => hash_files(files, open, is_cancelled),
        ContentHashProfile::PortableV2 => {
            files.retain(|(path, _)| {
                let mut parts = path
                    .split(['/', '\\'])
                    .filter(|part| !part.is_empty())
                    .peekable();
                while let Some(part) = parts.next() {
                    if portable_excludes(part, parts.peek().is_some()) {
                        return false;
                    }
                }
                true
            });
            hash_portable_files(files, open, is_cancelled)
        }
    }
}

pub fn portable_excludes(name: &str, is_directory: bool) -> bool {
    name == "metadata.json"
        || (is_directory && matches!(name, ".git" | "__pycache__" | "__pypackages__"))
}

fn hash_portable_files<T: Clone, R: Read>(
    mut files: Vec<(String, T)>,
    mut open: impl FnMut(T) -> io::Result<R>,
    is_cancelled: impl Fn() -> bool,
) -> io::Result<String> {
    check_cancelled(&is_cancelled)?;
    for (path, _) in &mut files {
        if path.contains('\\') {
            *path = path.replace('\\', "/");
        }
    }
    files.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));

    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    for (path, file) in files {
        check_cancelled(&is_cancelled)?;
        // 文件长度先于正文参与哈希。重开文件标识进行两遍有界读取，
        // 避免为确认行尾和 NUL 而把整个文件保存在内存中。
        let measured = measure_portable_content(open(file.clone())?, &is_cancelled)?;
        check_cancelled(&is_cancelled)?;
        let mut reader = open(file)?;
        hash.update(path.as_bytes());
        hash.update([0]);
        hash.update(measured.normalized_length.to_string().as_bytes());
        hash.update([0]);
        let mut raw_hash = Sha256::new();
        let mut pending_cr = false;
        let mut normalized = [0_u8; 64 * 1024 + 1];
        loop {
            check_cancelled(&is_cancelled)?;
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            let bytes = &buffer[..count];
            raw_hash.update(bytes);
            if measured.binary {
                hash.update(bytes);
            } else {
                let mut written = 0;
                for &byte in bytes {
                    if pending_cr && byte != b'\n' {
                        normalized[written] = b'\r';
                        written += 1;
                    }
                    pending_cr = byte == b'\r';
                    if !pending_cr {
                        normalized[written] = byte;
                        written += 1;
                    }
                }
                hash.update(&normalized[..written]);
            }
        }
        check_cancelled(&is_cancelled)?;
        if pending_cr {
            hash.update(b"\r");
        }
        let raw_digest: [u8; 32] = raw_hash.finalize().into();
        if raw_digest != measured.raw_digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "source content changed while hashing",
            ));
        }
    }
    check_cancelled(&is_cancelled)?;
    Ok(format!("{:x}", hash.finalize()))
}

struct PortableContentMeasurement {
    normalized_length: u64,
    binary: bool,
    raw_digest: [u8; 32],
}

fn measure_portable_content(
    mut reader: impl Read,
    is_cancelled: &impl Fn() -> bool,
) -> io::Result<PortableContentMeasurement> {
    let mut buffer = [0_u8; 64 * 1024];
    let mut raw_length = 0_u64;
    let mut crlf_count = 0_u64;
    let mut binary = false;
    let mut previous_cr = false;
    let mut hash = Sha256::new();
    loop {
        check_cancelled(is_cancelled)?;
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let bytes = &buffer[..count];
        raw_length += count as u64;
        crlf_count += u64::from(previous_cr && bytes[0] == b'\n');
        crlf_count += bytes.windows(2).filter(|pair| *pair == b"\r\n").count() as u64;
        previous_cr = bytes[count - 1] == b'\r';
        binary |= bytes.contains(&0);
        hash.update(bytes);
    }
    check_cancelled(is_cancelled)?;
    Ok(PortableContentMeasurement {
        normalized_length: raw_length - if binary { 0 } else { crlf_count },
        binary,
        raw_digest: hash.finalize().into(),
    })
}

/// 从普通来源文件计算版本；安装时省略的 metadata 和缓存文件仍属于来源版本。
pub fn hash_directory(root: &Path, is_cancelled: impl Fn() -> bool) -> io::Result<String> {
    let mut files = Vec::new();
    collect_files(root, "", &mut files, &is_cancelled)?;
    hash_files(files, fs::File::open, is_cancelled)
}

fn collect_files(
    directory: &Path,
    prefix: &str,
    files: &mut Vec<(String, PathBuf)>,
    is_cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    let mut entries = fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        check_cancelled(is_cancelled)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 source path"))?;
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let kind = entry.file_type()?;
        if kind.is_dir() && !matches!(name.as_str(), ".git" | "node_modules") {
            collect_files(&entry.path(), &path, files, is_cancelled)?;
        } else if kind.is_file() {
            files.push((path, entry.path()));
        }
    }
    Ok(())
}

fn check_cancelled(is_cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "source hash cancelled",
        ))
    } else {
        Ok(())
    }
}
