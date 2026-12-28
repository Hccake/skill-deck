use crate::core::mutation::CancellationSignal;
use crate::environment::content_manifest::{
    ContentManifest, ContentManifestRecord, ContentManifestTarget,
};
use crate::environment::runtime::ExecutionBackend;
use crate::environment::types::{normalized_wsl_distro_name, EnvironmentRef};
use crate::environment::wsl::WslWorkspace;
use crate::error::AppError;

const MANIFEST_DEADLINE_MILLIS: u64 = 60_000;

pub async fn inspect(
    workspace: &WslWorkspace,
    target: &ContentManifestTarget,
    cancellation: Option<CancellationSignal>,
) -> Result<ContentManifest, AppError> {
    let expected_environment = EnvironmentRef::Wsl {
        distro_name: workspace.distro_name().to_string(),
    };
    if target.location.environment != expected_environment
        || !matches!(
            &target.key.backend,
            ExecutionBackend::WslPosix { distro_name }
                if distro_name == &normalized_wsl_distro_name(workspace.distro_name())
        )
        || !target.location.native_path.starts_with('/')
    {
        return Err(AppError::StorageUnsupported {
            path: target.location.native_path.clone(),
        });
    }
    inspect_path(workspace, &target.location.native_path, cancellation).await
}

pub(crate) async fn inspect_path(
    workspace: &WslWorkspace,
    path: &str,
    cancellation: Option<CancellationSignal>,
) -> Result<ContentManifest, AppError> {
    let response = raw_manifest(workspace, path, cancellation).await?;
    let records =
        response
            .records
            .into_iter()
            .map(|record| {
                let path = String::from_utf8(record.relative_path).map_err(|_| protocol_error())?;
                match record.kind {
                    environment_protocol::ManifestRecordKind::Directory
                        if record.digest.is_none()
                            && !record.executable
                            && record.symlink_target.is_none() =>
                    {
                        ContentManifestRecord::directory(path)
                    }
                    environment_protocol::ManifestRecordKind::File
                        if record.digest.is_some() && record.symlink_target.is_none() =>
                    {
                        ContentManifestRecord::file(
                            path,
                            record.digest.expect("checked file digest"),
                            record.executable,
                        )
                    }
                    environment_protocol::ManifestRecordKind::Symlink
                        if record.digest.is_none() && !record.executable =>
                    {
                        let target = record.symlink_target.ok_or_else(protocol_error).and_then(
                            |target| String::from_utf8(target).map_err(|_| protocol_error()),
                        )?;
                        ContentManifestRecord::symlink(path, target)
                    }
                    _ => return Err(protocol_error()),
                }
                .map_err(|_| protocol_error())
            })
            .collect::<Result<Vec<_>, _>>()?;
    ContentManifest::from_records(records)
}

async fn raw_manifest(
    workspace: &WslWorkspace,
    path: &str,
    cancellation: Option<CancellationSignal>,
) -> Result<environment_protocol::ManifestResponse, AppError> {
    #[cfg(target_os = "linux")]
    let _ = workspace;
    if !path.starts_with('/') {
        return Err(AppError::StorageUnsupported {
            path: path.to_string(),
        });
    }
    #[cfg(target_os = "linux")]
    let response = linux_manifest_response(path, cancellation.as_ref())?;
    #[cfg(not(target_os = "linux"))]
    let response: environment_protocol::ManifestResponse = {
        let message = environment_protocol::Message::BuildManifest {
            request: environment_protocol::ManifestRequest {
                root: path.to_string(),
                deadline_millis: MANIFEST_DEADLINE_MILLIS,
            },
        };
        match cancellation {
            Some(cancellation) => {
                workspace
                    .request_worker_payload_with_cancellation(message, cancellation)
                    .await?
            }
            None => workspace.request_worker_payload(message).await?,
        }
    };
    Ok(response)
}

/// 供旧成员的添加预览核对原始 POSIX 名称和文件长度。写入时 Worker 会独立核对同一旧摘要。
pub(crate) async fn verify_legacy_member(
    workspace: &WslWorkspace,
    target: &crate::environment::planning::ResolvedTargetFact,
    manifest: &crate::environment::content_manifest::ContentManifestHash,
    recorded: &str,
) -> Result<(), AppError> {
    use super::entry::{inspect_entries, PosixEntryKind};
    use environment_engine::payload::{compute_payload_root_hash, PayloadEntry, PayloadEntryKind};
    use environment_protocol::ManifestRecordKind;

    let root = &target.destination.native_path;
    let raw = raw_manifest(workspace, root, None).await?;
    let mut entries = Vec::with_capacity(raw.records.len());
    for record in raw.records {
        let kind = match record.kind {
            ManifestRecordKind::Directory if record.digest.is_none() && !record.executable => {
                PayloadEntryKind::Directory
            }
            ManifestRecordKind::File if record.digest.is_some() => PayloadEntryKind::File,
            _ => return Err(AppError::StaleTarget),
        };
        if record.symlink_target.is_some() {
            return Err(AppError::StaleTarget);
        }
        entries.push(PayloadEntry {
            relative_path: String::from_utf8(record.relative_path).map_err(|_| protocol_error())?,
            kind,
            size: 0,
            executable: record.executable,
            blob_id: record.digest.clone(),
            content_hash: record.digest,
        });
    }
    if ContentManifest::from_payload(&entries, &target.key.backend)?.hash() != manifest {
        return Err(AppError::StaleTarget);
    }
    let mut paths = vec![root.clone()];
    paths.extend(
        entries
            .iter()
            .map(|entry| format!("{root}/{}", entry.relative_path)),
    );
    let facts = inspect_entries(workspace, &paths, None).await?;
    if facts[0].fingerprint != target.fingerprint || facts[0].kind != PosixEntryKind::Directory {
        return Err(AppError::StaleTarget);
    }
    for (entry, fact) in entries.iter_mut().zip(&facts[1..]) {
        match (entry.kind, fact.kind) {
            (PayloadEntryKind::Directory, PosixEntryKind::Directory) => {}
            (PayloadEntryKind::File, PosixEntryKind::File) => {
                entry.size = fact.size.ok_or_else(protocol_error)?
            }
            _ => return Err(AppError::StaleTarget),
        }
    }
    entries.sort_unstable_by(|a, b| a.relative_path.cmp(&b.relative_path));
    if compute_payload_root_hash(&entries) != recorded {
        return Err(AppError::StaleTarget);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn linux_manifest_response(
    path: &str,
    cancellation: Option<&CancellationSignal>,
) -> Result<environment_protocol::ManifestResponse, AppError> {
    use std::os::unix::ffi::OsStrExt;

    let response = environment_engine::manifest::build_manifest_with_cancel(
        &environment_engine::manifest::ManifestRequest { root: path.into() },
        || cancellation.is_some_and(CancellationSignal::is_cancelled),
    )
    .map_err(|error| AppError::ExecutionFailed {
        message: format!("Linux content manifest failed: {error}"),
    })?;
    Ok(environment_protocol::ManifestResponse {
        records: response
            .records
            .into_iter()
            .map(|record| environment_protocol::ManifestRecord {
                relative_path: record.relative_path.as_os_str().as_bytes().to_vec(),
                kind: match record.kind {
                    environment_engine::manifest::ManifestKind::Directory => {
                        environment_protocol::ManifestRecordKind::Directory
                    }
                    environment_engine::manifest::ManifestKind::File => {
                        environment_protocol::ManifestRecordKind::File
                    }
                    environment_engine::manifest::ManifestKind::Symlink => {
                        environment_protocol::ManifestRecordKind::Symlink
                    }
                },
                digest: record.digest,
                executable: record.executable,
                symlink_target: record
                    .symlink_target
                    .map(|target| target.as_os_str().as_bytes().to_vec()),
            })
            .collect(),
    })
}

fn protocol_error() -> AppError {
    AppError::ConfigurationCorrupted {
        message: "invalid WSL Worker content manifest response".to_string(),
    }
}
