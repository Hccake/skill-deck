//! 核实已经落盘的旧快照。完整枚举目录，保留原始名称和空目录，遇到链接即停止。

use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{
    directory_entry, is_executable, normalized_relative_path, PayloadEntry, PayloadEntryKind,
    PayloadError,
};

pub fn read_installed_entries(root: &Path) -> Result<Vec<PayloadEntry>, PayloadError> {
    let mut entries = Vec::new();
    visit(root, root, &mut entries)?;
    entries.sort_unstable_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(entries)
}

fn visit(root: &Path, dir: &Path, entries: &mut Vec<PayloadEntry>) -> Result<(), PayloadError> {
    let before = physical_metadata(dir)?;
    if !before.is_dir() {
        return Err(PayloadError::InvalidSource);
    }
    for child in fs::read_dir(dir)? {
        let path = child?.path();
        let metadata = physical_metadata(&path)?;
        let relative = path
            .strip_prefix(root)
            .map_err(|_| PayloadError::InvalidSource)?;
        let relative_path = normalized_relative_path(relative)?;
        if relative_path.contains('\\') {
            return Err(PayloadError::InvalidSource);
        }
        if metadata.is_dir() {
            entries.push(directory_entry(relative_path));
            visit(root, &path, entries)?;
        } else if metadata.is_file() {
            let mut file = fs::File::open(&path)?;
            check_unchanged(&metadata, &file.metadata()?)?;
            let mut digest = Sha256::new();
            let size = std::io::copy(&mut file, &mut digest)?;
            if size != metadata.len() {
                return Err(PayloadError::InvalidSource);
            }
            check_unchanged(&metadata, &physical_metadata(&path)?)?;
            let hash = format!("{:x}", digest.finalize());
            entries.push(PayloadEntry {
                relative_path,
                kind: PayloadEntryKind::File,
                size,
                executable: is_executable(&metadata),
                content_hash: Some(hash.clone()),
                blob_id: Some(hash),
            });
        } else {
            return Err(PayloadError::InvalidSource);
        }
    }
    check_unchanged(&before, &physical_metadata(dir)?)
}

fn physical_metadata(path: &Path) -> Result<fs::Metadata, PayloadError> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(PayloadError::InvalidSource);
        }
    }
    if metadata.file_type().is_symlink() {
        return Err(PayloadError::InvalidSource);
    }
    Ok(metadata)
}

fn check_unchanged(before: &fs::Metadata, after: &fs::Metadata) -> Result<(), PayloadError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Err(PayloadError::InvalidSource);
        }
    }
    if before.file_type() != after.file_type()
        || before.len() != after.len()
        || before.modified()? != after.modified()?
        || before.permissions() != after.permissions()
    {
        return Err(PayloadError::InvalidSource);
    }
    Ok(())
}
