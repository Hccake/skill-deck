//! 与 skills CLI 共用文件互斥协议。只在安装记录的最终读、合并和发布期间持有。
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const STALE: Duration = Duration::from_secs(5);
const RECOVERY_WAIT: Duration = Duration::from_secs(2);
const WAIT: Duration = Duration::from_secs(10);

pub struct Writer {
    path: PathBuf,
    token: String,
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn stale(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.permissions().readonly() => {
            Ok(meta.modified()?.elapsed().is_ok_and(|age| age > STALE))
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid skills mutex",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn claim(mut file: File, path: &Path) -> io::Result<String> {
    let token = format!("{}:{:?}", std::process::id(), SystemTime::now());
    if let Err(error) = file.write_all(token.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(token)
}

fn owns(path: &Path, token: &str, require_fresh: bool) -> io::Result<bool> {
    let expired = stale(path)?;
    Ok((!require_fresh || !expired)
        && crate::atomic_document::read_optional_bounded(path, token.len())?.as_deref()
            == Some(token.as_bytes()))
}

fn release(path: &Path, token: &str) {
    if owns(path, token, false).unwrap_or(false) {
        let _ = fs::remove_file(path);
    }
}

// CLI 回收过期锁和释放持有权时都先独占 .recover。
struct Recovery {
    path: PathBuf,
    token: String,
}

impl Recovery {
    // 前任可能刚刚释放主锁，仍在收尾。与 CLI 一样，只对短暂占用等待。
    fn acquire(mutex: &Path) -> io::Result<Self> {
        let deadline = Instant::now() + RECOVERY_WAIT;
        loop {
            match Self::try_acquire(mutex) {
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(
                        Duration::from_millis(10)
                            .min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                result => return result,
            }
        }
    }

    fn try_acquire(mutex: &Path) -> io::Result<Self> {
        let path = sidecar(mutex, ".recover");
        let file = match File::create_new(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && stale(&path)? => {
                fs::remove_file(&path)?;
                File::create_new(&path)?
            }
            Err(error) => return Err(error),
        };
        let token = claim(file, &path)?;
        Ok(Self { path, token })
    }
}

impl Drop for Recovery {
    fn drop(&mut self) {
        release(&self.path, &self.token);
    }
}

impl Writer {
    pub fn acquire(document: &Path) -> io::Result<Self> {
        if let Some(parent) = document.parent() {
            fs::create_dir_all(parent)?;
        }
        let path = sidecar(document, ".lock");
        let started = Instant::now();
        loop {
            match File::create_new(&path) {
                Ok(file) => {
                    let token = claim(file, &path)?;
                    return Ok(Self { path, token });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            if started.elapsed() >= WAIT {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "skills lock is busy",
                ));
            }
            if stale(&path)? {
                if let Ok(_recovery) = Recovery::try_acquire(&path) {
                    if stale(&path)? {
                        fs::remove_file(&path)?;
                        continue;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 回收方也要独占 .recover。持有它复核令牌并完成改名，避免慢写入覆盖继任者。
    pub fn replace_if_unchanged(
        &self,
        document: &Path,
        expected: Option<&[u8]>,
        bytes: &[u8],
    ) -> Result<(), crate::atomic_document::AtomicWriteError> {
        use crate::atomic_document::{replace_with_hook, Expectation, WritePhase};
        replace_with_hook(document, Expectation::Snapshot(expected), bytes, |phase| {
            if phase != WritePhase::BeforePublish {
                return Ok(None);
            }
            let mutex = sidecar(document, ".lock");
            let guard = Recovery::acquire(&mutex)?;
            self.check_owner_for(&mutex)?;
            crate::atomic_document::ensure_writable_regular_target(document)?;
            Ok(Some(guard))
        })
    }

    // 超时后停止发布。释放时仍须核对令牌，避免删除继任者的锁。
    pub fn check_owner(&self) -> io::Result<()> {
        self.check_owner_for(&self.path)
    }

    fn check_owner_for(&self, path: &Path) -> io::Result<()> {
        if owns(path, &self.token, true)? {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "skills mutex ownership changed",
        ))
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Ok(_recovery) = Recovery::acquire(&self.path) {
            release(&self.path, &self.token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_the_recovery_marker_keeps_the_successors_guard() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("skills-lock.json.lock");
        let guard = Recovery::acquire(&path).unwrap();
        let marker = sidecar(&path, ".recover");
        fs::remove_file(&marker).unwrap();
        File::create_new(&marker).unwrap();
        drop(guard);
        assert!(marker.exists());
    }
}
