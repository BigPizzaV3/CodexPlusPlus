//! 只绑定本次启动的 CLI；不按进程名寻找或停止现有桌面实例。

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::System::JobObjects::{
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
};

pub(super) struct OwnedJob(OwnedHandle);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
    fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, size: u32)
    -> i32;
}

impl OwnedJob {
    pub(super) fn attach(child: &tokio::process::Child) -> std::io::Result<Self> {
        let pid = child
            .id()
            .ok_or_else(|| std::io::Error::other("CLI 已退出"))?;
        // SAFETY: null attributes/name create a private unnamed job.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW returned a new owned handle.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(job) });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // Also clean up if the host process crashes and cannot execute Drop.
        // SAFETY: `job.0` is a valid live job handle, info class 9 is
        // `JobObjectExtendedLimitInformation`, and `&limits` has matching layout and byte size.
        if unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
                9,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        // PROCESS_SET_QUOTA | PROCESS_TERMINATE: the rights required for job assignment.
        // SAFETY: Pure Win32 syscall taking only integer flags and `pid`; returned handle is
        // checked for null before wrapping in `OwnedHandle`.
        let process = unsafe { OpenProcess(0x0100 | 0x0001, 0, pid) };
        if process.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: OpenProcess returned a new owned handle for this child PID.
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        // SAFETY: Both `job.0` and `process` are live `OwnedHandle`s for the duration of this call.
        if unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), process.as_raw_handle()) } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }

    /// 试运行以 CREATE_SUSPENDED 启动，只在作业绑定完成后恢复其主线程，
    /// 避免 cmd 在绑定前就派生出作业之外的进程。
    pub(super) fn resume_suspended(&self, child: &tokio::process::Child) -> anyhow::Result<()> {
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows::Win32::System::Threading::{
            GetProcessIdOfThread, OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION,
            THREAD_SUSPEND_RESUME,
        };
        let pid = child
            .id()
            .ok_or_else(|| std::io::Error::other("试运行进程已退出"))?;
        // SAFETY: 只读线程快照，句柄各由一个 OwnedHandle 回收。恢复前再次核对线程归属。
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)?;
            let _snapshot = OwnedHandle::from_raw_handle(snapshot.0);
            let mut entry = THREADENTRY32 {
                dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            Thread32First(snapshot, &mut entry)?;
            while entry.th32OwnerProcessID != pid {
                Thread32Next(snapshot, &mut entry)?;
            }
            let thread = OpenThread(
                THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                false,
                entry.th32ThreadID,
            )?;
            let _thread = OwnedHandle::from_raw_handle(thread.0);
            anyhow::ensure!(GetProcessIdOfThread(thread) == pid, "试运行线程归属已变化");
            anyhow::ensure!(ResumeThread(thread) == 1, "无法恢复试运行进程");
        }
        Ok(())
    }

    pub(super) fn terminate(&self) -> std::io::Result<()> {
        // SAFETY: this job contains only our CLI and descendants, never a desktop process.
        if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for OwnedJob {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}
