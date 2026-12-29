//! Git 克隆模块
//!
//! 功能：
//! - 克隆仓库到临时目录
//! - 支持分支/tag 指定
//! - 错误分类（认证、超时、权限、网络等）
//! - 支持进度事件发送到前端
//!
//! 与 CLI git.ts 行为一致

use crate::background_process::{
    attach_std_process_tree, configure_std_process_group, resume_std_process, std_command,
    terminate_std_process_tree,
};
use crate::core::mutation::CancellationSignal;
use crate::core::skill_paths::normalize_skill_folder_path;
use crate::error::{AppError, SkillBlockReason};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Git 克隆默认超时时间（秒）
pub const DEFAULT_CLONE_TIMEOUT_SECS: u64 = 120;
/// 允许的最小自定义超时时间（秒）
pub const MIN_CLONE_TIMEOUT_SECS: u64 = 30;
/// 允许的最大自定义超时时间（秒）
pub const MAX_CLONE_TIMEOUT_SECS: u64 = 3600;
const MAX_GIT_OUTPUT_CAPTURE_BYTES: usize = 256 * 1024;
const GIT_OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// 克隆进度阶段
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClonePhase {
    /// 正在连接
    Connecting,
    /// 正在克隆
    Cloning,
    /// 克隆完成
    Done,
    /// 发生错误
    Error,
}

/// 克隆进度事件
#[derive(Debug, Clone, serde::Serialize)]
pub struct CloneProgress {
    /// 当前阶段
    pub phase: ClonePhase,
    /// 已用时间（秒）
    pub elapsed_secs: u64,
    /// 超时时间（秒）
    pub timeout_secs: u64,
    /// 可选的消息
    pub message: Option<String>,
}

/// 克隆结果，包含临时目录和仓库路径
pub struct CloneResult {
    pub incomplete_submodules: environment_engine::git_source::IncompleteSubmodules,
    /// RAII guard：drop 时自动清理临时目录。前缀下划线表示外部不应直接访问，
    /// 仅用于延长生命周期至 `repo_path` 使用结束。
    pub _temp_dir: TempDir,
    /// 仓库路径
    pub repo_path: PathBuf,
    /// clone 完成时捕获的 HEAD revision。transport 将其传递给后续 source workflow，
    /// 避免 consumer 再次依赖系统 Git 读取同一份 metadata。
    pub ref_revision: Option<String>,
    pub resolved_ref: Option<String>,
}

pub(crate) fn clone_repo_with_progress_options<F>(
    url: &str,
    git_ref: Option<&str>,
    on_progress: F,
    cancellation: CancellationSignal,
    proxy: Option<&str>,
    timeout: Duration,
    display_timeout_secs: u64,
) -> Result<CloneResult, AppError>
where
    F: Fn(CloneProgress),
{
    validate_git_source_args(url, git_ref)?;
    let started_at = Instant::now();
    on_progress(CloneProgress {
        phase: ClonePhase::Connecting,
        elapsed_secs: 0,
        timeout_secs: display_timeout_secs,
        message: None,
    });
    let result = acquire_repository(
        url,
        git_ref,
        &on_progress,
        &cancellation,
        proxy,
        timeout.saturating_sub(started_at.elapsed()),
        display_timeout_secs,
    )
    .and_then(|mut cloned| {
        let mut command = source_git_command(proxy);
        command
            .arg("-C")
            .arg(&cloned.repo_path)
            .args(["submodule", "status", "--recursive"]);
        let output = execute_with_timeout_and_progress(
            &mut command,
            timeout.saturating_sub(started_at.elapsed()),
            &on_progress,
            &cancellation,
        )?;
        if !output.success {
            return Err(classify_git_command_error(
                &output,
                url,
                "inspect submodules",
            ));
        }
        cloned.incomplete_submodules =
            environment_engine::git_source::IncompleteSubmodules::inspect(
                &cloned.repo_path,
                &output.stdout,
            )
            .filter(|_| !output.stdout_truncated)
            .ok_or_else(|| SkillBlockReason::IncompleteSubmodules.error())?;
        Ok(cloned)
    })
    .map_err(|error| match error {
        AppError::GitTimeout { .. } => AppError::GitTimeout {
            timeout_secs: display_timeout_secs.try_into().unwrap_or(u32::MAX),
        },
        error => error,
    });
    on_progress(match &result {
        Ok(_) => CloneProgress {
            phase: ClonePhase::Done,
            elapsed_secs: started_at.elapsed().as_secs(),
            timeout_secs: display_timeout_secs,
            message: None,
        },
        Err(error) => build_error_progress(started_at, display_timeout_secs, error),
    });
    result
}

/// 取得仓库和实际引用；公开获取入口随后检查内容完整性并发布终态进度。
fn acquire_repository<F: Fn(CloneProgress)>(
    url: &str,
    git_ref: Option<&str>,
    on_progress: &F,
    cancellation: &CancellationSignal,
    proxy: Option<&str>,
    timeout: Duration,
    display_timeout_secs: u64,
) -> Result<CloneResult, AppError> {
    let started_at = std::time::Instant::now();
    if let Some(commit) = git_ref.and_then(environment_engine::git_ref::pinned_commit) {
        return fetch_commit(
            url,
            commit,
            on_progress,
            cancellation,
            proxy,
            timeout,
            display_timeout_secs,
        );
    }

    // 创建临时目录
    let temp_dir = TempDir::new().map_err(|e| AppError::GitCloneFailed {
        message: format!("Failed to create temp dir: {}", e),
    })?;

    let repo_path = temp_dir.path().to_path_buf();

    // 构建 git clone 命令，添加 --progress 以便 git 输出进度
    let mut cmd = source_git_command(proxy);
    cmd.arg("clone").arg("--depth").arg("1").arg("--progress");

    // 如果指定了分支/tag
    if let Some(branch) = git_ref {
        cmd.arg("--branch")
            .arg(environment_engine::git_ref::clone_branch(branch));
    }

    cmd.arg("--").arg(url).arg(&repo_path);

    // 执行克隆
    let result = execute_with_timeout_and_progress(&mut cmd, timeout, on_progress, cancellation);

    match result {
        Ok(output) => {
            if output.success {
                if let Some(reference) = git_ref.filter(|reference| reference.starts_with("refs/"))
                {
                    for arguments in [
                        vec!["fetch", "--depth", "1", "origin", reference],
                        vec!["checkout", "--detach", "FETCH_HEAD"],
                    ] {
                        let mut command = source_git_command(proxy);
                        command.arg("-C").arg(&repo_path).args(arguments);
                        let remaining = timeout.saturating_sub(started_at.elapsed());
                        if remaining.is_zero() {
                            return Err(AppError::GitTimeout {
                                timeout_secs: display_timeout_secs.try_into().unwrap_or(u32::MAX),
                            });
                        }
                        let output = execute_with_timeout_and_progress(
                            &mut command,
                            remaining,
                            on_progress,
                            cancellation,
                        )?;
                        if !output.success {
                            return Err(classify_git_command_error(&output, url, "checkout ref"));
                        }
                    }
                }
                let ref_revision = local_git_revision(
                    &repo_path,
                    "HEAD",
                    timeout.saturating_sub(started_at.elapsed()),
                    cancellation,
                )?;
                let resolved_ref = if let Some(reference) =
                    git_ref.filter(|reference| reference.starts_with("refs/"))
                {
                    Some(reference.to_string())
                } else if let Some(reference) = git_ref {
                    let mut command = isolated_git_command();
                    command
                        .arg("-C")
                        .arg(&repo_path)
                        .args(["symbolic-ref", "--quiet", "HEAD"]);
                    let remaining = timeout.saturating_sub(started_at.elapsed());
                    let output = execute_with_timeout_and_progress(
                        &mut command,
                        remaining,
                        on_progress,
                        cancellation,
                    )?;
                    if output.success {
                        Some(output.stdout.trim().to_string())
                    } else if output.status_code == Some(1) {
                        Some(format!(
                            "refs/tags/{}",
                            environment_engine::git_ref::clone_branch(reference)
                        ))
                    } else {
                        return Err(classify_git_command_error(&output, url, "resolve ref"));
                    }
                } else {
                    None
                };
                Ok(CloneResult {
                    incomplete_submodules: Default::default(),
                    _temp_dir: temp_dir,
                    repo_path,
                    ref_revision,
                    resolved_ref,
                })
            } else {
                // 分类错误
                let error = classify_git_command_error(&output, url, "clone");
                if matches!(error, AppError::GitRefNotFound { .. }) {
                    if let Some(commit) =
                        git_ref.filter(|value| environment_engine::git_ref::is_full_commit(value))
                    {
                        return fetch_commit(
                            url,
                            commit,
                            on_progress,
                            cancellation,
                            proxy,
                            timeout.saturating_sub(started_at.elapsed()),
                            display_timeout_secs,
                        );
                    }
                }
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

fn validate_git_source_args(url: &str, reference: Option<&str>) -> Result<(), AppError> {
    use environment_engine::git_source::{validate_git_source, GitSourceInputError};
    validate_git_source(url, reference).map_err(|error| AppError::CapabilityUnavailable {
        capability: match error {
            GitSourceInputError::Url => "gitSourceUrlInvalid",
            GitSourceInputError::Reference => "gitSourceRefInvalid",
        }
        .into(),
        path: None,
    })
}

fn fetch_commit<F: Fn(CloneProgress)>(
    url: &str,
    commit: &str,
    progress: &F,
    cancellation: &CancellationSignal,
    proxy: Option<&str>,
    timeout: Duration,
    display_timeout_secs: u64,
) -> Result<CloneResult, AppError> {
    let started = Instant::now();
    let temp = TempDir::new()?;
    let commit = commit.to_ascii_lowercase();
    for arguments in [
        vec!["init", "--quiet"],
        vec!["remote", "add", "--", "origin", url],
        vec!["fetch", "--depth", "1", "--progress", "origin", &commit],
        vec!["checkout", "--detach", "FETCH_HEAD"],
    ] {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(AppError::GitTimeout {
                timeout_secs: display_timeout_secs.try_into().unwrap_or(u32::MAX),
            });
        }
        let mut command = source_git_command(proxy);
        command.arg("-C").arg(temp.path()).args(arguments);
        let output =
            execute_with_timeout_and_progress(&mut command, remaining, progress, cancellation)?;
        if !output.success {
            return Err(classify_git_command_error(&output, url, "fetch commit"));
        }
    }
    let mut command = isolated_git_command();
    command
        .arg("-C")
        .arg(temp.path())
        .args(["rev-parse", "--verify", "HEAD^{commit}"]);
    let output = execute_with_timeout_and_progress(
        &mut command,
        timeout.saturating_sub(started.elapsed()),
        progress,
        cancellation,
    )?;
    if !output.success || output.stdout.trim() != commit {
        return Err(AppError::GitCloneFailed {
            message: "The fetched object does not match the requested commit".into(),
        });
    }
    Ok(CloneResult {
        repo_path: temp.path().to_path_buf(),
        incomplete_submodules: Default::default(),
        _temp_dir: temp,
        ref_revision: Some(commit.clone()),
        resolved_ref: Some(format!("commit:{commit}")),
    })
}

fn build_error_progress(
    started_at: std::time::Instant,
    timeout_secs: u64,
    err: &AppError,
) -> CloneProgress {
    CloneProgress {
        phase: ClonePhase::Error,
        elapsed_secs: started_at.elapsed().as_secs(),
        timeout_secs,
        message: Some(err.to_string()),
    }
}

pub(crate) fn normalize_clone_timeout_secs(value: u64) -> u64 {
    if value == 0 {
        DEFAULT_CLONE_TIMEOUT_SECS
    } else {
        value.clamp(MIN_CLONE_TIMEOUT_SECS, MAX_CLONE_TIMEOUT_SECS)
    }
}

fn clone_env_pairs() -> [(&'static str, &'static str); 4] {
    [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_LFS_SKIP_SMUDGE", "1"),
        ("LC_ALL", "C"),
        ("GIT_ALLOW_PROTOCOL", "https:http:ssh:git:file"),
    ]
}

fn apply_clone_env(cmd: &mut Command) {
    for (key, value) in clone_env_pairs() {
        cmd.env(key, value);
    }
}

fn isolated_git_command() -> Command {
    let mut command = std_command("git");
    for variable in environment_engine::git_ref::REPOSITORY_ENV {
        command.env_remove(variable);
    }
    command
}

fn source_git_command(proxy: Option<&str>) -> Command {
    let mut command = isolated_git_command();
    command.args(["-c", "core.longpaths=true"]);
    apply_proxy_override(&mut command, proxy);
    apply_clone_env(&mut command);
    command
}

fn apply_proxy_override(cmd: &mut Command, proxy: Option<&str>) {
    if let Some(proxy) = proxy {
        cmd.arg("-c").arg(format!("http.proxy={proxy}"));
    }
}

/// 命令执行结果
struct CommandOutput {
    success: bool,
    status_code: Option<i32>,
    stdout: String,
    stdout_truncated: bool,
    stderr: String,
}

struct RetainedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

fn spawn_output_reader<R>(mut reader: R) -> Receiver<std::io::Result<RetainedOutput>>
where
    R: std::io::Read + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut retained = Vec::with_capacity(MAX_GIT_OUTPUT_CAPTURE_BYTES);
        let mut truncated = false;
        let mut chunk = [0u8; 8 * 1024];
        let result = loop {
            let read = reader.read(&mut chunk)?;
            if read == 0 {
                break Ok(RetainedOutput {
                    bytes: retained,
                    truncated,
                });
            }
            retain_output_tail(&mut retained, &chunk[..read], &mut truncated);
        };
        let _ = sender.send(result);
        Ok::<(), std::io::Error>(())
    });
    receiver
}

fn retain_output_tail(retained: &mut Vec<u8>, chunk: &[u8], truncated: &mut bool) {
    if chunk.len() >= MAX_GIT_OUTPUT_CAPTURE_BYTES {
        *truncated = true;
        retained.clear();
        retained.extend_from_slice(&chunk[chunk.len() - MAX_GIT_OUTPUT_CAPTURE_BYTES..]);
        return;
    }

    let overflow = retained
        .len()
        .saturating_add(chunk.len())
        .saturating_sub(MAX_GIT_OUTPUT_CAPTURE_BYTES);
    if overflow > 0 {
        *truncated = true;
        retained.drain(..overflow);
    }
    retained.extend_from_slice(chunk);
}

fn receive_output_reader(
    reader: Receiver<std::io::Result<RetainedOutput>>,
    deadline: std::time::Instant,
    stream: &str,
    cancellation: &CancellationSignal,
) -> Result<(String, bool), AppError> {
    let retained = loop {
        if cancellation.is_cancelled() {
            return Err(AppError::MutationCancelled);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(AppError::GitCloneFailed {
                message: format!("Git {stream} remained open after the Git process exited"),
            });
        }
        match reader.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(result) => break result,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(AppError::GitCloneFailed {
                    message: format!("Git {stream} reader stopped unexpectedly"),
                });
            }
        }
    }
    .map_err(|error| AppError::GitCloneFailed {
        message: format!("Failed to read Git {stream}: {error}"),
    })?;
    let truncated = retained.truncated;
    Ok((decode_retained_output(retained), truncated))
}

fn decode_retained_output(mut retained: RetainedOutput) -> String {
    if retained.truncated {
        if let Some(newline) = retained.bytes.iter().position(|byte| *byte == b'\n') {
            retained.bytes.drain(..=newline);
        } else {
            retained.bytes.clear();
        }
    }
    String::from_utf8_lossy(&retained.bytes).into_owned()
}

/// 带超时和进度回调执行命令
fn execute_with_timeout_and_progress<F>(
    cmd: &mut Command,
    timeout: Duration,
    on_progress: &F,
    cancellation: &CancellationSignal,
) -> Result<CommandOutput, AppError>
where
    F: Fn(CloneProgress),
{
    use std::process::Stdio;

    // 设置 stderr 捕获
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_std_process_group(cmd);

    if cancellation.is_cancelled() {
        return Err(AppError::MutationCancelled);
    }

    if timeout.is_zero() {
        return Err(AppError::GitTimeout { timeout_secs: 0 });
    }

    let start = std::time::Instant::now();
    let deadline = start + timeout;
    let mut child = cmd.spawn().map_err(|e| AppError::GitCloneFailed {
        message: format!("Failed to spawn git: {}", e),
    })?;
    let process_tree = attach_std_process_tree(&child).map_err(|error| {
        let _ = child.kill();
        let _ = child.wait();
        AppError::GitCloneFailed {
            message: format!("Failed to supervise Git process tree: {error}"),
        }
    })?;
    resume_std_process(&child).map_err(|error| {
        terminate_std_process_tree(&mut child, &process_tree);
        AppError::GitCloneFailed {
            message: format!("Failed to resume supervised Git process: {error}"),
        }
    })?;

    let stdout_reader =
        spawn_output_reader(
            child
                .stdout
                .take()
                .ok_or_else(|| AppError::GitCloneFailed {
                    message: "Failed to capture Git stdout".to_string(),
                })?,
        );
    let stderr_reader =
        spawn_output_reader(
            child
                .stderr
                .take()
                .ok_or_else(|| AppError::GitCloneFailed {
                    message: "Failed to capture Git stderr".to_string(),
                })?,
        );

    // 等待进程完成或超时；读取线程在等待期间持续排空管道。
    let mut last_progress_secs = 0u64;
    // 本地版本查询通常很快结束，长时间克隆再逐步降低轮询频率。
    let mut interval = Duration::from_millis(2);

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                break Ok(status);
            }
            Ok(None) => {
                if cancellation.is_cancelled() {
                    terminate_std_process_tree(&mut child, &process_tree);
                    break Err(AppError::MutationCancelled);
                }

                // 进程仍在运行
                let elapsed = start.elapsed();
                let elapsed_secs = elapsed.as_secs();

                if elapsed > timeout {
                    // 超时，杀死进程
                    terminate_std_process_tree(&mut child, &process_tree);
                    break Err(AppError::GitTimeout {
                        timeout_secs: timeout.as_secs() as u32,
                    });
                }

                // 每秒发送一次进度更新
                if elapsed_secs > last_progress_secs {
                    last_progress_secs = elapsed_secs;
                    on_progress(CloneProgress {
                        phase: ClonePhase::Cloning,
                        elapsed_secs,
                        timeout_secs: timeout.as_secs(),
                        message: None,
                    });
                }

                std::thread::sleep(
                    interval.min(deadline.saturating_duration_since(std::time::Instant::now())),
                );
                interval = (interval * 2).min(Duration::from_millis(100));
            }
            Err(e) => {
                terminate_std_process_tree(&mut child, &process_tree);
                break Err(AppError::GitCloneFailed {
                    message: format!("Failed to wait for git: {}", e),
                });
            }
        }
    };

    let status = status?;
    let drain_deadline = std::time::Instant::now() + GIT_OUTPUT_DRAIN_TIMEOUT;
    let (stdout, stdout_truncated) =
        receive_output_reader(stdout_reader, drain_deadline, "stdout", cancellation)
            .inspect_err(|_| terminate_std_process_tree(&mut child, &process_tree))?;
    let (stderr, _) = receive_output_reader(stderr_reader, drain_deadline, "stderr", cancellation)
        .inspect_err(|_| terminate_std_process_tree(&mut child, &process_tree))?;
    Ok(CommandOutput {
        success: status.success(),
        status_code: status.code(),
        stdout,
        stdout_truncated,
        stderr,
    })
}

/// 本地版本查询沿用克隆的进程管理。找不到引用返回空值，超时和取消向上传递。
pub(crate) fn local_git_revision(
    repo_path: &Path,
    spec: &str,
    timeout: Duration,
    cancellation: &CancellationSignal,
) -> Result<Option<String>, AppError> {
    let mut command = isolated_git_command();
    command
        .arg("-C")
        .arg(repo_path)
        .args(["rev-parse", "--verify", spec]);
    let output = execute_with_timeout_and_progress(&mut command, timeout, &|_| {}, cancellation)?;
    if !output.success || output.stdout_truncated {
        return Ok(None);
    }
    Ok(normalize_git_object_id(output.stdout.trim()))
}

pub(crate) const LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(30);

pub fn compute_local_tree_sha(
    repo_path: &Path,
    folder_path: &str,
) -> Result<Option<String>, AppError> {
    let normalized = normalize_skill_folder_path(folder_path);
    let spec = if normalized.is_empty() {
        "HEAD^{tree}".to_owned()
    } else {
        format!("HEAD:{normalized}")
    };
    local_git_revision(
        repo_path,
        &spec,
        LOCAL_GIT_TIMEOUT,
        &CancellationSignal::default(),
    )
}

#[cfg(test)]
pub fn compute_local_ref_revision(repo_path: &Path) -> Option<String> {
    local_git_revision(
        repo_path,
        "HEAD",
        LOCAL_GIT_TIMEOUT,
        &CancellationSignal::default(),
    )
    .expect("local Git fixture query")
}

/// 校验实际采集没有因本机路径大小写或检出限制遗漏 Git 中的候选文档。
pub(crate) fn validate_update_candidate_paths(
    root: &Path,
    paths: &std::collections::BTreeSet<String>,
    cancellation: &CancellationSignal,
) -> Result<(), AppError> {
    let mut command = isolated_git_command();
    command
        .arg("-C")
        .arg(root)
        .args(["ls-tree", "-r", "-z", "--name-only", "HEAD"]);
    let output = execute_with_timeout_and_progress(
        &mut command,
        Duration::from_secs(30),
        &|_| {},
        cancellation,
    )?;
    if !output.success || output.stdout_truncated || output.stdout.contains('\u{fffd}') {
        return Err(crate::core::update_locations::incomplete());
    }
    let expected = output
        .stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .filter(|path| {
            !path.split('/').any(|part| {
                matches!(
                    part,
                    ".git" | "node_modules" | "dist" | "build" | "__pycache__" | "__pypackages__"
                )
            })
        })
        .filter(|path| {
            path.rsplit('/')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
                || matches!(
                    *path,
                    "skills-lock.json"
                        | ".claude-plugin/plugin.json"
                        | ".claude-plugin/marketplace.json"
                )
        })
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>();
    if expected != *paths {
        return Err(crate::core::update_locations::incomplete());
    }
    Ok(())
}

pub(crate) fn probe_remote_ref_revision_options(
    url: &str,
    git_ref: Option<&str>,
    cancellation: CancellationSignal,
    proxy: Option<&str>,
    timeout: Duration,
) -> Result<String, AppError> {
    validate_git_source_args(url, git_ref)?;
    let started = Instant::now();
    if let Some(commit) = git_ref.and_then(environment_engine::git_ref::pinned_commit) {
        return fetch_commit(
            url,
            commit,
            &|_| {},
            &cancellation,
            proxy,
            timeout,
            timeout.as_secs(),
        )?
        .ref_revision
        .ok_or_else(|| AppError::GitCloneFailed {
            message: "Missing fetched commit".into(),
        });
    }
    let mut cmd = isolated_git_command();
    apply_proxy_override(&mut cmd, proxy);
    cmd.arg("ls-remote")
        .arg("--exit-code")
        .arg("--")
        .arg(url)
        .args(environment_engine::git_ref::remote_ref_patterns(git_ref));
    apply_clone_env(&mut cmd);

    let output = execute_with_timeout_and_progress(&mut cmd, timeout, &|_| {}, &cancellation)?;
    if !output.success {
        if output.status_code == Some(2) {
            if let Some(commit) =
                git_ref.filter(|value| environment_engine::git_ref::is_full_commit(value))
            {
                return fetch_commit(
                    url,
                    commit,
                    &|_| {},
                    &cancellation,
                    proxy,
                    timeout.saturating_sub(started.elapsed()),
                    timeout.as_secs(),
                )?
                .ref_revision
                .ok_or_else(|| AppError::GitCloneFailed {
                    message: "Missing fetched commit".into(),
                });
            }
            return Err(AppError::GitRefNotFound {
                ref_name: git_ref.unwrap_or("HEAD").to_string(),
            });
        }
        return Err(classify_git_command_error(&output, url, "probe ref"));
    }

    if output.stdout_truncated {
        return Err(AppError::GitCloneFailed {
            message: "Remote reference response is incomplete".into(),
        });
    }

    let revision = environment_engine::git_ref::resolve_remote_revision(&output.stdout, git_ref)
        .ok_or_else(|| AppError::GitRefNotFound {
            ref_name: git_ref.unwrap_or("HEAD").to_string(),
        })?;
    Ok(revision)
}

fn normalize_git_object_id(value: &str) -> Option<String> {
    (matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

/// 分类 Git 错误（与 CLI 行为一致）
fn classify_git_error(stderr: &str, url: &str) -> AppError {
    let stderr_lower = stderr.to_lowercase();

    // 认证错误
    if stderr_lower.contains("authentication failed")
        || stderr_lower.contains("could not read username")
        || stderr_lower.contains("permission denied")
    {
        return AppError::GitAuthFailed {
            message: format!(
                "Authentication failed for {url}.\n\
                 - For private repos, ensure you have access\n\
                 - For SSH: Check your keys with 'ssh -T git@github.com'\n\
                 - For HTTPS: Run 'gh auth login' or configure git credentials"
            ),
        };
    }

    if stderr_lower.contains("could not resolve host")
        || stderr_lower.contains("could not resolve proxy")
        || stderr_lower.contains("unable to resolve")
        || stderr_lower.contains("name or service not known")
        || stderr_lower.contains("connection timed out")
        || stderr_lower.contains("connection refused")
        || stderr_lower.contains("failed to connect")
        || stderr_lower.contains("couldn't connect")
        || stderr_lower.contains("network is unreachable")
        || stderr_lower.contains("no route to host")
        || stderr_lower.contains("ssl certificate")
        || stderr_lower.contains("certificate verify failed")
        || stderr_lower.contains("ssl_error")
    {
        return AppError::GitNetworkError {
            message: format!("Git network request failed for {url}: {stderr}"),
        };
    }

    if stderr_lower.contains("not our ref") || stderr_lower.contains("couldn't find remote ref") {
        if let Some(commit) = stderr
            .split_whitespace()
            .find(|value| environment_engine::git_ref::is_full_commit(value))
        {
            return AppError::GitCommitUnavailable {
                commit: commit.to_ascii_lowercase(),
            };
        }
    }

    // 分支/tag 不存在（必须在 "repository not found" 检查之前）
    if stderr_lower.contains("remote branch")
        || stderr_lower.contains("did not match any")
        || stderr_lower.contains("not a valid ref")
        || (stderr_lower.contains("not found") && stderr_lower.contains("branch"))
    {
        return AppError::GitRefNotFound {
            ref_name: stderr.to_string(),
        };
    }

    // 仓库不存在
    if stderr_lower.contains("repository not found") || stderr_lower.contains("does not exist") {
        return AppError::GitRepoNotFound {
            repo: url.to_string(),
        };
    }

    // 通用错误
    AppError::GitCloneFailed {
        message: format!("Failed to clone {url}: {stderr}"),
    }
}

fn classify_git_command_error(output: &CommandOutput, url: &str, operation: &str) -> AppError {
    classify_git_failure(&output.stderr, url, operation, output.status_code)
}

pub(crate) fn classify_git_failure(
    stderr: &str,
    url: &str,
    operation: &str,
    status_code: Option<i32>,
) -> AppError {
    let classified = classify_git_error(stderr, url);
    if !matches!(classified, AppError::GitCloneFailed { .. }) {
        return classified;
    }

    let status = status_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    AppError::GitCloneFailed {
        message: format!(
            "Git {operation} failed with exit status {status}: {}",
            stderr.trim()
        ),
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "Git 测试夹具需要直接调用真实 Git 或启动可控子进程"
)]
mod tests {
    use super::*;

    #[test]
    fn long_paths_clone_and_pinned_checkout_preserve_content() {
        const FIXTURE_ENV: &str = "SKILL_DECK_LONG_PATH_CHECKOUT_FIXTURE";
        if std::env::var_os(FIXTURE_ENV).is_none() {
            // 将 Git 配置隔离到子进程，避免改变其他并行测试和用户配置。
            let fixture = tempfile::tempdir().unwrap();
            let config = fixture.path().join("gitconfig");
            std::fs::write(&config, "").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "core::git::tests::long_paths_clone_and_pinned_checkout_preserve_content",
                    "--nocapture",
                ])
                .env(FIXTURE_ENV, "1")
                .env("GIT_CONFIG_GLOBAL", &config)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(std::fs::read_to_string(config).unwrap().is_empty());
            return;
        }

        let source = tempfile::tempdir().unwrap();
        let mut relative = PathBuf::from("skills");
        for _ in 0..9 {
            relative.push("nested-directory-for-long-path-checkout");
        }
        relative.push("SKILL.md");
        let contents = "---\nname: long-path\ndescription: Git checkout fixture\n---\n完整内容\n";
        std::fs::write(source.path().join("fixture.md"), contents).unwrap();
        let git = |arguments: &[&str]| {
            let output = Command::new("git")
                .current_dir(source.path())
                .args(["-c", "core.longpaths=true"])
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Skill Deck Test"]);
        git(&["config", "user.email", "test@example.com"]);
        // 直接构造索引，避免仓库准备阶段依赖待验证的 Windows 长路径遍历。
        let blob = git(&["hash-object", "-w", "fixture.md"]);
        let entry = format!(
            "100644,{blob},{}",
            relative.to_string_lossy().replace('\\', "/")
        );
        git(&["update-index", "--add", "--cacheinfo", &entry]);
        let tree = git(&["write-tree"]);
        let commit = git(&["commit-tree", &tree, "-m", "long path"]);
        git(&["update-ref", "refs/heads/main", &commit]);
        let pinned = format!("commit:{commit}");
        let url = url::Url::from_directory_path(source.path())
            .unwrap()
            .to_string();
        #[cfg(target_os = "windows")]
        {
            let unconfigured = tempfile::tempdir().unwrap();
            let output = Command::new("git")
                .args(["clone", "--depth", "1", "--", &url])
                .arg(unconfigured.path())
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("Filename too long"));
        }
        for reference in [
            None,
            Some("refs/heads/main"),
            Some(commit.as_str()),
            Some(pinned.as_str()),
        ] {
            let fetched = clone_repo_with_progress_options(
                &url,
                reference,
                |_| {},
                CancellationSignal::default(),
                None,
                Duration::from_secs(30),
                30,
            )
            .unwrap_or_else(|error| panic!("{reference:?}: {error}"));
            assert_eq!(
                std::fs::read_to_string(fetched.repo_path.join(&relative)).unwrap(),
                contents
            );
            assert_eq!(fetched.ref_revision.as_deref(), Some(commit.as_str()));
        }
    }

    #[test]
    fn saved_ref_probe_and_checkout_agree_for_branch_tag_name_collisions() {
        let temp = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(temp.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Skill Deck Test"]);
        git(&["commit", "--allow-empty", "-m", "tag content"]);
        let tag = git(&["rev-parse", "HEAD"]);
        git(&["tag", "-a", "release", "-m", "release"]);
        git(&["commit", "--allow-empty", "-m", "branch content"]);
        let branch = git(&["rev-parse", "HEAD"]);
        git(&["branch", "release"]);
        let source = url::Url::from_directory_path(temp.path())
            .unwrap()
            .to_string();
        for (reference, expected) in [
            (None, &branch),
            (Some("release"), &branch),
            (Some("refs/heads/release"), &branch),
            (Some("refs/tags/release"), &tag),
        ] {
            let probed = probe_remote_ref_revision_options(
                &source,
                reference,
                CancellationSignal::default(),
                None,
                Duration::from_secs(30),
            )
            .unwrap();
            let cloned = clone_repo_with_progress_options(
                &source,
                reference,
                |_| {},
                CancellationSignal::default(),
                None,
                Duration::from_secs(30),
                30,
            )
            .unwrap();
            assert_eq!(&probed, expected, "{reference:?}");
            assert_eq!(
                cloned.ref_revision.as_ref(),
                Some(expected),
                "{reference:?}"
            );
        }
    }

    const SUBPROCESS_OUTPUT_FIXTURE_ENV: &str = "SKILL_DECK_GIT_OUTPUT_FIXTURE";
    const SUBPROCESS_PID_FILE_ENV: &str = "SKILL_DECK_GIT_PROCESS_PID_FILE";
    const SUBPROCESS_DESCENDANT_PID_FILE_ENV: &str = "SKILL_DECK_GIT_DESCENDANT_PID_FILE";

    #[test]
    fn proxy_override_is_process_scoped_and_does_not_change_git_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global_config = temp.path().join("gitconfig");
        let initial_proxy = "http://existing.example:8080";
        let injected_proxy = "http://runtime.example:7890";
        let status = Command::new("git")
            .args([
                "config",
                "--file",
                global_config.to_str().expect("config path"),
                "http.proxy",
                initial_proxy,
            ])
            .status()
            .expect("write fixture Git config");
        assert!(status.success());

        let mut command = Command::new("git");
        apply_proxy_override(&mut command, Some(injected_proxy));
        let args = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            vec!["-c".to_string(), format!("http.proxy={injected_proxy}")]
        );
        assert!(args
            .iter()
            .all(|argument| !argument.starts_with("https.proxy=")));

        let persisted = Command::new("git")
            .args([
                "config",
                "--file",
                global_config.to_str().expect("config path"),
                "--get",
                "http.proxy",
            ])
            .output()
            .expect("read fixture Git config");
        assert!(persisted.status.success());
        assert_eq!(
            String::from_utf8_lossy(&persisted.stdout).trim(),
            initial_proxy
        );
    }

    fn subprocess_output_fixture_command(stream: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("current test executable"));
        command
            .args([
                "--exact",
                "core::git::tests::subprocess_output_fixture",
                "--nocapture",
            ])
            .env(SUBPROCESS_OUTPUT_FIXTURE_ENV, stream);
        command
    }

    fn cancel_after_pid_file_created(
        cancellation: CancellationSignal,
        pid_file: PathBuf,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !pid_file.is_file() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "subprocess did not publish its PID"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            cancellation.cancel();
        })
    }

    #[cfg(unix)]
    fn assert_process_exited(pid: u32) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let result = unsafe { libc::kill(pid as i32, 0) };
            if result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "descendant process {pid} remained alive"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(target_os = "windows")]
    fn assert_process_exited(pid: u32) {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

        const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

        let process = unsafe { OpenProcess(SYNCHRONIZE_ACCESS, 0, pid) };
        if process.is_null() {
            return;
        }
        let wait_result = unsafe { WaitForSingleObject(process, 2_000) };
        unsafe {
            CloseHandle(process);
        }
        assert_eq!(
            wait_result, WAIT_OBJECT_0,
            "descendant process {pid} remained alive"
        );
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    fn assert_process_exited(_pid: u32) {}

    #[test]
    fn subprocess_output_fixture() {
        let Ok(stream) = std::env::var(SUBPROCESS_OUTPUT_FIXTURE_ENV) else {
            return;
        };
        if let Ok(pid_file) = std::env::var(SUBPROCESS_PID_FILE_ENV) {
            std::fs::write(pid_file, std::process::id().to_string()).expect("write process pid");
        }
        if stream == "sleep" {
            std::thread::sleep(Duration::from_secs(10));
            return;
        }
        if stream == "sleep-short" {
            std::thread::sleep(Duration::from_secs(4));
            return;
        }
        if stream == "spawn-descendant" {
            let descendant = subprocess_output_fixture_command("sleep-short")
                .spawn()
                .expect("spawn descendant holding output pipes");
            if let Ok(pid_file) = std::env::var(SUBPROCESS_DESCENDANT_PID_FILE_ENV) {
                std::fs::write(pid_file, descendant.id().to_string())
                    .expect("write descendant pid");
            }
            std::mem::forget(descendant);
            return;
        }
        if stream == "sensitive-stderr" {
            let secret = "TOP_SECRET_TOKEN".repeat(24 * 1024);
            std::io::Write::write_all(
                &mut std::io::stderr(),
                format!("Authorization: Bearer {secret}\nvisible diagnostic\n").as_bytes(),
            )
            .expect("write sensitive stderr fixture");
            return;
        }
        let output = format!("{}\n", "x".repeat(1023)).repeat(8 * 1024);
        match stream.as_str() {
            "stderr" => std::io::Write::write_all(&mut std::io::stderr(), output.as_bytes())
                .expect("write stderr fixture"),
            "stdout" => std::io::Write::write_all(&mut std::io::stdout(), output.as_bytes())
                .expect("write stdout fixture"),
            other => panic!("unknown subprocess output fixture: {other}"),
        }
    }

    #[test]
    fn test_classify_auth_error() {
        let err = classify_git_error("Authentication failed for ...", "https://example.com");
        assert!(matches!(err, AppError::GitAuthFailed { .. }));
    }

    #[test]
    fn test_classify_not_found_error() {
        let err = classify_git_error("Repository not found", "https://example.com");
        assert!(matches!(err, AppError::GitRepoNotFound { .. }));
    }

    #[test]
    fn test_classify_ref_not_found() {
        let err = classify_git_error("Remote branch 'foo' not found", "https://example.com");
        assert!(matches!(err, AppError::GitRefNotFound { .. }));
    }

    #[test]
    fn test_classify_generic_error() {
        let output = CommandOutput {
            stdout_truncated: false,
            success: false,
            status_code: Some(128),
            stdout: String::new(),
            stderr: "Some random error".to_string(),
        };
        let err = classify_git_command_error(&output, "https://example.com", "clone");
        assert!(matches!(
            err,
            AppError::GitCloneFailed { message }
                if message.contains("clone")
                    && message.contains("exit status 128")
                    && message.contains("Some random error")
        ));
    }

    #[test]
    fn git_network_errors_use_one_generic_message_without_root_cause_inference() {
        for diagnostic in [
            "Could not resolve host: github.com",
            "Could not resolve proxy: localhost",
            "Connection timed out",
            "SSL certificate problem",
        ] {
            let err = classify_git_error(diagnostic, "https://github.com/acme/repo.git");
            assert!(matches!(
                err,
                AppError::GitNetworkError { message }
                    if message.contains("Git network request failed")
                        && message.contains(diagnostic)
                        && !message.contains("DNS")
                        && !message.contains("VPN")
                        && !message.contains("intercept")
            ));
        }
    }

    #[test]
    fn test_classify_connection_error() {
        let err = classify_git_error("Connection timed out", "https://github.com");
        assert!(matches!(err, AppError::GitNetworkError { .. }));

        let err = classify_git_error(
            "fatal: unable to access 'https://github.com/acme/repo.git/': Failed to connect to 127.0.0.1 port 7890 after 0 ms: Couldn't connect to server",
            "https://github.com/acme/repo.git",
        );
        assert!(matches!(err, AppError::GitNetworkError { .. }));
    }

    #[test]
    fn test_classify_ssl_error() {
        let err = classify_git_error("SSL certificate problem", "https://github.com");
        assert!(matches!(err, AppError::GitNetworkError { .. }));
    }

    #[test]
    fn git_error_messages_preserve_bounded_local_diagnostics() {
        let url =
            "https://alice:secret-token@github.com/acme/private.git?access_token=query-secret";
        let stderr = format!(
            "fatal: unexpected failure while accessing '{url}'\n\
             Authorization: Bearer header-secret"
        );

        let rendered = classify_git_error(&stderr, url).to_string();

        assert!(rendered.contains(url));
        assert!(rendered.contains(&stderr));
    }

    #[test]
    fn source_git_commands_ignore_inherited_repository_location() {
        let cmd = source_git_command(None);
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
        ] {
            assert!(
                cmd.get_envs()
                    .any(|(key, value)| key == name && value.is_none()),
                "{name}"
            );
        }
    }

    #[test]
    fn git_commands_use_stable_non_interactive_environment() {
        let envs = clone_env_pairs();
        assert!(envs.contains(&("GIT_TERMINAL_PROMPT", "0")));
        assert!(envs.contains(&("GIT_LFS_SKIP_SMUDGE", "1")));
        assert!(envs.contains(&("LC_ALL", "C")));
        assert!(envs.contains(&("GIT_ALLOW_PROTOCOL", "https:http:ssh:git:file")));
    }

    #[cfg(unix)]
    #[test]
    fn git_clone_blocks_ext_protocol_before_running_its_helper() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("ext-helper-ran");
        let source = format!("ext::touch {}", marker.display());

        let result = clone_repo_with_progress_options(
            &source,
            None,
            |_| {},
            CancellationSignal::default(),
            None,
            Duration::from_secs(5),
            5,
        );

        assert!(result.is_err());
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn local_head_lookup_respects_clone_deadline() {
        use std::os::unix::fs::PermissionsExt;
        const MARKER: &str = "SKILL_DECK_TEST_HEAD_MARKER";
        if std::env::var_os(MARKER).is_some() {
            let result = clone_repo_with_progress_options(
                "https://example.invalid/owner/repo",
                None,
                |_| {},
                CancellationSignal::default(),
                None,
                Duration::from_millis(500),
                1,
            );
            assert!(matches!(result, Err(AppError::GitTimeout { .. })));
            return;
        }
        // 只修改子进程的 PATH，避免影响同进程的真实 Git 夹具。
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join("git");
        std::fs::write(
            &git,
            r#"#!/bin/sh
case " $* " in
  *" rev-parse "*) echo started > "$SKILL_DECK_TEST_HEAD_MARKER"
    sleep 2
    echo finished > "$SKILL_DECK_TEST_HEAD_MARKER" ;;
esac
exit 0
"#,
        )
        .unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = dir.path().join("status");
        let mut paths = vec![dir.path().to_owned()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("local_head_lookup_respects_clone_deadline")
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env(MARKER, &marker)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(std::fs::read_to_string(marker).unwrap().trim(), "started");
    }

    #[test]
    fn test_normalize_clone_timeout_uses_default_when_zero() {
        assert_eq!(normalize_clone_timeout_secs(0), 120);
    }

    #[test]
    fn test_normalize_clone_timeout_clamps_small_values() {
        assert_eq!(normalize_clone_timeout_secs(5), 30);
    }

    #[test]
    fn test_normalize_clone_timeout_clamps_large_values() {
        assert_eq!(normalize_clone_timeout_secs(7200), 3600);
    }

    #[test]
    fn test_git_timeout_error_includes_timeout_secs() {
        assert!(matches!(
            AppError::GitTimeout { timeout_secs: 300 },
            AppError::GitTimeout { timeout_secs: 300 }
        ));
    }

    /// 创建一个最小 git 仓库,在 `subdir/SKILL.md` 写入内容并 commit。
    /// 返回 (tempdir, repo_path, expected_subdir_tree_sha)。
    fn make_repo_with_skill(content: &str) -> Option<(TempDir, PathBuf, String)> {
        let tmp = TempDir::new().ok()?;
        let repo = tmp.path().to_path_buf();
        let run = |args: &[&str]| -> Option<()> {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .ok()?;
            if status.success() {
                Some(())
            } else {
                None
            }
        };
        run(&["init", "-q"])?;
        run(&["config", "user.email", "test@example.com"])?;
        run(&["config", "user.name", "Test"])?;
        run(&["config", "commit.gpgsign", "false"])?;
        std::fs::create_dir_all(repo.join("skills/demo")).ok()?;
        std::fs::write(repo.join("skills/demo/SKILL.md"), content).ok()?;
        run(&["add", "-A"])?;
        run(&["commit", "-q", "-m", "init"])?;
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "HEAD:skills/demo"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Some((tmp, repo, sha))
    }

    #[test]
    fn test_compute_local_tree_sha_matches_git_rev_parse() {
        let Some((_tmp, repo, expected)) = make_repo_with_skill("hello") else {
            eprintln!("git not available, skipping");
            return;
        };
        let actual = compute_local_tree_sha(&repo, "skills/demo/SKILL.md").unwrap();
        assert_eq!(actual.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn test_compute_local_tree_sha_strips_skill_md_suffix() {
        // 同一目录,带与不带 SKILL.md 应得到同一个 tree SHA
        let Some((_tmp, repo, expected)) = make_repo_with_skill("hello") else {
            return;
        };
        let with_suffix = compute_local_tree_sha(&repo, "skills/demo/SKILL.md").unwrap();
        let without_suffix = compute_local_tree_sha(&repo, "skills/demo").unwrap();
        assert_eq!(with_suffix.as_deref(), Some(expected.as_str()));
        assert_eq!(without_suffix.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn test_compute_local_tree_sha_strips_lowercase_skill_md_suffix() {
        let Some((_tmp, repo, expected)) = make_repo_with_skill("hello") else {
            return;
        };
        let with_suffix = compute_local_tree_sha(&repo, "skills/demo/skill.md").unwrap();
        assert_eq!(with_suffix.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn test_compute_local_tree_sha_returns_none_for_missing_path() {
        let Some((_tmp, repo, _)) = make_repo_with_skill("hello") else {
            return;
        };
        assert_eq!(compute_local_tree_sha(&repo, "skills/nope").unwrap(), None);
    }

    #[test]
    fn test_compute_local_tree_sha_returns_none_outside_git_repo() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(
            compute_local_tree_sha(tmp.path(), "skills/demo").unwrap(),
            None
        );
    }

    #[test]
    fn git_object_id_validation_accepts_sha1_and_sha256_only() {
        assert_eq!(
            normalize_git_object_id(&"A".repeat(40)),
            Some("a".repeat(40))
        );
        assert_eq!(
            normalize_git_object_id(&"b".repeat(64)),
            Some("b".repeat(64))
        );
        assert_eq!(normalize_git_object_id(&"c".repeat(63)), None);
        assert_eq!(
            normalize_git_object_id(&format!("{}z", "d".repeat(39))),
            None
        );
    }

    #[test]
    fn exhausted_acquisition_budget_reports_the_configured_timeout() {
        let result = clone_repo_with_progress_options(
            "file:///unused.git",
            None,
            |_| {},
            CancellationSignal::default(),
            None,
            Duration::ZERO,
            30,
        );
        assert_eq!(
            result.err(),
            Some(AppError::GitTimeout { timeout_secs: 30 })
        );
    }

    #[test]
    fn test_build_error_progress_uses_real_elapsed_not_timeout() {
        let started = std::time::Instant::now();
        let err = AppError::GitCloneFailed {
            message: "boom".into(),
        };
        let progress = build_error_progress(started, 120, &err);
        assert!(progress.elapsed_secs < 120);
        assert!(matches!(progress.phase, ClonePhase::Error));
        assert_eq!(progress.timeout_secs, 120);
        assert_eq!(progress.message, Some(err.to_string()));
    }

    #[test]
    fn active_child_is_killed_and_waited_when_clone_is_cancelled() {
        let temp_dir = TempDir::new().expect("child pid temp dir");
        let pid_file = temp_dir.path().join("child.pid");
        let cancellation = CancellationSignal::default();
        let canceller = cancel_after_pid_file_created(cancellation.clone(), pid_file.clone());
        let mut command = subprocess_output_fixture_command("sleep");
        command.env(SUBPROCESS_PID_FILE_ENV, &pid_file);
        let started = std::time::Instant::now();

        let result = execute_with_timeout_and_progress(
            &mut command,
            Duration::from_secs(10),
            &|_| {},
            &cancellation,
        );
        canceller.join().unwrap();

        assert!(matches!(result, Err(AppError::MutationCancelled)));
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid = std::fs::read_to_string(pid_file)
            .expect("read child pid")
            .parse::<u32>()
            .expect("parse child pid");
        assert_process_exited(pid);
    }

    #[test]
    fn active_child_is_killed_and_waited_when_git_times_out() {
        let temp_dir = TempDir::new().expect("child pid temp dir");
        let pid_file = temp_dir.path().join("child.pid");
        let mut command = subprocess_output_fixture_command("sleep");
        command.env(SUBPROCESS_PID_FILE_ENV, &pid_file);
        let started = std::time::Instant::now();

        let result = execute_with_timeout_and_progress(
            &mut command,
            Duration::from_secs(1),
            &|_| {},
            &CancellationSignal::default(),
        );

        assert!(matches!(
            result,
            Err(AppError::GitTimeout { timeout_secs: 1 })
        ));
        assert!(started.elapsed() < Duration::from_secs(3));
        let pid = std::fs::read_to_string(pid_file)
            .expect("read child pid")
            .parse::<u32>()
            .expect("parse child pid");
        assert_process_exited(pid);
    }

    #[test]
    fn inherited_output_pipe_failure_is_not_misreported_as_git_timeout() {
        let temp_dir = TempDir::new().expect("descendant pid temp dir");
        let pid_file = temp_dir.path().join("descendant.pid");
        let mut command = subprocess_output_fixture_command("spawn-descendant");
        command.env(SUBPROCESS_DESCENDANT_PID_FILE_ENV, &pid_file);
        let started = std::time::Instant::now();

        let result = execute_with_timeout_and_progress(
            &mut command,
            Duration::from_secs(1),
            &|_| {},
            &CancellationSignal::default(),
        );

        assert!(matches!(result, Err(AppError::GitCloneFailed { .. })));
        assert!(started.elapsed() < Duration::from_secs(3));
        let descendant_pid = std::fs::read_to_string(pid_file)
            .expect("read descendant pid")
            .parse::<u32>()
            .expect("parse descendant pid");
        assert_process_exited(descendant_pid);
    }

    #[test]
    fn cancellation_interrupts_inherited_output_pipe_drain() {
        let temp_dir = TempDir::new().expect("descendant pid temp dir");
        let pid_file = temp_dir.path().join("descendant.pid");
        let cancellation = CancellationSignal::default();
        let canceller = cancel_after_pid_file_created(cancellation.clone(), pid_file.clone());
        let mut command = subprocess_output_fixture_command("spawn-descendant");
        command.env(SUBPROCESS_DESCENDANT_PID_FILE_ENV, &pid_file);
        let started = std::time::Instant::now();

        let result = execute_with_timeout_and_progress(
            &mut command,
            Duration::from_secs(10),
            &|_| {},
            &cancellation,
        );
        canceller.join().unwrap();

        assert!(matches!(result, Err(AppError::MutationCancelled)));
        assert!(started.elapsed() < Duration::from_secs(2));
        let descendant_pid = std::fs::read_to_string(pid_file)
            .expect("read descendant pid")
            .parse::<u32>()
            .expect("parse descendant pid");
        assert_process_exited(descendant_pid);
    }

    #[test]
    fn truncated_sensitive_line_is_not_retained() {
        let mut command = subprocess_output_fixture_command("sensitive-stderr");
        let output = execute_with_timeout_and_progress(
            &mut command,
            Duration::from_secs(2),
            &|_| {},
            &CancellationSignal::default(),
        )
        .expect("sensitive output fixture");

        assert!(!output.stderr.contains("TOP_SECRET_TOKEN"));
        assert!(output.stderr.contains("visible diagnostic"));
    }

    #[test]
    fn large_output_streams_are_drained_while_subprocess_is_running() {
        for stream in ["stdout", "stderr"] {
            let mut command = subprocess_output_fixture_command(stream);
            let output = execute_with_timeout_and_progress(
                &mut command,
                Duration::from_secs(2),
                &|_| {},
                &CancellationSignal::default(),
            )
            .unwrap_or_else(|error| panic!("{stream} subprocess failed: {error:?}"));

            let retained = if stream == "stdout" {
                output.stdout
            } else {
                output.stderr
            };
            assert!(!retained.is_empty());
            assert!(retained.len() <= MAX_GIT_OUTPUT_CAPTURE_BYTES);
        }
    }
}
