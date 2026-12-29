use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::types::{
    GitOutput, UpstreamWorktreeCode, UpstreamWorktreeError, UpstreamWorktreeRequest,
    UpstreamWorktreeResult, UpstreamWorktreeSourceRequest,
};

pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_COMMAND_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

fn read_pipe_limited<R: Read>(mut pipe: R) -> io::Result<(Vec<u8>, bool)> {
    let mut output = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut truncated = false;
    loop {
        let count = pipe.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        if truncated {
            continue;
        }
        let remaining = MAX_COMMAND_OUTPUT_BYTES.saturating_sub(output.len());
        if count > remaining {
            output.extend_from_slice(&chunk[..remaining]);
            truncated = true;
        } else {
            output.extend_from_slice(&chunk[..count]);
        }
    }
    Ok((output, truncated))
}

/// 执行外部命令并施加时间上限；子进程管道在后台线程中并行排空，超时则强制终止并回收。
pub(crate) fn run_command_with_timeout(
    command: &mut Command,
    timeout: Duration,
    spawn_error_prefix: &str,
    timeout_message: &str,
) -> Result<GitOutput, std::io::Error> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        std::io::Error::new(error.kind(), format!("{spawn_error_prefix}: {error}"))
    })?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        stdout_pipe
            .take()
            .map(read_pipe_limited)
            .unwrap_or_else(|| Ok((Vec::new(), false)))
    });
    let stderr_handle = std::thread::spawn(move || {
        stderr_pipe
            .take()
            .map(read_pipe_limited)
            .unwrap_or_else(|| Ok((Vec::new(), false)))
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        timeout_message,
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let (stdout_bytes, stdout_truncated) = stdout_handle
        .join()
        .map_err(|_| io::Error::other("读取 Git 标准输出的线程异常退出"))??;
    let (stderr_bytes, stderr_truncated) = stderr_handle
        .join()
        .map_err(|_| io::Error::other("读取 Git 标准错误的线程异常退出"))??;
    if stdout_truncated || stderr_truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Git command output exceeded the size limit",
        ));
    }
    Ok(GitOutput {
        status_success: status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).trim().to_string(),
        stderr: String::from_utf8_lossy(&stderr_bytes).trim().to_string(),
    })
}

pub fn validate_branch_name(branch: &str) -> UpstreamWorktreeResult<()> {
    let branch = branch.trim();
    if branch.is_empty() || branch.starts_with('-') || branch.contains('\\') {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::BranchInvalid,
            format!("Invalid branch name: {branch}"),
        ));
    }

    let mut command = Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["check-ref-format", "--branch", branch]);
    let output = run_command_with_timeout(
        &mut command,
        COMMAND_TIMEOUT,
        "Git is not available",
        "Git command timed out",
    )
    .map_err(|_| {
        UpstreamWorktreeError::new(UpstreamWorktreeCode::GitMissing, "Git is not available")
    })?;

    if output.status_success {
        Ok(())
    } else {
        Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::BranchInvalid,
            format!("Invalid branch name: {branch}"),
        ))
    }
}

pub fn validate_base_branch(base_branch: &str) -> UpstreamWorktreeResult<()> {
    validate_branch_name(base_branch).map_err(|error| {
        if error.code == UpstreamWorktreeCode::GitMissing {
            return error;
        }
        UpstreamWorktreeError::new(
            UpstreamWorktreeCode::BaseBranchMissing,
            format!("Invalid base branch: {base_branch}"),
        )
    })
}

pub fn source_ref(remote: &str, base_branch: &str) -> String {
    format!("{}/{}", remote.trim(), base_branch.trim())
}

pub(crate) fn qualified_remote_ref(remote: &str, base_branch: &str) -> String {
    format!("refs/remotes/{}/{}", remote.trim(), base_branch.trim())
}

pub(crate) fn string_field(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub(crate) fn request_from_payload(
    payload: &Value,
) -> UpstreamWorktreeResult<UpstreamWorktreeRequest> {
    let repo_path = string_field(payload, "repoPath");
    let project_id = string_field(payload, "projectId");
    let branch_name = string_field(payload, "branchName");
    let worktree_path = string_field(payload, "worktreePath");
    let remote = string_field(payload, "remote");
    let base_branch = string_field(payload, "baseBranch");
    let fetch = payload
        .get("fetch")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if repo_path.is_empty() && project_id.is_empty() {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::NotGitRepo,
            "Repository path is required",
        ));
    }
    if worktree_path.is_empty() {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::PathExists,
            "Worktree path is required",
        ));
    }
    if worktree_path.starts_with('-') || worktree_path.chars().any(char::is_control) {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::PathExists,
            "Invalid worktree path",
        ));
    }

    validate_branch_name(&branch_name)?;
    validate_base_branch(&base_branch)?;

    if remote.is_empty() || remote.starts_with('-') || remote.contains('/') || remote.contains('\\')
    {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::RemoteMissing,
            "Remote is required",
        ));
    }

    Ok(UpstreamWorktreeRequest {
        repo_path: PathBuf::from(repo_path),
        project_id,
        branch_name,
        worktree_path: PathBuf::from(worktree_path),
        remote,
        base_branch,
        fetch,
    })
}

pub(crate) fn source_request_from_payload(
    payload: &Value,
) -> UpstreamWorktreeResult<UpstreamWorktreeSourceRequest> {
    let repo_path = string_field(payload, "repoPath");
    let project_id = string_field(payload, "projectId");
    let remote = string_field(payload, "remote");
    let base_branch = string_field(payload, "baseBranch");
    let fetch = payload
        .get("fetch")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if repo_path.is_empty() && project_id.is_empty() {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::NotGitRepo,
            "Repository path is required",
        ));
    }

    validate_base_branch(&base_branch)?;

    if remote.is_empty() || remote.starts_with('-') || remote.contains('/') || remote.contains('\\')
    {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::RemoteMissing,
            "Remote is required",
        ));
    }

    Ok(UpstreamWorktreeSourceRequest {
        repo_path: PathBuf::from(repo_path),
        project_id,
        remote,
        base_branch,
        fetch,
    })
}

pub(crate) fn git_output(args: Vec<OsString>) -> Result<GitOutput, std::io::Error> {
    let mut command = Command::new("git");
    command.env("GIT_TERMINAL_PROMPT", "0").args(args);
    run_command_with_timeout(
        &mut command,
        COMMAND_TIMEOUT,
        "Cannot run git",
        "Git command timed out",
    )
}

pub(crate) fn git_in_repo(repo: &Path, args: &[&str]) -> Result<GitOutput, std::io::Error> {
    let mut command_args = vec![OsString::from("-C"), repo.as_os_str().to_os_string()];
    command_args.extend(args.iter().map(OsString::from));
    git_output(command_args)
}

pub(crate) fn failed_response(error: UpstreamWorktreeError) -> Value {
    error.to_value()
}

fn git_available() -> bool {
    let mut command = Command::new("git");
    command.env("GIT_TERMINAL_PROMPT", "0").arg("--version");
    run_command_with_timeout(
        &mut command,
        COMMAND_TIMEOUT,
        "Cannot run git",
        "Git command timed out",
    )
    .map(|output| output.status_success)
    .unwrap_or(false)
}

pub fn status_response() -> Value {
    let git_available = git_available();
    json!({
        "status": if git_available { "ok" } else { "failed" },
        "feature": "upstream-worktree",
        "gitAvailable": git_available,
        "platformSupported": true,
    })
}

pub(crate) fn repo_root(repo_path: &Path) -> UpstreamWorktreeResult<PathBuf> {
    let output = git_in_repo(repo_path, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        UpstreamWorktreeError::new(UpstreamWorktreeCode::GitMissing, "Git is not available")
    })?;
    if !output.status_success || output.stdout.is_empty() {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::NotGitRepo,
            "Path is not inside a Git repository",
        ));
    }
    Ok(PathBuf::from(output.stdout))
}

pub(crate) fn current_branch(repo_root: &Path) -> String {
    git_in_repo(repo_root, &["branch", "--show-current"])
        .ok()
        .filter(|output| output.status_success)
        .map(|output| output.stdout)
        .filter(|branch| !branch.is_empty())
        .unwrap_or_default()
}

pub(crate) fn remote_names(repo_root: &Path) -> UpstreamWorktreeResult<Vec<String>> {
    let output = git_in_repo(repo_root, &["remote"]).map_err(|_| {
        UpstreamWorktreeError::new(UpstreamWorktreeCode::GitMissing, "Git is not available")
    })?;
    if !output.status_success {
        return Err(UpstreamWorktreeError::new(
            UpstreamWorktreeCode::RemoteMissing,
            "Cannot read Git remotes",
        ));
    }
    Ok(output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}
