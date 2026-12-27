use crate::environment::native::atomic_file::NativeAtomicDocumentIo;
use crate::environment::types::ResourceLocator;
use crate::environment::wsl::operations::atomic_file::WslAtomicDocumentIo;
use crate::environment::wsl::{WslSession, WslWorkspace};
use crate::error::AppError;
use crate::storage::atomic_document::{
    AtomicDocumentIo, DocumentSnapshot, DocumentWriteFailure, IoFuture,
};
use std::sync::Arc;

/// 安装记录在读取、合并完成后，再复核实际替换路径。
pub struct NativeLockDocumentIo(Arc<environment_engine::lock::Writer>);

fn require_native_lock_target(locator: &ResourceLocator) -> Result<(), DocumentWriteFailure> {
    if locator.environment != crate::environment::types::EnvironmentRef::Native {
        return Err(DocumentWriteFailure::not_published(
            AppError::StorageUnsupported {
                path: locator.native_path.clone(),
            },
        ));
    }
    environment_engine::atomic_document::ensure_writable_regular_target(std::path::Path::new(
        &locator.native_path,
    ))
    .map_err(|error| {
        let capability = match error.kind() {
            std::io::ErrorKind::PermissionDenied => "documentNotWritable",
            std::io::ErrorKind::InvalidInput => "documentNotRegular",
            _ => return DocumentWriteFailure::not_published(AppError::from(error)),
        };
        DocumentWriteFailure::not_published(AppError::CapabilityUnavailable {
            capability: capability.into(),
            path: Some(locator.native_path.clone()),
        })
    })
}

impl NativeLockDocumentIo {
    pub(crate) async fn acquire(target: &ResourceLocator) -> Result<Self, DocumentWriteFailure> {
        require_native_lock_target(target)?;
        let path = std::path::PathBuf::from(&target.native_path);
        let writer =
            tokio::task::spawn_blocking(move || environment_engine::lock::Writer::acquire(&path))
                .await
                .map_err(|error| std::io::Error::other(error.to_string()))
                .and_then(|result| result)
                .map_err(|error| DocumentWriteFailure::not_published(error.into()))?;
        Ok(Self(Arc::new(writer)))
    }
}

impl AtomicDocumentIo for NativeLockDocumentIo {
    fn observe<'a>(
        &'a self,
        target: &'a ResourceLocator,
        max_bytes: u64,
    ) -> IoFuture<'a, Result<DocumentSnapshot, AppError>> {
        NativeAtomicDocumentIo.observe(target, max_bytes)
    }

    fn replace<'a>(
        &'a self,
        target: &'a ResourceLocator,
        expected: DocumentSnapshot,
        bytes: Vec<u8>,
    ) -> IoFuture<'a, Result<DocumentSnapshot, DocumentWriteFailure>> {
        Box::pin(async move {
            require_native_lock_target(target)?;
            if expected.generation.is_some() {
                return Err(DocumentWriteFailure::not_published(
                    AppError::StaleEnvironment,
                ));
            }
            // 发布时可能等待 CLI 释放回收标记。写入权随实际 I/O 任务一起保留。
            let writer = Arc::clone(&self.0);
            let path = std::path::PathBuf::from(&target.native_path);
            tokio::task::spawn_blocking(move || {
                writer
                    .replace_if_unchanged(&path, expected.bytes.as_deref(), &bytes)
                    .map_err(DocumentWriteFailure::from_engine)?;
                Ok(DocumentSnapshot {
                    bytes: Some(bytes),
                    generation: None,
                })
            })
            .await
            .map_err(|error| {
                DocumentWriteFailure::unknown(AppError::ExecutionFailed {
                    message: error.to_string(),
                })
            })?
        })
    }

    fn remove<'a>(
        &'a self,
        target: &'a ResourceLocator,
        expected: DocumentSnapshot,
    ) -> IoFuture<'a, Result<(), DocumentWriteFailure>> {
        Box::pin(async move {
            require_native_lock_target(target)?;
            NativeAtomicDocumentIo.remove(target, expected).await
        })
    }
}

pub enum EnvironmentLockIo {
    Native,
    ActiveWsl {
        session: Box<WslSession>,
        workspace: WslWorkspace,
    },
}

impl EnvironmentLockIo {
    pub async fn read_optional(
        &self,
        locator: &ResourceLocator,
    ) -> Result<Option<Vec<u8>>, AppError> {
        Ok(self.observe(locator).await?.bytes)
    }

    pub async fn observe(&self, locator: &ResourceLocator) -> Result<DocumentSnapshot, AppError> {
        match self {
            Self::Native => {
                NativeAtomicDocumentIo
                    .observe(locator, u64::from(environment_protocol::MAX_DOCUMENT_BYTES))
                    .await
            }
            Self::ActiveWsl { session, workspace } => {
                require_active_wsl_target(session, locator)?;
                WslAtomicDocumentIo::from_active_session((**session).clone(), workspace.clone())
                    .observe(locator, u64::from(environment_protocol::MAX_DOCUMENT_BYTES))
                    .await
            }
        }
    }

    pub(crate) async fn writer(
        &self,
        locator: &ResourceLocator,
    ) -> Result<Box<dyn AtomicDocumentIo>, DocumentWriteFailure> {
        match self {
            Self::Native => Ok(Box::new(NativeLockDocumentIo::acquire(locator).await?)),
            Self::ActiveWsl { session, workspace } => {
                require_active_wsl_target(session, locator)
                    .map_err(DocumentWriteFailure::not_published)?;
                Ok(Box::new(WslAtomicDocumentIo::from_active_session(
                    (**session).clone(),
                    workspace.clone(),
                )))
            }
        }
    }

    #[cfg(test)]
    pub async fn read(&self, locator: &ResourceLocator) -> Result<Vec<u8>, AppError> {
        self.read_optional(locator)
            .await?
            .ok_or_else(|| AppError::PathNotFound {
                path: locator.native_path.clone(),
            })
    }

    #[cfg(test)]
    pub async fn write_atomic(
        &self,
        locator: &ResourceLocator,
        bytes: Vec<u8>,
    ) -> Result<(), AppError> {
        let snapshot = self.observe(locator).await?;
        self.writer(locator)
            .await
            .map_err(DocumentWriteFailure::into_error)?
            .replace(locator, snapshot, bytes)
            .await
            .map(|_| ())
            .map_err(DocumentWriteFailure::into_error)
    }
}

fn require_active_wsl_target(
    session: &WslSession,
    locator: &ResourceLocator,
) -> Result<(), AppError> {
    match &locator.environment {
        crate::environment::types::EnvironmentRef::Wsl { distro_name }
            if distro_name.eq_ignore_ascii_case(&session.distro_name)
                && locator.native_path.starts_with('/') =>
        {
            Ok(())
        }
        _ => Err(AppError::StorageUnsupported {
            path: locator.native_path.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::EnvironmentLockIo;
    use crate::environment::types::{EnvironmentRef, ResourceLocator};

    #[tokio::test]
    async fn native_lock_io_rejects_publication_after_writer_takeover() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("skills-lock.json");
        let mutex = temp.path().join("skills-lock.json.lock");
        std::fs::write(&path, b"before").unwrap();
        let target = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string_lossy().into_owned(),
        };
        let writer = EnvironmentLockIo::Native.writer(&target).await.unwrap();
        let snapshot = EnvironmentLockIo::Native.observe(&target).await.unwrap();
        // 模拟读取后发生的回收，原文档还未改变。
        std::fs::OpenOptions::new()
            .write(true)
            .open(&mutex)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        let successor = environment_engine::lock::Writer::acquire(&path).unwrap();
        let failure = writer
            .replace(&target, snapshot, b"after".to_vec())
            .await
            .unwrap_err();
        assert_eq!(
            failure.publication,
            environment_engine::atomic_document::PublicationState::NotPublished
        );
        drop(writer);
        assert_eq!(std::fs::read(path).unwrap(), b"before");
        successor.check_owner().unwrap();
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn waiting_for_cli_recovery_does_not_block_other_tasks() {
        let temp = tempdir().unwrap();
        let target = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: temp
                .path()
                .join("skills-lock.json")
                .to_string_lossy()
                .into_owned(),
        };
        let writer = EnvironmentLockIo::Native.writer(&target).await.unwrap();
        let observed = EnvironmentLockIo::Native.observe(&target).await.unwrap();
        let recovery = temp.path().join("skills-lock.json.lock.recover");
        std::fs::write(&recovery, b"previous").unwrap();
        let publish = writer.replace(&target, observed, b"next".to_vec());
        let release = async {
            tokio::task::yield_now().await;
            std::fs::remove_file(recovery).unwrap();
        };
        let (result, ()) = tokio::join!(biased; publish,release);
        result.unwrap();
    }

    #[tokio::test]
    async fn native_lock_io_preserves_a_read_only_file() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("lock.json");
        std::fs::write(&path, b"old").unwrap();
        let writable = std::fs::metadata(&path).unwrap().permissions();
        let mut readonly = writable.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&path, readonly).unwrap();
        let locator = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string_lossy().into_owned(),
        };
        let result = EnvironmentLockIo::Native
            .write_atomic(&locator, b"new".to_vec())
            .await;
        std::fs::set_permissions(&path, writable).unwrap();
        assert!(
            matches!(result, Err(crate::error::AppError::CapabilityUnavailable { capability, path })
            if capability == "documentNotWritable" && path.as_deref() == Some(locator.native_path.as_str()))
        );
        assert_eq!(std::fs::read(path).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn native_lock_io_preserves_a_file_held_by_another_process() {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = tempdir().unwrap();
        let path = temp.path().join("lock.json");
        std::fs::write(&path, b"old").unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let locator = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string_lossy().into_owned(),
        };
        assert!(EnvironmentLockIo::Native
            .write_atomic(&locator, b"new".to_vec())
            .await
            .is_err());
        drop(held);
        assert_eq!(std::fs::read(path).unwrap(), b"old");
    }

    #[tokio::test]
    #[cfg_attr(windows, ignore = "requires Windows file-symlink privilege")]
    async fn native_lock_io_preserves_links_and_their_targets() {
        for dangling in [false, true] {
            let temp = tempdir().unwrap();
            let external = temp.path().join("external.json");
            if !dangling {
                std::fs::write(&external, b"old").unwrap();
            }
            let path = temp.path().join("lock.json");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&external, &path).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::symlink_file(&external, &path).unwrap();
            let locator = ResourceLocator {
                environment: EnvironmentRef::Native,
                native_path: path.to_string_lossy().into_owned(),
            };
            assert!(
                matches!(EnvironmentLockIo::Native.write_atomic(&locator, b"new".to_vec()).await,
                Err(crate::error::AppError::CapabilityUnavailable { capability, path })
                if capability == "documentNotRegular" && path.as_deref() == Some(locator.native_path.as_str()))
            );
            assert_eq!(std::fs::read_link(&path).unwrap(), external);
            if dangling {
                assert!(!external.exists());
            } else {
                assert_eq!(std::fs::read(&external).unwrap(), b"old");
            }
        }
    }

    #[tokio::test]
    async fn native_lock_io_round_trips_bytes_atomically() {
        let temp = tempdir().expect("tempdir");
        let locator = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: temp
                .path()
                .join("state/lock.json")
                .to_string_lossy()
                .to_string(),
        };
        let io = EnvironmentLockIo::Native;

        io.write_atomic(&locator, br#"{"skills":{}}\n"#.to_vec())
            .await
            .expect("write lock");

        assert_eq!(
            io.read(&locator).await.expect("read lock"),
            br#"{"skills":{}}\n"#
        );
    }

    #[tokio::test]
    async fn native_optional_read_distinguishes_missing_lock_from_empty_bytes() {
        let temp = tempdir().expect("tempdir");
        let locator = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: temp
                .path()
                .join("state/lock.json")
                .to_string_lossy()
                .to_string(),
        };
        let io = EnvironmentLockIo::Native;

        assert_eq!(
            io.read_optional(&locator).await.expect("missing lock"),
            None
        );

        io.write_atomic(&locator, Vec::new())
            .await
            .expect("write empty lock");
        assert_eq!(
            io.read_optional(&locator).await.expect("empty lock"),
            Some(Vec::new())
        );
    }

    #[tokio::test]
    async fn native_lock_io_does_not_leave_a_previous_version_sidecar() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("state/lock.json");
        let locator = ResourceLocator {
            environment: EnvironmentRef::Native,
            native_path: path.to_string_lossy().into_owned(),
        };
        let io = EnvironmentLockIo::Native;

        io.write_atomic(&locator, b"first".to_vec()).await.unwrap();
        io.write_atomic(&locator, b"second".to_vec()).await.unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert!(!path.with_file_name("lock.json.bak").exists());
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }
}
