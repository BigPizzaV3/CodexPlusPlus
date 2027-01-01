use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, ensure};

use crate::watcher::{ProcessSnapshotEntry, checked_process_snapshot};

const LOCK_DIRECTORY: &str = "thread-writer-locks";
const COORDINATION_FILE: &str = ".coordination.lock";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeWriterLockProtocolStatus {
    Verified,
    Unverified(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GuardDeferReason {
    #[error("native writer protocol unverified: {0}")]
    WriterProtocolUnverified(String),
    #[error("Codex client busy: {0}")]
    ClientProcessBusy(String),
    #[error("process enumeration failed: {0}")]
    ProcessEnumerationFailed(String),
    #[error("gateway active: {0}")]
    GatewayActive(String),
    #[error("in-process task active or unverified: {0}")]
    InProcessTaskActive(String),
    #[error("writer lock busy or unavailable: {0}")]
    WriterLockBusy(String),
    #[error("unsupported retention environment: {0}")]
    UnsupportedEnvironment(String),
}

#[derive(Debug)]
#[must_use = "hold all locks through the final recheck and commit"]
pub struct RetentionMaintenanceLock {
    // 字段按声明顺序释放；协调锁必须晚于线程锁。
    threads: HashMap<String, File>,
    _coordination: File,
    directory: PathBuf,
}

#[cfg(unix)]
impl Drop for RetentionMaintenanceLock {
    fn drop(&mut self) {
        // flock 跟随打开文件描述，其他线程启动子进程时可能短暂持有副本。
        // 明确结束本次维护，仍先释放线程锁再释放协调锁。失败时由字段析构兜底。
        for thread in self.threads.values() {
            if thread.unlock().is_err() {
                return;
            }
        }
        let _ = self._coordination.unlock();
    }
}

pub fn native_writer_lock_protocol_status(codex_home: &Path) -> NativeWriterLockProtocolStatus {
    match open_coordination_file(codex_home) {
        Ok(_) => NativeWriterLockProtocolStatus::Verified,
        Err(reason) => NativeWriterLockProtocolStatus::Unverified(reason.to_string()),
    }
}

fn open_coordination_file(codex_home: &Path) -> Result<File, GuardDeferReason> {
    let codex_home = canonical_local_directory(codex_home)
        .map_err(|err| GuardDeferReason::UnsupportedEnvironment(err.to_string()))?;
    let directory = codex_home.join(LOCK_DIRECTORY);
    let open = || {
        validate_local_directory(&directory)?;
        Ok::<_, anyhow::Error>(open_lock_file(&directory.join(COORDINATION_FILE))?)
    };
    open().map_err(|err| GuardDeferReason::WriterProtocolUnverified(err.to_string()))
}

/// 必须在最终复查之前取得，并持有至维护操作完成。不会创建原生锁文件。
pub fn acquire_retention_maintenance_lock(
    codex_home: &Path,
    thread_id: &str,
) -> Result<RetentionMaintenanceLock, GuardDeferReason> {
    let mut guard = acquire_coordination_lock(codex_home)?;
    guard.lock_thread(thread_id)?;
    Ok(guard)
}

/// 手动维护兼容尚无写锁协议的旧版。已有锁目录时，协议损坏或占用都必须延期。
/// 同一批次只持有一把协调锁，可分别跳过正忙的会话。
#[derive(Debug)]
#[must_use = "hold all locks through the final recheck and commit"]
pub struct SessionWriterLocks(Option<RetentionMaintenanceLock>);

impl SessionWriterLocks {
    pub fn acquire(home: &Path) -> Result<Self, GuardDeferReason> {
        match fs::symlink_metadata(home.join(LOCK_DIRECTORY)) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self(None)),
            Err(error) => Err(GuardDeferReason::WriterProtocolUnverified(
                error.to_string(),
            )),
            Ok(_) => Ok(Self(Some(acquire_coordination_lock(home)?))),
        }
    }

    pub fn lock_thread(&mut self, thread_id: &str) -> Result<(), GuardDeferReason> {
        if let Some(guard) = &mut self.0 {
            guard.lock_thread(thread_id)?;
        }
        Ok(())
    }
}

fn acquire_coordination_lock(home: &Path) -> Result<RetentionMaintenanceLock, GuardDeferReason> {
    let home = canonical_local_directory(home)
        .map_err(|err| GuardDeferReason::UnsupportedEnvironment(err.to_string()))?;
    let coordination = open_coordination_file(&home)?;
    coordination
        .try_lock()
        .map_err(|err| GuardDeferReason::WriterLockBusy(format!("{COORDINATION_FILE}: {err}")))?;
    Ok(RetentionMaintenanceLock {
        threads: HashMap::new(),
        _coordination: coordination,
        directory: home.join(LOCK_DIRECTORY),
    })
}

impl RetentionMaintenanceLock {
    fn lock_thread(&mut self, thread_id: &str) -> Result<(), GuardDeferReason> {
        if self.threads.contains_key(thread_id) {
            return Ok(());
        }
        validate_thread_id(thread_id)?;
        let path = self.directory.join(format!("{thread_id}.lock"));
        match fs::symlink_metadata(&path) {
            // 原生写入者要先拿协调锁才能创建线程锁。不存在时不用创建占位文件。
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(GuardDeferReason::WriterLockBusy(err.to_string())),
            Ok(_) => {}
        }
        let thread = open_lock_file(&path)
            .map_err(|err| GuardDeferReason::WriterLockBusy(err.to_string()))?;
        thread
            .try_lock()
            .map_err(|err| GuardDeferReason::WriterLockBusy(err.to_string()))?;
        self.threads.insert(thread_id.into(), thread);
        Ok(())
    }
}

fn validate_thread_id(thread_id: &str) -> Result<(), GuardDeferReason> {
    if thread_id.is_empty()
        || thread_id.len() > 128
        || !thread_id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
        || is_windows_device_name(thread_id)
        || uuid::Uuid::parse_str(thread_id).is_ok_and(|id| id.to_string() != thread_id)
    {
        return Err(GuardDeferReason::UnsupportedEnvironment(
            "invalid thread lock name".into(),
        ));
    }

    Ok(())
}

fn is_windows_device_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    matches!(name.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || name
            .strip_prefix("COM")
            .or_else(|| name.strip_prefix("LPT"))
            .is_some_and(|suffix| suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit())
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    let check = |metadata: &Metadata| {
        if !metadata.is_file() || metadata_is_link(metadata) {
            return Err(io::Error::other("not a regular native writer lock file"));
        }
        Ok(())
    };
    check(&fs::symlink_metadata(path)?)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    check(&metadata)?;
    #[cfg(unix)]
    let links = {
        use std::os::unix::fs::MetadataExt;
        metadata.nlink()
    };
    #[cfg(windows)]
    let links = {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
            .map_err(io::Error::other)?;
        info.nNumberOfLinks
    };
    #[cfg(any(windows, unix))]
    if links != 1 {
        return Err(io::Error::other("aliased native writer lock file"));
    }
    Ok(file)
}

/// 调用方必须提供当前进程的协作任务探针；探针出错时也延期。
pub fn check_global_codex_idle(
    codex_home: &Path,
    in_process_tasks_active: impl FnOnce() -> anyhow::Result<bool>,
) -> Result<(), GuardDeferReason> {
    canonical_local_directory(codex_home)
        .map_err(|err| GuardDeferReason::UnsupportedEnvironment(err.to_string()))?;
    check_activity(
        checked_process_snapshot,
        || {
            crate::gateway::activity::snapshot()
                .agents
                .iter()
                .any(|agent| !agent.in_flight.is_empty())
        },
        in_process_tasks_active,
    )
}

fn check_activity(
    processes: impl FnOnce() -> anyhow::Result<Vec<ProcessSnapshotEntry>>,
    gateway_active: impl FnOnce() -> bool,
    in_process_tasks_active: impl FnOnce() -> anyhow::Result<bool>,
) -> Result<(), GuardDeferReason> {
    let processes =
        processes().map_err(|err| GuardDeferReason::ProcessEnumerationFailed(err.to_string()))?;
    for process in processes {
        let name = process
            .executable
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        if cfg!(windows) && matches!(name, "wsl" | "wslhost" | "wslrelay" | "vmmemwsl") {
            return Err(GuardDeferReason::UnsupportedEnvironment(
                "WSL process is active".into(),
            ));
        }
        if matches!(
            name,
            "codex" | "chatgpt" | "app-server" | "codexcli" | "codexdesktop"
        ) || name.starts_with("codex ")
            || name.starts_with("chatgpt ")
            || name.starts_with("chatgpt-")
            || (name.starts_with("codex-") && !name.starts_with("codex-plus"))
            || name.starts_with("codex_")
        {
            return Err(GuardDeferReason::ClientProcessBusy(format!(
                "PID {}",
                process.process_id
            )));
        }
    }
    if gateway_active() {
        return Err(GuardDeferReason::GatewayActive("in-flight request".into()));
    }
    match in_process_tasks_active() {
        Ok(false) => Ok(()),
        Ok(true) => Err(GuardDeferReason::InProcessTaskActive(
            "collaboration task".into(),
        )),
        Err(err) => Err(GuardDeferReason::InProcessTaskActive(err.to_string())),
    }
}

pub(crate) fn metadata_is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

pub(crate) fn validate_local_directory(path: &Path) -> anyhow::Result<()> {
    ensure!(
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir),
        "expected an absolute native directory"
    );
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::path::Prefix;
        use windows::Win32::Storage::FileSystem::GetDriveTypeW;
        use windows::core::PCWSTR;

        let Some(Component::Prefix(prefix)) = path.components().next() else {
            anyhow::bail!("missing local drive prefix");
        };
        ensure!(
            matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
            "UNC, WSL and device paths are unsupported"
        );
        let root = prefix
            .as_os_str()
            .encode_wide()
            .chain([b'\\' as u16, 0])
            .collect::<Vec<_>>();
        const DRIVE_FIXED: u32 = 3;
        ensure!(
            unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_FIXED,
            "not a fixed local drive"
        );
    }
    #[cfg(target_os = "linux")]
    {
        let version = fs::read_to_string("/proc/sys/kernel/osrelease")?;
        ensure!(
            !version.to_ascii_lowercase().contains("microsoft")
                && std::env::var_os("WSL_INTEROP").is_none()
                && std::env::var_os("WSL_DISTRO_NAME").is_none(),
            "WSL is unsupported"
        );
    }
    for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let metadata = fs::symlink_metadata(ancestor)
            .with_context(|| format!("cannot inspect directory {}", ancestor.display()))?;
        ensure!(
            metadata.is_dir() && !metadata_is_link(&metadata),
            "linked or non-directory path: {}",
            ancestor.display()
        );
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
        if unsafe { libc::statfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let info = unsafe { info.assume_init() };
        // ext, XFS, Btrfs, tmpfs and ZFS; defer on unknown or remote filesystems.
        #[cfg(target_os = "linux")]
        ensure!(
            matches!(
                info.f_type as u32,
                0xef53 | 0x58465342 | 0x9123683e | 0x01021994 | 0x2fc12fc1
            ),
            "filesystem does not have verified local lock coverage"
        );
        #[cfg(target_os = "macos")]
        ensure!(
            info.f_flags & libc::MNT_LOCAL as u32 != 0,
            "network filesystem is unsupported"
        );
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    anyhow::bail!("native filesystem validation is unsupported on this platform");
    Ok(())
}

/// 将 CODEX_HOME 这类用户配置的入口解析为真实目录，再执行本地文件系统校验。
///
/// Windows 上用户常把 `%USERPROFILE%\\.codex` 保留为 NTFS junction，并把实际目录
/// 放到另一块固定磁盘。入口本身是受信任的路径锚点，解析后再检查整条真实祖先链，
/// 这样不会放行实际目录内部的链接或重解析点。
pub(crate) fn canonical_local_directory(path: &Path) -> anyhow::Result<PathBuf> {
    ensure!(
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir),
        "expected an absolute native directory"
    );
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("cannot resolve native directory {}", path.display()))?;
    let canonical = crate::paths::strip_verbatim_prefix(&canonical);
    validate_local_directory(&canonical)?;
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(dir.path()).unwrap();
        (dir, home)
    }

    #[cfg(unix)]
    #[test]
    fn linked_codex_home_is_resolved_before_retention_validation() {
        let temp = tempfile::tempdir().unwrap();
        let moved = temp.path().join("moved");
        fs::create_dir(&moved).unwrap();
        let target = fs::canonicalize(&moved).unwrap();
        let link = temp.path().join("codex");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let resolved = canonical_local_directory(&link).unwrap();
        assert_eq!(resolved, target);

        let lock_dir = target.join(LOCK_DIRECTORY);
        fs::create_dir(&lock_dir).unwrap();
        File::create(lock_dir.join(COORDINATION_FILE)).unwrap();
        assert_eq!(
            native_writer_lock_protocol_status(&link),
            NativeWriterLockProtocolStatus::Verified
        );
        let guard = acquire_retention_maintenance_lock(&link, "thread-1").unwrap();
        drop(guard);
    }

    fn native_lock_dir(home: &Path) -> std::path::PathBuf {
        let directory = home.join("thread-writer-locks");
        fs::create_dir(&directory).unwrap();
        File::create(directory.join(".coordination.lock")).unwrap();
        directory
    }

    #[test]
    fn batch_writer_locks_keep_idle_threads_reserved_and_defer_busy_threads() {
        let (_dir, home) = fixture();
        SessionWriterLocks::acquire(&home)
            .unwrap()
            .lock_thread("old")
            .unwrap();
        let directory = native_lock_dir(&home);
        let busy = File::create(directory.join("busy.lock")).unwrap();
        busy.try_lock().unwrap();
        let idle = File::create(directory.join("idle.lock")).unwrap();
        let other = File::create(directory.join("other.lock")).unwrap();
        let mut locks = SessionWriterLocks::acquire(&home).unwrap();
        locks.lock_thread("idle").unwrap();
        locks.lock_thread("idle").unwrap();
        assert!(locks.lock_thread("busy").is_err());
        locks.lock_thread("other").unwrap();
        assert!(idle.try_lock().is_err());
        assert!(other.try_lock().is_err());
        assert!(SessionWriterLocks::acquire(&home).is_err());
        drop(locks);
        idle.try_lock().unwrap();
        other.try_lock().unwrap();
        fs::remove_file(directory.join(COORDINATION_FILE)).unwrap();
        assert!(SessionWriterLocks::acquire(&home).is_err());
    }

    #[test]
    fn active_writer_vetoes_maintenance_when_coordination_is_free() {
        let (_dir, home) = fixture();
        let directory = native_lock_dir(&home);
        let writer = File::create(directory.join("thread-1.lock")).unwrap();
        writer.try_lock().unwrap();
        assert!(matches!(
            acquire_retention_maintenance_lock(&home, "thread-1"),
            Err(GuardDeferReason::WriterLockBusy(_))
        ));
        assert!(
            open_lock_file(&directory.join(".coordination.lock"))
                .unwrap()
                .try_lock()
                .is_ok()
        );
    }

    #[test]
    fn missing_coordination_file_never_bootstraps_the_protocol() {
        let (_dir, home) = fixture();
        let lock_dir = home.join("thread-writer-locks");
        assert!(matches!(
            native_writer_lock_protocol_status(&home),
            NativeWriterLockProtocolStatus::Unverified(_)
        ));
        assert!(matches!(
            acquire_retention_maintenance_lock(&home, "thread-1"),
            Err(GuardDeferReason::WriterProtocolUnverified(_))
        ));
        assert!(!lock_dir.exists());
        fs::create_dir(&lock_dir).unwrap();
        assert!(matches!(
            acquire_retention_maintenance_lock(&home, "thread-1"),
            Err(GuardDeferReason::WriterProtocolUnverified(_))
        ));
        assert!(!lock_dir.join(".coordination.lock").exists());
    }

    #[test]
    fn maintenance_holds_both_native_locks_until_drop() {
        let (_dir, home) = fixture();
        let directory = native_lock_dir(&home);
        let thread_path = directory.join("thread-1.lock");
        File::create(&thread_path).unwrap();
        assert_eq!(
            native_writer_lock_protocol_status(&home),
            NativeWriterLockProtocolStatus::Verified
        );
        let guard = acquire_retention_maintenance_lock(&home, "thread-1").unwrap();
        let coordination = open_lock_file(&directory.join(".coordination.lock")).unwrap();
        let thread = open_lock_file(&thread_path).unwrap();
        assert!(matches!(
            coordination.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        assert!(matches!(
            thread.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        coordination.try_lock().unwrap();
        thread.try_lock().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inherited_descriptor_does_not_extend_maintenance() {
        let (_dir, home) = fixture();
        let directory = native_lock_dir(&home);
        File::create(directory.join("thread-1.lock")).unwrap();
        let guard = acquire_retention_maintenance_lock(&home, "thread-1").unwrap();
        // 模拟另一个线程创建子进程时短暂持有同一打开文件的副本。
        let inherited_coordination = guard._coordination.try_clone().unwrap();
        let inherited_thread = guard.threads["thread-1"].try_clone().unwrap();
        assert!(acquire_retention_maintenance_lock(&home, "thread-1").is_err());
        drop(guard);
        let next = acquire_retention_maintenance_lock(&home, "thread-1").unwrap();
        drop((inherited_coordination, inherited_thread));
        assert!(acquire_retention_maintenance_lock(&home, "thread-1").is_err());
        drop(next);
    }

    #[test]
    fn missing_thread_lock_is_covered_without_creating_a_file() {
        let (_dir, home) = fixture();
        let directory = native_lock_dir(&home);
        let guard = acquire_retention_maintenance_lock(&home, "thread-1").unwrap();
        assert!(!directory.join("thread-1.lock").exists());
        let coordination = open_lock_file(&directory.join(".coordination.lock")).unwrap();
        assert!(matches!(
            coordination.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        coordination.try_lock().unwrap();
    }

    #[test]
    fn unexpected_lock_types_and_unsafe_thread_ids_are_rejected() {
        let (_dir, home) = fixture();
        let directory = native_lock_dir(&home);
        fs::create_dir(directory.join("thread-1.lock")).unwrap();
        assert!(matches!(
            acquire_retention_maintenance_lock(&home, "thread-1"),
            Err(GuardDeferReason::WriterLockBusy(_))
        ));
        for id in [
            ".coordination",
            "../elsewhere",
            "C:alternate",
            "NUL",
            "01924AA3-C9E8-7222-8333-0123456789AB",
        ] {
            assert!(matches!(
                acquire_retention_maintenance_lock(&home, id),
                Err(GuardDeferReason::UnsupportedEnvironment(_))
            ));
        }
    }

    #[test]
    fn hard_link_is_not_evidence_of_the_native_protocol() {
        let (_dir, home) = fixture();
        fs::create_dir(home.join("thread-writer-locks")).unwrap();
        let unrelated = home.join("unrelated");
        File::create(&unrelated).unwrap();
        fs::hard_link(
            &unrelated,
            home.join("thread-writer-locks/.coordination.lock"),
        )
        .unwrap();
        assert!(matches!(
            acquire_retention_maintenance_lock(&home, "thread-1"),
            Err(GuardDeferReason::WriterProtocolUnverified(_))
        ));
    }

    #[test]
    fn linux_process_visibility_rejects_hidden_or_incomplete_proc_mounts() {
        let normal = "40 32 0:5 / /proc rw,nosuid - proc proc rw";
        assert!(crate::watcher::check_linux_proc_visibility(normal).is_ok());
        for mounts in [
            String::new(),
            format!("{normal},hidepid=2"),
            normal.replace(" / /proc ", " /123 /proc "),
            format!("{normal}\n{normal}"),
        ] {
            assert!(crate::watcher::check_linux_proc_visibility(&mounts).is_err());
        }
    }

    #[test]
    fn all_native_client_roles_veto_idle() {
        for executable in [
            "Codex.exe",
            "codex.exe",
            "/usr/bin/codex",
            "codex exec resume",
            "codex app-server",
            "app-server.exe",
            "codex-x86_64-pc-windows-msvc.exe",
            "/Applications/Codex.app/Contents/MacOS/Codex",
            "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT",
        ] {
            assert!(
                matches!(
                    check_activity(
                        || Ok(vec![ProcessSnapshotEntry {
                            process_id: 42,
                            executable: executable.into()
                        }]),
                        || false,
                        || Ok(false),
                    ),
                    Err(GuardDeferReason::ClientProcessBusy(_))
                ),
                "{executable}"
            );
        }
    }

    #[test]
    fn idle_vetoes_probe_failure_gateway_and_collaboration() {
        assert!(matches!(
            check_activity(|| anyhow::bail!("snapshot failed"), || false, || Ok(false)),
            Err(GuardDeferReason::ProcessEnumerationFailed(_))
        ));
        assert!(matches!(
            check_activity(|| Ok(vec![]), || true, || Ok(false)),
            Err(GuardDeferReason::GatewayActive(_))
        ));
        for active in [Ok(true), Err(anyhow::anyhow!("unknown state"))] {
            assert!(matches!(
                check_activity(|| Ok(vec![]), || false, || active),
                Err(GuardDeferReason::InProcessTaskActive(_))
            ));
        }
        assert!(check_activity(|| Ok(vec![]), || false, || Ok(false)).is_ok());
    }

    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    #[test]
    fn strict_snapshot_returns_the_current_process() {
        assert!(
            checked_process_snapshot()
                .unwrap()
                .iter()
                .any(|process| process.process_id == std::process::id())
        );
    }

    #[cfg(windows)]
    #[test]
    fn unc_home_is_rejected_before_process_or_network_probes() {
        assert!(matches!(
            check_global_codex_idle(
                Path::new(r"\\wsl.localhost\Ubuntu\.codex"),
                || unreachable!()
            ),
            Err(GuardDeferReason::UnsupportedEnvironment(_))
        ));
    }
}
