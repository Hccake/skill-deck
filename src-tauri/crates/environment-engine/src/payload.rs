mod installed;
pub use installed::read_installed_entries;

use crate::source_hash::portable_excludes;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MANIFEST_FILE: &str = "manifest.json";
const BLOB_LIST_FILE: &str = "blob-list";
const BLOBS_DIRECTORY: &str = "blobs";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PayloadEntryKind {
    File,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PayloadEntry {
    pub relative_path: String,
    pub kind: PayloadEntryKind,
    pub blob_id: Option<String>,
    pub content_hash: Option<String>,
    pub size: u64,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PayloadManifest {
    pub entries: Vec<PayloadEntry>,
    pub payload_root_hash: String,
    pub payload_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltPayload {
    pub manifest: PayloadManifest,
    pub total_bytes: u64,
    pub computed_hash: String,
    pub portable_hash: String,
}

#[derive(Debug)]
pub enum PayloadError {
    Io(std::io::Error),
    Json(serde_json::Error),
    InvalidSource,
    DestinationExists,
    UnsafeSourceLink { path: PathBuf },
    InvalidPayload,
    UnsupportedPlatform,
    Cancelled,
}

impl fmt::Display for PayloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for PayloadError {}

impl From<std::io::Error> for PayloadError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for PayloadError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

pub fn build_payload(
    source_root: &Path,
    payload_root: &Path,
) -> Result<BuiltPayload, PayloadError> {
    build_payload_with_cancel(source_root, payload_root, || false)
}

pub fn build_payload_with_cancel<F>(
    source_root: &Path,
    payload_root: &Path,
    is_cancelled: F,
) -> Result<BuiltPayload, PayloadError>
where
    F: Fn() -> bool,
{
    let physical_root = fs::canonicalize(source_root).map_err(|_| PayloadError::InvalidSource)?;
    if !physical_root.is_dir() {
        return Err(PayloadError::InvalidSource);
    }
    if fs::symlink_metadata(payload_root).is_ok() {
        return Err(PayloadError::DestinationExists);
    }
    fs::create_dir(payload_root)?;
    let result = build_payload_in_root(&physical_root, payload_root, &is_cancelled);
    if result.is_err() {
        let _ = fs::remove_dir_all(payload_root);
    }
    result
}

pub fn verify_payload(payload_root: &Path) -> Result<PayloadManifest, PayloadError> {
    ensure_payload_root(payload_root)?;
    let manifest_path = payload_root.join(MANIFEST_FILE);
    ensure_regular_file(&manifest_path)?;
    let manifest: PayloadManifest = serde_json::from_reader(fs::File::open(manifest_path)?)?;
    verify_manifest(&manifest)?;

    let blob_ids = manifest_blob_ids(&manifest)?;
    let blob_list_path = payload_root.join(BLOB_LIST_FILE);
    ensure_regular_file(&blob_list_path)?;
    let blob_list = fs::read_to_string(blob_list_path)?;
    let listed = blob_list
        .lines()
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    if listed != blob_ids || blob_list.lines().count() != blob_ids.len() {
        return Err(PayloadError::InvalidPayload);
    }
    for blob_id in blob_ids {
        let blob = payload_root.join(BLOBS_DIRECTORY).join(&blob_id);
        ensure_regular_file(&blob)?;
        if file_sha256(&blob)? != blob_id {
            return Err(PayloadError::InvalidPayload);
        }
    }
    Ok(manifest)
}

pub fn read_blob(payload_root: &Path, blob_id: &str) -> Result<Option<fs::File>, PayloadError> {
    if !valid_blob_id(blob_id) {
        return Err(PayloadError::InvalidPayload);
    }
    ensure_payload_root(payload_root)?;
    let path = payload_root.join(BLOBS_DIRECTORY).join(blob_id);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            if file_sha256(&path)? != blob_id {
                return Err(PayloadError::InvalidPayload);
            }
            Ok(Some(fs::File::open(path)?))
        }
        Ok(_) => Err(PayloadError::InvalidPayload),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn source_metadata_fingerprint(source_root: &Path) -> Result<String, PayloadError> {
    if !cfg!(target_os = "linux") {
        return Err(PayloadError::UnsupportedPlatform);
    }
    let physical_root = fs::canonicalize(source_root).map_err(|_| PayloadError::InvalidSource)?;
    if !physical_root.is_dir() {
        return Err(PayloadError::InvalidSource);
    }
    fingerprint_source_tree(&physical_root, UnsafeLinkHandling::Reject)
}

/// Native 发现阶段只记录危险链接本身，准备所选 Skill 时再拒绝此链接。
pub fn native_source_metadata_fingerprint(source_root: &Path) -> Result<String, PayloadError> {
    fingerprint_source_tree(&fs::canonicalize(source_root)?, UnsafeLinkHandling::Record)
}

#[derive(Clone, Copy)]
enum UnsafeLinkHandling {
    Record,
    Reject,
}

fn fingerprint_source_tree(
    physical_root: &Path,
    unsafe_links: UnsafeLinkHandling,
) -> Result<String, PayloadError> {
    let mut hash = Sha256::new();
    hash.update(b"skill-deck-source-metadata-v2\0");
    fingerprint_directory(
        physical_root,
        physical_root,
        Path::new(""),
        &mut vec![physical_root.to_path_buf()],
        unsafe_links,
        &mut hash,
    )?;
    Ok(format!("{:x}", hash.finalize()))
}

fn fingerprint_directory(
    physical_root: &Path,
    directory: &Path,
    prefix: &Path,
    ancestors: &mut Vec<PathBuf>,
    unsafe_links: UnsafeLinkHandling,
    hash: &mut Sha256,
) -> Result<(), PayloadError> {
    for entry in sorted_directory_entries(directory)? {
        let path = entry.path();
        let name = entry.file_name();
        let relative = prefix.join(&name);
        let link_metadata = fs::symlink_metadata(&path)?;
        let is_link = link_metadata.file_type().is_symlink();
        let link = is_link.then(|| fs::read_link(&path)).transpose()?;
        let (target, metadata) = if is_link {
            match safe_internal_link_target(physical_root, &path).and_then(|target| {
                let metadata = fs::metadata(&target).map_err(|_| unsafe_link(&path))?;
                Ok((target, metadata))
            }) {
                Ok(resolved) => resolved,
                Err(error) => {
                    match unsafe_links {
                        UnsafeLinkHandling::Record => {
                            fingerprint_entry(hash, &relative, &link_metadata, link.as_deref())
                        }
                        UnsafeLinkHandling::Reject => return Err(error),
                    }
                    continue;
                }
            }
        } else {
            (path, link_metadata)
        };
        if portable_excludes(&name.to_string_lossy(), metadata.is_dir()) {
            continue;
        }
        fingerprint_entry(hash, &relative, &metadata, link.as_deref());
        if metadata.is_dir() {
            if ancestors.contains(&target) {
                match unsafe_links {
                    UnsafeLinkHandling::Record => continue,
                    UnsafeLinkHandling::Reject => return Err(unsafe_link(&target)),
                }
            }
            ancestors.push(target.clone());
            fingerprint_directory(
                physical_root,
                &target,
                &relative,
                ancestors,
                unsafe_links,
                hash,
            )?;
            ancestors.pop();
        }
    }
    Ok(())
}

fn fingerprint_entry(
    hash: &mut Sha256,
    relative: &Path,
    metadata: &fs::Metadata,
    link: Option<&Path>,
) {
    hash.update(relative.as_os_str().as_encoded_bytes());
    hash.update([0]);
    if let Some(link) = link {
        hash.update(link.as_os_str().as_encoded_bytes());
    }
    hash.update([0, u8::from(metadata.is_file()), u8::from(metadata.is_dir())]);
    hash.update(metadata.len().to_le_bytes());
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .unwrap_or_default();
    hash.update(modified.as_nanos().to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        hash.update(metadata.permissions().mode().to_le_bytes());
    }
}

fn build_payload_in_root(
    physical_root: &Path,
    payload_root: &Path,
    is_cancelled: &impl Fn() -> bool,
) -> Result<BuiltPayload, PayloadError> {
    ensure_not_cancelled(is_cancelled)?;
    let blobs_root = payload_root.join(BLOBS_DIRECTORY);
    fs::create_dir(&blobs_root)?;
    let mut entries = Vec::new();
    let mut ancestors = vec![physical_root.to_path_buf()];
    collect_payload_entries(
        physical_root,
        physical_root,
        Path::new(""),
        &blobs_root,
        &mut entries,
        &mut ancestors,
        is_cancelled,
    )?;
    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let payload_root_hash = compute_payload_root_hash(&entries);
    let manifest = PayloadManifest {
        entries,
        payload_id: payload_root_hash.clone(),
        payload_root_hash,
    };
    verify_manifest(&manifest)?;
    let blob_ids = manifest_blob_ids(&manifest)?;
    write_blob_list(&payload_root.join(BLOB_LIST_FILE), &blob_ids)?;
    serde_json::to_writer(
        fs::File::create(payload_root.join(MANIFEST_FILE))?,
        &manifest,
    )?;
    let total_bytes = manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == PayloadEntryKind::File)
        .map(|entry| (entry.blob_id.as_deref().unwrap(), entry.size))
        .collect::<std::collections::BTreeMap<_, _>>()
        .values()
        .sum();
    let hash_error = |error: std::io::Error| {
        if error.kind() == std::io::ErrorKind::Interrupted {
            PayloadError::Cancelled
        } else {
            PayloadError::Io(error)
        }
    };
    let computed_hash =
        crate::source_hash::hash_directory(physical_root, is_cancelled).map_err(hash_error)?;
    let files = manifest
        .entries
        .iter()
        .filter_map(|entry| {
            entry
                .blob_id
                .as_ref()
                .map(|id| (entry.relative_path.clone(), blobs_root.join(id)))
        })
        .collect();
    let portable_hash = crate::source_hash::hash_files_with_profile(
        crate::source_hash::ContentHashProfile::PortableV2,
        files,
        fs::File::open,
        is_cancelled,
    )
    .map_err(hash_error)?;
    Ok(BuiltPayload {
        manifest,
        total_bytes,
        computed_hash,
        portable_hash,
    })
}

fn collect_payload_entries(
    physical_root: &Path,
    current: &Path,
    relative_root: &Path,
    blobs_root: &Path,
    entries: &mut Vec<PayloadEntry>,
    ancestors: &mut Vec<PathBuf>,
    is_cancelled: &impl Fn() -> bool,
) -> Result<(), PayloadError> {
    for entry in sorted_directory_entries(current)? {
        ensure_not_cancelled(is_cancelled)?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        let path = entry.path();
        let relative = relative_root.join(&name);
        let relative_path = normalized_relative_path(&relative)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_symlink()
            && portable_excludes(name_text.as_ref(), metadata.is_dir())
        {
            continue;
        }
        if metadata.file_type().is_symlink() {
            let target = safe_internal_link_target(physical_root, &path)?;
            let target_metadata = fs::metadata(&target).map_err(|_| unsafe_link(&path))?;
            if portable_excludes(name_text.as_ref(), target_metadata.is_dir()) {
                continue;
            }
            if target_metadata.is_dir() {
                if ancestors.contains(&target) {
                    return Err(unsafe_link(&path));
                }
                entries.push(directory_entry(relative_path));
                ancestors.push(target.clone());
                let result = collect_payload_entries(
                    physical_root,
                    &target,
                    &relative,
                    blobs_root,
                    entries,
                    ancestors,
                    is_cancelled,
                );
                ancestors.pop();
                result?;
            } else if target_metadata.is_file() {
                add_payload_file(
                    &target,
                    relative_path,
                    &target_metadata,
                    blobs_root,
                    entries,
                    is_cancelled,
                )?;
            } else {
                return Err(unsafe_link(&path));
            }
        } else if metadata.is_dir() {
            entries.push(directory_entry(relative_path));
            let canonical = fs::canonicalize(&path).map_err(|_| unsafe_link(&path))?;
            ancestors.push(canonical);
            let result = collect_payload_entries(
                physical_root,
                &path,
                &relative,
                blobs_root,
                entries,
                ancestors,
                is_cancelled,
            );
            ancestors.pop();
            result?;
        } else if metadata.is_file() {
            add_payload_file(
                &path,
                relative_path,
                &metadata,
                blobs_root,
                entries,
                is_cancelled,
            )?;
        }
    }
    Ok(())
}

fn add_payload_file(
    source: &Path,
    relative_path: String,
    metadata: &fs::Metadata,
    blobs_root: &Path,
    entries: &mut Vec<PayloadEntry>,
    is_cancelled: &impl Fn() -> bool,
) -> Result<(), PayloadError> {
    let temporary = blobs_root.join(format!(".copy-{}", entries.len()));
    let mut input = fs::File::open(source)?;
    let mut output = fs::File::create(&temporary)?;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        ensure_not_cancelled(is_cancelled)?;
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
    }
    output.flush()?;
    let blob_id = file_sha256(&temporary)?;
    let blob = blobs_root.join(&blob_id);
    if fs::symlink_metadata(&blob).is_ok() {
        fs::remove_file(&temporary)?;
    } else {
        fs::rename(&temporary, &blob)?;
    }
    set_private_permissions(&blob)?;
    let copied_size = fs::metadata(&blob)?.len();
    entries.push(PayloadEntry {
        relative_path,
        kind: PayloadEntryKind::File,
        blob_id: Some(blob_id.clone()),
        content_hash: Some(blob_id),
        size: copied_size,
        executable: is_executable(metadata),
    });
    Ok(())
}

fn verify_manifest(manifest: &PayloadManifest) -> Result<(), PayloadError> {
    if manifest.payload_id != manifest.payload_root_hash
        || compute_payload_root_hash(&manifest.entries) != manifest.payload_root_hash
    {
        return Err(PayloadError::InvalidPayload);
    }
    let mut previous_path = None;
    for entry in &manifest.entries {
        if entry.relative_path.is_empty()
            || entry.relative_path.starts_with('/')
            || entry.relative_path.contains('\\')
            || entry
                .relative_path
                .split('/')
                .any(|component| component.is_empty() || matches!(component, "." | ".."))
            || previous_path.is_some_and(|previous| previous >= entry.relative_path.as_str())
        {
            return Err(PayloadError::InvalidPayload);
        }
        previous_path = Some(entry.relative_path.as_str());
        match entry.kind {
            PayloadEntryKind::Directory
                if entry.blob_id.is_some()
                    || entry.content_hash.is_some()
                    || entry.size != 0
                    || entry.executable =>
            {
                return Err(PayloadError::InvalidPayload);
            }
            PayloadEntryKind::File
                if entry.blob_id.is_none()
                    || entry.blob_id.as_deref() != entry.content_hash.as_deref()
                    || !entry.blob_id.as_deref().is_some_and(valid_blob_id) =>
            {
                return Err(PayloadError::InvalidPayload);
            }
            _ => {}
        }
    }
    Ok(())
}

fn manifest_blob_ids(manifest: &PayloadManifest) -> Result<BTreeSet<String>, PayloadError> {
    verify_manifest(manifest)?;
    Ok(manifest
        .entries
        .iter()
        .filter_map(|entry| entry.blob_id.clone())
        .collect())
}

pub fn compute_payload_root_hash(entries: &[PayloadEntry]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"skill-deck-payload-v1\0");
    for entry in entries {
        hasher.update(entry.relative_path.as_bytes());
        hasher.update([0]);
        hasher.update([match entry.kind {
            PayloadEntryKind::File => 1,
            PayloadEntryKind::Directory => 2,
        }]);
        hasher.update(entry.size.to_le_bytes());
        hasher.update([u8::from(entry.executable)]);
        if let Some(content_hash) = &entry.content_hash {
            hasher.update(content_hash.as_bytes());
        }
        hasher.update([0]);
    }
    format!("{:x}", hasher.finalize())
}

fn file_sha256(path: &Path) -> Result<String, PayloadError> {
    let mut hasher = Sha256::new();
    hash_file_into(path, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn hash_file_into(path: &Path, hasher: &mut Sha256) -> Result<(), PayloadError> {
    let mut reader = BufReader::new(fs::File::open(path)?);
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        hasher.update(&buffer[..read]);
    }
}

fn write_blob_list(path: &Path, blob_ids: &BTreeSet<String>) -> Result<(), PayloadError> {
    let mut file = fs::File::create(path)?;
    for blob_id in blob_ids {
        writeln!(file, "{blob_id}")?;
    }
    Ok(())
}

fn ensure_payload_root(path: &Path) -> Result<(), PayloadError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| PayloadError::InvalidPayload)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(PayloadError::InvalidPayload);
    }
    let blobs = path.join(BLOBS_DIRECTORY);
    let metadata = fs::symlink_metadata(blobs).map_err(|_| PayloadError::InvalidPayload)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(PayloadError::InvalidPayload);
    }
    Ok(())
}

fn ensure_regular_file(path: &Path) -> Result<(), PayloadError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| PayloadError::InvalidPayload)?;
    if metadata.is_file() && !metadata.file_type().is_symlink() {
        Ok(())
    } else {
        Err(PayloadError::InvalidPayload)
    }
}

fn safe_internal_link_target(physical_root: &Path, link: &Path) -> Result<PathBuf, PayloadError> {
    let target = fs::canonicalize(link).map_err(|_| unsafe_link(link))?;
    if target.starts_with(physical_root) {
        Ok(target)
    } else {
        Err(unsafe_link(link))
    }
}

fn unsafe_link(path: &Path) -> PayloadError {
    PayloadError::UnsafeSourceLink {
        path: path.to_path_buf(),
    }
}

fn directory_entry(relative_path: String) -> PayloadEntry {
    PayloadEntry {
        relative_path,
        kind: PayloadEntryKind::Directory,
        blob_id: None,
        content_hash: None,
        size: 0,
        executable: false,
    }
}

fn sorted_directory_entries(path: &Path) -> Result<Vec<fs::DirEntry>, PayloadError> {
    let mut entries = fs::read_dir(path)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

/// 将本机相对路径编码为快照路径，任何分量都必须能无损表示。
pub fn normalized_relative_path(path: &Path) -> Result<String, PayloadError> {
    path.components()
        .map(|component| {
            component
                .as_os_str()
                .to_str()
                .map(str::to_string)
                .ok_or(PayloadError::InvalidSource)
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|components| components.join("/"))
}

fn valid_blob_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn ensure_not_cancelled(is_cancelled: &impl Fn() -> bool) -> Result<(), PayloadError> {
    if is_cancelled() {
        Err(PayloadError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> Result<(), PayloadError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> Result<(), PayloadError> {
    Ok(())
}
