#[cfg(windows)]
use std::ffi::{OsStr, OsString};
#[cfg(windows)]
use std::iter::once;
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use anyhow::Context;
#[cfg(windows)]
use windows::Win32::Foundation::{
    BOOL, CloseHandle, FILETIME, HANDLE, HWND, LPARAM, MAX_PATH, WPARAM,
};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistFile,
};
#[cfg(windows)]
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
#[cfg(windows)]
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_EXPAND_SZ, REG_SZ,
    RRF_RT_REG_DWORD, RegCloseKey, RegCreateKeyW, RegDeleteKeyW, RegDeleteValueW, RegEnumValueW,
    RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, PROCESS_VM_READ, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject,
};
#[cfg(windows)]
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    ShellExecuteW, ShellLink,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetWindowLongPtrW, GetWindowLongW,
    GetWindowTextLengthW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE, SW_SHOW,
    SetForegroundWindow, SetWindowLongW, ShowWindow, WS_CLIPCHILDREN, WS_EX_APPWINDOW,
    WS_EX_TOOLWINDOW,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
#[cfg(windows)]
use windows::core::{Interface, PCWSTR, PWSTR};

/// 请求归属 `process_id` 的可见主窗口关闭（`WM_CLOSE`）。
///
/// 为什么需要它：Windows 上没有 AppleEvent `quit` 的等价物，而
/// `taskkill /T`（不带 `/F`）对 GUI 应用**不生效**——本机 Windows 11 实测 11 个
/// ChatGPT 进程一个都没退，静默失败比报错更糟。`/F` 则是 `TerminateProcess`，
/// 不给应用保存机会。`WM_CLOSE` 才是「像用户点关闭按钮一样」的路径：
/// Electron 能走完 `before-quit` / `will-quit`，把内存态落盘。
///
/// 返回是否成功投递。投递成功不等于应用会退出，调用方仍需轮询确认。
#[cfg(windows)]
pub fn request_process_close(process_id: u32) -> bool {
    let Some(hwnd) = visible_window_for_process(process_id) else {
        return false;
    };
    // SAFETY: hwnd 来自 EnumWindows 且已确认属于该进程；WM_CLOSE 无附加参数。
    unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok()
}

/// 结束一个进程树。
///
/// `force = false` 时**只**走 `WM_CLOSE`（不调用 taskkill）：`taskkill /T` 对 GUI
/// 应用无效，混在一起只会让「优雅退出」变成静默失败。`force = true` 才用
/// `taskkill /F /T` 兜底。
#[cfg(windows)]
pub fn close_process_tree(process_id: u32, force: bool) -> bool {
    if !force {
        return request_process_close(process_id);
    }
    use std::os::windows::process::CommandExt;
    // taskkill 是控制台程序，不加 CREATE_NO_WINDOW 会从 GUI 进程里闪出黑色终端。
    let output = std::process::Command::new("taskkill")
        .args(["/PID", process_id.to_string().as_str(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    matches!(output, Ok(output) if output.status.success())
}

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x08000000;

/// 当前进程是否以提权（管理员 / 高完整性令牌）运行。
///
/// 启动器用它守卫 MSIX 打包应用激活：Windows 不允许提权进程激活打包应用，
/// 该场景必须明确失败，不能静默回退到按路径启动（issue #2351）。
#[cfg(windows)]
pub fn current_process_is_elevated() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

#[cfg(not(windows))]
pub fn current_process_is_elevated() -> bool {
    false
}

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsProcessInfo {
    pub process_id: u32,
    pub parent_process_id: u32,
    pub exe_file: String,
    pub executable_path: Option<PathBuf>,
}

#[cfg(windows)]
pub struct ComApartment;

#[cfg(windows)]
impl ComApartment {
    pub fn init() -> windows::core::Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self)
    }
}

#[cfg(windows)]
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutSpec {
    pub path: PathBuf,
    pub target: PathBuf,
    pub arguments: String,
    pub working_directory: Option<PathBuf>,
    pub description: String,
    pub icon: Option<PathBuf>,
    pub show_minimized: bool,
}

#[cfg(windows)]
pub fn create_shortcut(spec: &ShortcutSpec) -> anyhow::Result<()> {
    if let Some(parent) = spec.path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _com = ComApartment::init().context("初始化 COM 失败")?;
    unsafe {
        let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .context("创建 ShellLink COM 对象失败")?;
        shell_link
            .SetPath(PCWSTR(wide_null(spec.target.as_os_str()).as_ptr()))
            .context("设置快捷方式目标失败")?;
        shell_link
            .SetArguments(PCWSTR(wide_null(spec.arguments.as_str()).as_ptr()))
            .context("设置快捷方式参数失败")?;
        if let Some(working_directory) = &spec.working_directory {
            shell_link
                .SetWorkingDirectory(PCWSTR(wide_null(working_directory.as_os_str()).as_ptr()))
                .context("设置快捷方式工作目录失败")?;
        }
        shell_link
            .SetDescription(PCWSTR(wide_null(spec.description.as_str()).as_ptr()))
            .context("设置快捷方式描述失败")?;
        if let Some(icon) = &spec.icon {
            shell_link
                .SetIconLocation(PCWSTR(wide_null(icon.as_os_str()).as_ptr()), 0)
                .context("设置快捷方式图标失败")?;
        }
        if spec.show_minimized {
            shell_link
                .SetShowCmd(SW_SHOWMINNOACTIVE)
                .context("设置快捷方式窗口模式失败")?;
        }
        let persist_file: IPersistFile = shell_link.cast().context("获取 IPersistFile 失败")?;
        persist_file
            .Save(PCWSTR(wide_null(spec.path.as_os_str()).as_ptr()), true)
            .context("保存快捷方式失败")?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn desktop_dir() -> Option<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None).ok()?;
        let value = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.as_ptr().cast()));
        value
    }
}

#[cfg(windows)]
pub fn open_url(url: &str) -> anyhow::Result<()> {
    let operation = wide_null("open");
    let file = wide_null(url);
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWMINNOACTIVE,
        )
    };
    let code = result.0 as isize;
    if code > 32 {
        return Ok(());
    }
    // ShellExecuteW 在目标 URL 没有默认浏览器关联、或默认处理程序失效时返回
    // <=32（31 = SE_ERR_NOASSOC）。直接把这串数字抛给用户既看不懂也无法处理
    // （#2101）。退回 explorer.exe 打开，它走独立的外壳解析路径，能覆盖
    // 「默认浏览器已卸载/关联损坏」的常见场景。
    match std::process::Command::new("explorer.exe").arg(url).spawn() {
        Ok(_) => Ok(()),
        Err(fallback_error) => {
            anyhow::bail!(
                "无法打开链接（ShellExecuteW={code}）：{fallback_error}。请在系统设置中为 http/https 选择默认浏览器后重试"
            )
        }
    }
}

/// 校验 MSIX AUMID 形状（`<PackageFamilyName>!<AppId>`）并限制字符集，
/// 防止拼装 `shell:AppsFolder\<AUMID>` 时出现路径穿越、空白或外壳元字符注入。
pub fn validate_msix_aumid_for_shell_activation(aumid: &str) -> anyhow::Result<&str> {
    let trimmed = aumid.trim();
    anyhow::ensure!(
        trimmed == aumid && !aumid.is_empty(),
        "MSIX AUMID 不能为空或包含首尾空白"
    );
    let Some((family, app_id)) = aumid.split_once('!') else {
        anyhow::bail!("MSIX AUMID 缺少 `!` 分隔符");
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && !part.contains("..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    anyhow::ensure!(
        valid_part(family) && valid_part(app_id),
        "MSIX AUMID 包含非法字符"
    );
    Ok(aumid)
}

/// 构造 `shell:AppsFolder\<AUMID>` 激活目标（仅接受通过严格白名单校验的 AUMID）。
pub fn build_shell_apps_folder_target(aumid: &str) -> anyhow::Result<String> {
    let validated = validate_msix_aumid_for_shell_activation(aumid)?;
    Ok(format!("shell:AppsFolder\\{validated}"))
}

/// 检查指定 PID 的进程令牌是否处于提权状态（`TokenElevation`）。
#[cfg(windows)]
fn process_token_is_elevated(process_id: u32) -> anyhow::Result<bool> {
    use std::os::windows::io::FromRawHandle;
    anyhow::ensure!(process_id != 0, "无效的进程 PID");
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }
        .context("无法打开桌面外壳进程句柄")?;
    anyhow::ensure!(!handle.is_invalid(), "桌面外壳进程句柄无效");
    let _process_guard = HandleGuard(handle);
    let mut token = HANDLE::default();
    anyhow::ensure!(
        unsafe { OpenProcessToken(handle, 0x0008, &mut token) } != 0,
        "无法打开桌面外壳进程令牌：{}",
        std::io::Error::last_os_error()
    );
    let _token_guard = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(token.0) };
    // TokenElevation = 20，结构为单个 DWORD（TokenIsElevated）。
    let mut is_elevated = 0_u32;
    let mut returned = 0_u32;
    anyhow::ensure!(
        unsafe {
            GetTokenInformation(
                token,
                20,
                (&mut is_elevated as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
                &mut returned,
            )
        } != 0
            && returned as usize == std::mem::size_of::<u32>(),
        "无法读取桌面外壳进程提权状态：{}",
        std::io::Error::last_os_error()
    );
    Ok(is_elevated != 0)
}

/// 确认当前会话的桌面外壳（`explorer.exe`）存在且处于普通（非提权）权限。
///
/// 在内置 Administrator 或关闭 UAC 的系统上，桌面 `explorer.exe` 自身也处于提权态，
/// 委托给它同样无法激活 Store / MSIX 应用；此时必须明确返回错误以保留准确诊断。
#[cfg(windows)]
fn ensure_non_elevated_desktop_shell() -> anyhow::Result<u32> {
    use windows::Win32::UI::WindowsAndMessaging::GetShellWindow;
    let hwnd = unsafe { GetShellWindow() };
    anyhow::ensure!(
        !hwnd.is_invalid(),
        "当前会话没有可用的桌面外壳窗口（explorer.exe 未运行）"
    );
    let mut pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    anyhow::ensure!(pid != 0, "无法确定桌面外壳进程 PID");
    if let Some(image_path) = query_process_image_path(pid) {
        let is_explorer = image_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe"));
        anyhow::ensure!(is_explorer, "桌面外壳进程不是 explorer.exe，已拒绝委托激活");
    }
    let desktop_elevated = process_token_is_elevated(pid)?;
    anyhow::ensure!(
        !desktop_elevated,
        "桌面外壳（explorer.exe）同样处于管理员权限，无法以普通权限委托激活 Store 应用"
    );
    Ok(pid)
}

#[cfg(windows)]
fn resolve_system_explorer_path() -> PathBuf {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .map(|root| root.join("explorer.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("explorer.exe"))
}

/// 通过标准 Windows 桌面外壳自动化接口（`IShellWindows` → `SWC_DESKTOP` →
/// `IShellDispatch2::ShellExecute`）向已运行的普通权限 `explorer.exe` 委托打开目标。
#[cfg(windows)]
fn shell_execute_via_desktop_com(target: &str) -> anyhow::Result<()> {
    use windows::Win32::System::Com::{CLSCTX_ALL, IDispatch, IServiceProvider};
    use windows::Win32::UI::Shell::{
        IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellView, IShellWindows,
        SID_STopLevelBrowser, SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH, ShellWindows,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{BSTR, VARIANT};

    struct CoUninitGuard(bool);
    impl Drop for CoUninitGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    unsafe {
        let coinit = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let should_uninitialize = coinit.is_ok();
        coinit
            .ok()
            .or_else(|error| {
                const RPC_E_CHANGED_MODE: i32 = -2147417850;
                if error.code().0 == RPC_E_CHANGED_MODE {
                    Ok(())
                } else {
                    Err(error)
                }
            })
            .context("初始化桌面外壳委托 COM 套件失败")?;
        let _co_guard = CoUninitGuard(should_uninitialize);

        let shell_windows: IShellWindows =
            CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)
                .context("创建 ShellWindows COM 实例失败")?;
        let empty = VARIANT::default();
        // CSIDL_DESKTOP = 0（与 Raymond Chen 公开示例一致）。
        let desktop_location = VARIANT::from(0_i32);
        let mut hwnd = 0_i32;
        let desktop_dispatch: IDispatch = shell_windows
            .FindWindowSW(&desktop_location, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)
            .context("查询桌面外壳窗口（SWC_DESKTOP）失败")?;
        let service_provider: IServiceProvider = desktop_dispatch
            .cast()
            .context("获取桌面外壳 IServiceProvider 失败")?;
        let shell_browser: IShellBrowser = service_provider
            .QueryService(&SID_STopLevelBrowser)
            .context("获取桌面外壳 IShellBrowser 失败")?;
        let shell_view: IShellView = shell_browser
            .QueryActiveShellView()
            .context("获取桌面活动视图失败")?;
        let background: IDispatch = shell_view
            .GetItemObject(SVGIO_BACKGROUND)
            .context("获取桌面背景对象失败")?;
        let folder_view: IShellFolderViewDual = background
            .cast()
            .context("获取桌面 IShellFolderViewDual 失败")?;
        let app_dispatch: IDispatch = folder_view
            .Application()
            .context("获取桌面 Shell Application 失败")?;
        let shell_dispatch: IShellDispatch2 = app_dispatch
            .cast()
            .context("获取桌面 IShellDispatch2 失败")?;

        let file = BSTR::from(target);
        let operation = VARIANT::from("open");
        let show = VARIANT::from(SW_SHOWNORMAL.0);
        shell_dispatch
            .ShellExecute(&file, &empty, &empty, &operation, &show)
            .context("桌面外壳 IShellDispatch2::ShellExecute 执行失败")?;
    }
    Ok(())
}

/// 在当前进程处于管理员提权态时，向普通权限桌面外壳（`explorer.exe`）委托激活
/// 指定已注册 MSIX / Store 应用（`shell:AppsFolder\<AUMID>`）。
///
/// 不绕过 Windows 权限边界、不经 `cmd.exe` 解析参数；若桌面外壳本身亦为提权态或委托失败，
/// 如实返回错误以便上层输出准确诊断。
#[cfg(windows)]
pub fn activate_packaged_app_via_desktop_shell(app_user_model_id: &str) -> anyhow::Result<()> {
    let target = build_shell_apps_folder_target(app_user_model_id)?;
    let _desktop_pid = ensure_non_elevated_desktop_shell()?;
    match shell_execute_via_desktop_com(&target) {
        Ok(()) => Ok(()),
        Err(com_error) => {
            // 已核验桌面 explorer.exe 处于普通权限；若 COM 自动化偶发不可用，
            // 退回直接以单参数启动 %SystemRoot%\explorer.exe，由单实例桌面外壳接管激活。
            use std::os::windows::process::CommandExt;
            std::process::Command::new(resolve_system_explorer_path())
                .creation_flags(CREATE_NO_WINDOW)
                .arg(&target)
                .spawn()
                .with_context(|| {
                    format!("桌面外壳 COM 委托失败（{com_error}），且回退 explorer.exe 失败")
                })?;
            Ok(())
        }
    }
}

#[cfg(windows)]
pub fn set_current_user_string_value(subkey: &str, name: &str, value: &str) -> anyhow::Result<()> {
    with_created_current_user_key(subkey, |key| {
        let value = wide_null(value);
        let bytes = slice_as_u8(&value);
        unsafe {
            RegSetValueExW(
                key,
                PCWSTR(wide_null(name).as_ptr()),
                0,
                REG_SZ,
                Some(bytes),
            )
        }
        .ok()
        .with_context(|| format!("写入注册表值 {subkey}\\{name} 失败"))
    })
}

#[cfg(windows)]
pub fn delete_current_user_value(subkey: &str, name: &str) -> anyhow::Result<()> {
    let subkey = wide_null(subkey);
    let name = wide_null(name);
    let mut key = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut key,
        )
    }
    .is_err()
    {
        return Ok(());
    }
    let _guard = RegistryKeyGuard(key);
    unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) }
        .ok()
        .or_else(|_| Ok(()))
}

#[cfg(windows)]
pub fn read_current_user_string_values(
    subkey: &str,
) -> anyhow::Result<Vec<(String, Option<String>)>> {
    read_registry_string_values(HKEY_CURRENT_USER, subkey)
}

#[cfg(windows)]
pub fn read_local_machine_string_values(
    subkey: &str,
) -> anyhow::Result<Vec<(String, Option<String>)>> {
    read_registry_string_values(HKEY_LOCAL_MACHINE, subkey)
}

#[cfg(windows)]
fn read_registry_string_values(
    root: HKEY,
    subkey: &str,
) -> anyhow::Result<Vec<(String, Option<String>)>> {
    let subkey = wide_null(subkey);
    let mut key = HKEY::default();
    if unsafe { RegOpenKeyExW(root, PCWSTR(subkey.as_ptr()), 0, KEY_READ, &mut key) }.is_err() {
        return Ok(Vec::new());
    }
    let _guard = RegistryKeyGuard(key);
    let mut values = Vec::new();
    for index in 0.. {
        let mut name = vec![0u16; 256];
        let mut name_len = name.len() as u32;
        let mut value_type = 0u32;
        let mut data = vec![0u8; 8192];
        let mut data_len = data.len() as u32;
        let result = unsafe {
            RegEnumValueW(
                key,
                index,
                PWSTR(name.as_mut_ptr()),
                &mut name_len,
                None,
                Some(&mut value_type),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if result.is_err() {
            break;
        }
        let name = OsString::from_wide(&name[..name_len as usize])
            .to_string_lossy()
            .to_string();
        let value = if value_type == REG_SZ.0 || value_type == REG_EXPAND_SZ.0 {
            let units = unsafe {
                std::slice::from_raw_parts(
                    data.as_ptr().cast::<u16>(),
                    (data_len as usize).div_ceil(2),
                )
            };
            let len = units.iter().position(|ch| *ch == 0).unwrap_or(units.len());
            Some(
                OsString::from_wide(&units[..len])
                    .to_string_lossy()
                    .to_string(),
            )
        } else {
            None
        };
        values.push((name, value));
    }
    Ok(values)
}

#[cfg(windows)]
pub fn delete_current_user_key(subkey: &str) -> anyhow::Result<()> {
    let subkey = wide_null(subkey);
    unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr())) }
        .ok()
        .or_else(|_| Ok(()))
}

#[cfg(windows)]
pub fn enumerate_processes() -> Vec<WindowsProcessInfo> {
    enumerate_processes_matching(|_| true)
}

/// 枚举 Windows 进程，但只对进程文件名命中 `match_exe` 的条目调用 `OpenProcess` /
/// `QueryFullProcessImageNameW`（#3623：高频检查单个应用是否在跑时，避免扫全系统 200+ 进程路径）。
#[cfg(windows)]
pub fn enumerate_processes_matching<F>(match_exe: F) -> Vec<WindowsProcessInfo>
where
    F: Fn(&str) -> bool,
{
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    if snapshot.is_invalid() {
        return Vec::new();
    }
    let _guard = HandleGuard(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut processes = Vec::new();
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_err() {
        return Vec::new();
    }
    loop {
        let exe_file = nul_terminated_wide_to_string(&entry.szExeFile);
        if match_exe(&exe_file) {
            let process_id = entry.th32ProcessID;
            processes.push(WindowsProcessInfo {
                process_id,
                parent_process_id: entry.th32ParentProcessID,
                exe_file,
                executable_path: query_process_image_path(process_id),
            });
        }
        if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
            break;
        }
    }
    processes
}

#[cfg(windows)]
pub(crate) fn checked_process_snapshot() -> anyhow::Result<Vec<(u32, String)>> {
    use windows::Win32::Foundation::ERROR_NO_MORE_FILES;

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?;
    anyhow::ensure!(!snapshot.is_invalid(), "invalid Windows process snapshot");
    let _guard = HandleGuard(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe { Process32FirstW(snapshot, &mut entry) }?;
    let mut processes = Vec::new();
    loop {
        processes.push((
            entry.th32ProcessID,
            nul_terminated_wide_to_string(&entry.szExeFile),
        ));
        match unsafe { Process32NextW(snapshot, &mut entry) } {
            Ok(()) => {}
            Err(error) if error.code() == ERROR_NO_MORE_FILES.to_hresult() => return Ok(processes),
            Err(error) => return Err(error).context("incomplete Windows process snapshot"),
        }
    }
}

#[cfg(windows)]
pub fn terminate_process(process_id: u32) -> bool {
    let Ok(handle) = (unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            process_id,
        )
    }) else {
        return false;
    };
    if handle.is_invalid() {
        return false;
    }
    let _guard = HandleGuard(handle);
    unsafe { TerminateProcess(handle, 0) }.is_ok()
}

#[cfg(windows)]
pub fn process_birth_id(process_id: u32) -> Option<u64> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()? };
    if handle.is_invalid() {
        return None;
    }
    let _guard = HandleGuard(handle);
    process_birth_id_from_handle(handle)
}

#[cfg(windows)]
pub(crate) fn process_lifetime(process_id: u32) -> anyhow::Result<Option<(u64, bool)>> {
    process_lifetime_with(process_id, |access, pid| unsafe {
        OpenProcess(access, false, pid)
    })
}

#[cfg(windows)]
fn process_lifetime_with(
    process_id: u32,
    open: impl FnOnce(
        windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS,
        u32,
    ) -> windows::core::Result<HANDLE>,
) -> anyhow::Result<Option<(u64, bool)>> {
    let handle = match open(PROCESS_QUERY_LIMITED_INFORMATION, process_id) {
        Ok(handle) => handle,
        Err(error) if error.code().0 as u32 == 0x80070057 => return Ok(None),
        Err(error) => {
            return Err(std::io::Error::from_raw_os_error(error.code().0 & 0xffff))
                .context("无法查询进程创建身份");
        }
    };
    let _guard = HandleGuard(handle);
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) }
        .map_err(|error| std::io::Error::from_raw_os_error(error.code().0 & 0xffff))
        .context("无法读取进程创建身份")?;
    let birth = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
    anyhow::ensure!(birth != 0, "进程创建身份无效");
    let mut exit_code = 0_u32;
    unsafe { GetExitCodeProcess(handle, &mut exit_code) }
        .map_err(|error| std::io::Error::from_raw_os_error(error.code().0 & 0xffff))
        .context("无法确认进程退出状态")?;
    Ok(Some((birth, exit_code != 259)))
}

#[cfg(windows)]
fn process_birth_id_from_handle(handle: HANDLE) -> Option<u64> {
    let mut creation_time = FILETIME::default();
    let mut exit_time = FILETIME::default();
    let mut kernel_time = FILETIME::default();
    let mut user_time = FILETIME::default();
    unsafe {
        GetProcessTimes(
            handle,
            &mut creation_time,
            &mut exit_time,
            &mut kernel_time,
            &mut user_time,
        )
        .ok()?;
    }
    Some(((creation_time.dwHighDateTime as u64) << 32) | creation_time.dwLowDateTime as u64)
}

/// 读取指定进程的完整命令行。
///
/// Toolhelp 快照只有 exe 名，命令行得走 PEB（`NtQueryInformationProcess` +
/// `ReadProcessMemory`）。Windows 上多开实例各自带 `--remote-debugging-port=<port>`，
/// 命令行是区分实例的唯一依据。读不到（权限不足、进程已退出、布局不符）就返回
/// `None`，由调用方决定漏判策略——这里绝不猜。
#[cfg(windows)]
pub fn process_command_line(process_id: u32) -> Option<String> {
    if process_id == 0 {
        return None;
    }
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
            false,
            process_id,
        )
    }
    .ok()?;
    if handle.is_invalid() {
        return None;
    }
    let _guard = HandleGuard(handle);
    process_command_line_from_handle(handle)
}

#[cfg(windows)]
fn process_command_line_from_handle(handle: HANDLE) -> Option<String> {
    let peb = query_peb_base_address(handle)?;
    // 先按 x64 / ARM64 布局读；32 位（WOW64）进程再退回 32 位布局重试一次。
    if let Some(command_line) = read_command_line_at(
        handle,
        peb,
        X64_PROCESS_PARAMETERS_OFFSET,
        X64_COMMAND_LINE_OFFSET,
        false,
    ) {
        return Some(command_line);
    }
    let peb32 = query_wow64_peb_address(handle)?;
    read_command_line_at(
        handle,
        peb32,
        X86_PROCESS_PARAMETERS_OFFSET,
        X86_COMMAND_LINE_OFFSET,
        true,
    )
}

#[cfg(windows)]
pub(crate) fn child_process_birth_id(child: &std::process::Child) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    // Child 保持句柄所有权；这里只借用，不交给 HandleGuard。
    process_birth_id_from_handle(HANDLE(child.as_raw_handle()))
}

/// 校验与终止共用同一句柄，检查后即使 PID 被系统回收也不会转而终止新进程。
#[cfg(windows)]
pub(crate) fn terminate_verified_multi_worker(
    process_id: u32,
    options_path: &std::path::Path,
    expected_birth: Option<u64>,
) -> anyhow::Result<bool> {
    let Some(process) = capture_verified_multi_worker(process_id, options_path, expected_birth)?
    else {
        return Ok(false);
    };
    process.terminate()?;
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    anyhow::ensure!(
        unsafe { WaitForSingleObject(process.native(), 5_000) } == WAIT_OBJECT_0,
        "已验证的多开 worker 尚未确认退出"
    );
    Ok(true)
}

#[cfg(windows)]
fn capture_verified_multi_worker(
    process_id: u32,
    options_path: &std::path::Path,
    expected_birth: Option<u64>,
) -> anyhow::Result<Option<VerifiedStopProcess>> {
    let expected = expected_birth
        .filter(|birth| *birth != 0)
        .ok_or_else(|| anyhow::anyhow!("缺少可信 worker 创建身份"))?;
    let Some(process) = VerifiedStopProcess::capture(process_id, true)? else {
        return Ok(None);
    };
    anyhow::ensure!(process.birth_id == expected, "worker 创建身份冲突");
    if !process.is_alive()? {
        return Ok(None);
    }
    let arguments = match process.arguments() {
        Ok(arguments) => arguments,
        Err(_) if !process.is_alive()? => return Ok(None),
        Err(error) => return Err(error).context("无法核验 worker 参数"),
    };
    anyhow::ensure!(
        crate::multi_worker::worker_identity_matches(
            expected_birth,
            Some(process.birth_id),
            &arguments,
            options_path,
        ),
        "worker marker 或 options 身份冲突"
    );
    let image = match process.image() {
        Ok(image) => image,
        Err(_) if !process.is_alive()? => return Ok(None),
        Err(error) => return Err(error).context("无法核验 worker 映像"),
    };
    anyhow::ensure!(
        crate::multi_worker::worker_image_matches(&image, &arguments),
        "worker 实际映像与自身 argv[0] 冲突"
    );
    if !process.is_alive()? {
        return Ok(None);
    }
    Ok(Some(process))
}

#[cfg(windows)]
fn command_line_arguments(command_line: &str) -> Option<Vec<String>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::UI::Shell::CommandLineToArgvW;
    let wide = wide_null(command_line);
    let mut count = 0;
    let argv = unsafe { CommandLineToArgvW(PCWSTR(wide.as_ptr()), &mut count) };
    if argv.is_null() {
        return None;
    }
    let arguments = if (1..=32768).contains(&count) {
        unsafe { std::slice::from_raw_parts(argv, count as usize) }
            .iter()
            .map(|value| unsafe { value.to_string() }.ok())
            .collect()
    } else {
        None
    };
    unsafe { LocalFree(HLOCAL(argv.cast())) };
    arguments
}

#[cfg(windows)]
/// 仅解析原始 Windows argv；此 PID 查询本身不证明进程身份或代际。
pub(crate) fn process_arguments(process_id: u32) -> Option<Vec<String>> {
    command_line_arguments(&process_command_line(process_id)?)
}

/// 同一句柄读取 birth/image/argv/parent 并终止、等待；绝不重新按 PID 发送 kill。
#[cfg(windows)]
pub(crate) struct VerifiedStopProcess {
    pub process_id: u32,
    pub birth_id: u64,
    handle: std::os::windows::io::OwnedHandle,
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StopProcessEnvironment {
    pub app_data: Option<String>,
    pub user_data: Option<String>,
    pub agent_run_id: Option<String>,
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StopProcessOwner {
    pub user_sid: Vec<u8>,
    pub authentication_id: (u32, i32),
    pub session_id: u32,
}

/// 只保留停止核验需要的键；完整解析失败时不输出目标的其他环境数据。
#[cfg(any(windows, test))]
fn stop_process_environment_from_block(block: &[u16]) -> anyhow::Result<StopProcessEnvironment> {
    let end = block
        .windows(2)
        .position(|pair| pair == [0, 0])
        .ok_or_else(|| anyhow::anyhow!("进程环境缺少完整结束标记"))?;
    anyhow::ensure!(end + 2 == block.len(), "进程环境结束标记后仍有数据");
    let mut result = StopProcessEnvironment {
        app_data: None,
        user_data: None,
        agent_run_id: None,
    };
    if end == 0 {
        return Ok(result);
    }
    for entry in block[..end].split(|unit| *unit == 0) {
        let entry = String::from_utf16(entry)
            .map_err(|_| anyhow::anyhow!("进程环境包含无效 UTF-16"))?;
        // Windows 的 =C:=... 是合法的隐藏驱动器环境变量。
        let separator = entry
            .char_indices()
            .skip(usize::from(entry.starts_with('=')))
            .find(|(_, ch)| *ch == '=')
            .map(|(index, _)| index)
            .ok_or_else(|| anyhow::anyhow!("进程环境包含无法解析的条目"))?;
        let (key, value) = entry.split_at(separator);
        anyhow::ensure!(!key.is_empty(), "进程环境包含空键");
        let target = if key.eq_ignore_ascii_case("APPDATA") {
            Some(&mut result.app_data)
        } else if key.eq_ignore_ascii_case("CODEX_ELECTRON_USER_DATA_PATH") {
            Some(&mut result.user_data)
        } else if key.eq_ignore_ascii_case("CODEX_ELECTRON_AGENT_RUN_ID") {
            Some(&mut result.agent_run_id)
        } else {
            None
        };
        if let Some(target) = target {
            anyhow::ensure!(target.is_none(), "停止核验所需环境键重复");
            *target = Some(value[1..].to_owned());
        }
    }
    Ok(result)
}

#[cfg(windows)]
impl VerifiedStopProcess {
    pub fn capture(process_id: u32, terminate: bool) -> anyhow::Result<Option<Self>> {
        use std::os::windows::io::FromRawHandle;
        anyhow::ensure!(
            process_id != 0 && (!terminate || process_id != std::process::id()),
            "拒绝捕获无效进程或当前 worker"
        );
        let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_VM_READ;
        let rights = if terminate {
            rights | PROCESS_TERMINATE
        } else {
            rights
        };
        let native = match unsafe { OpenProcess(rights, false, process_id) } {
            Ok(handle) => handle,
            // ERROR_INVALID_PARAMETER 是不存在的 PID；拒绝把 ACCESS_DENIED 当成退出。
            Err(error) if error.code().0 as u32 == 0x80070057 => return Ok(None),
            Err(error) => return Err(error).context("无法持有多开进程句柄"),
        };
        let handle = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(native.0) };
        let birth_id = process_birth_id_from_handle(native)
            .ok_or_else(|| anyhow::anyhow!("无法读取多开进程创建身份"))?;
        Ok(Some(Self {
            process_id,
            birth_id,
            handle,
        }))
    }

    fn native(&self) -> HANDLE {
        use std::os::windows::io::AsRawHandle;
        HANDLE(self.handle.as_raw_handle())
    }

    pub fn is_alive(&self) -> anyhow::Result<bool> {
        use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        match unsafe { WaitForSingleObject(self.native(), 0) } {
            WAIT_OBJECT_0 => Ok(false),
            WAIT_TIMEOUT => Ok(true),
            _ => Err(std::io::Error::last_os_error()).context("无法确认多开进程退出"),
        }
    }

    pub fn image(&self) -> anyhow::Result<PathBuf> {
        process_image_path_from_handle(self.native())
            .ok_or_else(|| anyhow::anyhow!("无法读取多开进程映像"))
    }

    pub fn command_line(&self) -> anyhow::Result<String> {
        process_command_line_from_handle(self.native()).context("无法读取进程命令行")
    }

    pub fn arguments(&self) -> anyhow::Result<Vec<String>> {
        command_line_arguments(&self.command_line()?).context("无法读取多开进程参数")
    }

    pub fn stop_environment(&self) -> anyhow::Result<StopProcessEnvironment> {
        let address = process_environment_address(self.native())?;
        let mut block = Vec::new();
        // 每次最多读一个较小块；跨不可读页时退回单个 UTF-16 单元。
        const MAX_ENVIRONMENT_UNITS: usize = 512 * 1024;
        while block.len() < MAX_ENVIRONMENT_UNITS {
            let offset = block
                .len()
                .checked_mul(2)
                .and_then(|offset| address.checked_add(offset))
                .ok_or_else(|| anyhow::anyhow!("进程环境地址溢出"))?;
            let mut chunk = [0_u16; 256];
            let count = (MAX_ENVIRONMENT_UNITS - block.len()).min(chunk.len());
            let read = read_process_memory_bytes(
                self.native(),
                offset,
                chunk.as_mut_ptr().cast(),
                count * 2,
            );
            let units = if read == Some(count * 2) {
                count
            } else {
                chunk[0] = read_process_memory::<u16>(self.native(), offset)
                    .ok_or_else(|| anyhow::anyhow!("无法完整读取进程环境"))?;
                1
            };
            for unit in chunk.into_iter().take(units) {
                let complete = unit == 0 && block.last() == Some(&0);
                block.push(unit);
                if complete {
                    anyhow::ensure!(
                        process_environment_address(self.native())? == address,
                        "读取期间进程环境地址发生变化"
                    );
                    return stop_process_environment_from_block(&block);
                }
            }
        }
        anyhow::bail!("进程环境超过安全读取上限")
    }

    pub fn stop_owner(&self) -> anyhow::Result<StopProcessOwner> {
        process_stop_owner(self.native())
    }

    pub fn request_main_close(&self) -> anyhow::Result<bool> {
        if !self.is_alive()? {
            return Ok(false);
        }
        let Some(hwnd) = visible_window_for_process(self.process_id) else {
            return Ok(false);
        };
        if !self.is_alive()? {
            return Ok(false);
        }
        let mut window_process_id = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut window_process_id)) };
        anyhow::ensure!(
            window_process_id == self.process_id,
            "关闭前 Codex 窗口归属发生变化"
        );
        // HWND 不随进程句柄固定，故在投递前最后复核 owner，绝不按标题/类名关闭别的窗口。
        unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) }
            .context("无法请求已核验 Codex 窗口关闭")?;
        Ok(true)
    }

    pub fn parent_id(&self) -> anyhow::Result<u32> {
        let mut info: ProcessBasicInformation = unsafe { std::mem::zeroed() };
        let mut returned = 0_u32;
        let status = unsafe {
            NtQueryInformationProcess(
                self.native(),
                PROCESS_BASIC_INFORMATION_CLASS,
                (&mut info as *mut ProcessBasicInformation).cast(),
                std::mem::size_of::<ProcessBasicInformation>() as u32,
                &mut returned,
            )
        };
        anyhow::ensure!(status >= 0, "无法读取多开进程父代身份");
        Ok(u32::try_from(info.inherited_from_unique_process_id)?)
    }

    pub fn exit_time(&self) -> anyhow::Result<u64> {
        let mut birth = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe { GetProcessTimes(self.native(), &mut birth, &mut exit, &mut kernel, &mut user) }?;
        Ok(((exit.dwHighDateTime as u64) << 32) | exit.dwLowDateTime as u64)
    }

    #[cfg(test)]
    pub fn exit_code(&self) -> anyhow::Result<Option<u32>> {
        if self.is_alive()? {
            return Ok(None);
        }
        let mut code = 0;
        unsafe { windows::Win32::System::Threading::GetExitCodeProcess(self.native(), &mut code) }?;
        Ok(Some(code))
    }

    pub fn terminate(&self) -> anyhow::Result<()> {
        if self.is_alive()? {
            if let Err(error) = unsafe { TerminateProcess(self.native(), 0) } {
                use windows::Win32::Foundation::WAIT_OBJECT_0;
                // 另一清理方已请求退出时，TerminateProcess 可先拒绝，句柄随后才变为 signaled。
                if unsafe { WaitForSingleObject(self.native(), 1_000) } != WAIT_OBJECT_0 {
                    return Err(error).with_context(|| {
                        format!("结束已验证多开进程 {} 失败", self.process_id)
                    });
                }
            }
        }
        Ok(())
    }
}

/// 为安全树提供有界且可报告失败的快照；不为无关系统进程逐一打开句柄。
#[cfg(windows)]
pub(crate) fn bounded_process_snapshot(limit: usize) -> anyhow::Result<Vec<WindowsProcessInfo>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?;
    let _guard = HandleGuard(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut result = unsafe { Process32FirstW(snapshot, &mut entry) };
    let mut processes = Vec::new();
    loop {
        if let Err(error) = result {
            anyhow::ensure!(
                error.code().0 as u32 == 0x80070012,
                "无法完整读取多开进程快照：{error}"
            );
            return Ok(processes);
        }
        anyhow::ensure!(processes.len() < limit, "系统进程快照超过安全上限");
        processes.push(WindowsProcessInfo {
            process_id: entry.th32ProcessID,
            parent_process_id: entry.th32ParentProcessID,
            exe_file: nul_terminated_wide_to_string(&entry.szExeFile),
            executable_path: None,
        });
        result = unsafe { Process32NextW(snapshot, &mut entry) };
    }
}

/// `ProcessBasicInformation` / `ProcessWow64Information`。
#[cfg(windows)]
const PROCESS_BASIC_INFORMATION_CLASS: u32 = 0;
#[cfg(windows)]
const PROCESS_WOW64_INFORMATION_CLASS: u32 = 26;

/// PEB 与 `RTL_USER_PROCESS_PARAMETERS` 都是未公开布局，只能按位数写死偏移。
#[cfg(windows)]
const X64_PROCESS_PARAMETERS_OFFSET: usize = 0x20;
#[cfg(windows)]
const X64_COMMAND_LINE_OFFSET: usize = 0x70;
#[cfg(windows)]
const X86_PROCESS_PARAMETERS_OFFSET: usize = 0x10;
#[cfg(windows)]
const X86_COMMAND_LINE_OFFSET: usize = 0x40;
#[cfg(windows)]
const X64_ENVIRONMENT_OFFSET: usize = 0x80;
#[cfg(windows)]
const X86_ENVIRONMENT_OFFSET: usize = 0x48;

/// Windows 命令行上限 32767 个字符；`UNICODE_STRING.length` 是字节数。
#[cfg(windows)]
const MAX_COMMAND_LINE_BYTES: usize = 32 * 1024;

/// `PROCESS_BASIC_INFORMATION`。windows crate 里那份定义需要 `Win32_System_Kernel`
/// feature，而这里只用到 `peb_base_address`，不值得为它扩大 feature 面。
#[cfg(windows)]
#[repr(C)]
#[allow(dead_code)]
struct ProcessBasicInformation {
    exit_status: i32,
    peb_base_address: *mut core::ffi::c_void,
    affinity_mask: usize,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

/// 远程进程里的 `UNICODE_STRING`：两个长度字段都是字节数。
#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct RemoteUnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

// `NtQueryInformationProcess` 没有出现在 windows crate 的导出里；按本文件 IP Helper
// 的既有做法直接声明 NT ABI，不为一项查询扩大 windows crate 的 feature 面。
#[cfg(windows)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        information_class: u32,
        information: *mut core::ffi::c_void,
        information_length: u32,
        return_length: *mut u32,
    ) -> i32;

    fn NtQueryInformationProcess(
        process_handle: HANDLE,
        information_class: u32,
        information: *mut core::ffi::c_void,
        information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: HANDLE, access: u32, token: *mut HANDLE) -> i32;
    fn GetTokenInformation(
        token: HANDLE,
        information_class: u32,
        information: *mut core::ffi::c_void,
        information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct StopLuid {
    low: u32,
    high: i32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct StopTokenStatistics {
    token_id: StopLuid,
    authentication_id: StopLuid,
    expiration_time: i64,
    token_type: i32,
    impersonation_level: i32,
    dynamic_charged: u32,
    dynamic_available: u32,
    group_count: u32,
    privilege_count: u32,
    modified_id: StopLuid,
}

#[cfg(windows)]
fn process_stop_owner(process: HANDLE) -> anyhow::Result<StopProcessOwner> {
    use std::os::windows::io::FromRawHandle;
    let mut token = HANDLE::default();
    anyhow::ensure!(
        unsafe { OpenProcessToken(process, 0x0008, &mut token) } != 0,
        "无法读取进程登录身份：{}",
        std::io::Error::last_os_error()
    );
    let _token_guard = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(token.0) };
    let mut statistics = StopTokenStatistics::default();
    let mut returned = 0;
    anyhow::ensure!(
        unsafe {
            GetTokenInformation(
                token,
                10,
                (&mut statistics as *mut StopTokenStatistics).cast(),
                std::mem::size_of::<StopTokenStatistics>() as u32,
                &mut returned,
            )
        } != 0
            && returned as usize == std::mem::size_of::<StopTokenStatistics>(),
        "无法完整读取进程登录统计"
    );
    let mut session_id = 0_u32;
    anyhow::ensure!(
        unsafe {
            GetTokenInformation(
                token,
                12,
                (&mut session_id as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
                &mut returned,
            )
        } != 0
            && returned as usize == std::mem::size_of::<u32>(),
        "无法完整读取进程 Windows 会话"
    );
    let mut required = 0;
    let query = unsafe { GetTokenInformation(token, 1, std::ptr::null_mut(), 0, &mut required) };
    anyhow::ensure!(
        query == 0
            && std::io::Error::last_os_error().raw_os_error() == Some(122)
            && (std::mem::size_of::<usize>()..=65536).contains(&(required as usize)),
        "无法确定进程用户身份大小"
    );
    let mut user = vec![0_u8; required as usize];
    anyhow::ensure!(
        unsafe {
            GetTokenInformation(
                token,
                1,
                user.as_mut_ptr().cast(),
                required,
                &mut returned,
            )
        } != 0
            && returned <= required,
        "无法完整读取进程用户身份"
    );
    user.truncate(returned as usize);
    anyhow::ensure!(user.len() >= std::mem::size_of::<usize>(), "用户身份结构不完整");
    let sid = unsafe { std::ptr::read_unaligned(user.as_ptr().cast::<usize>()) };
    let start = sid
        .checked_sub(user.as_ptr() as usize)
        .ok_or_else(|| anyhow::anyhow!("用户 SID 地址不在结果内"))?;
    let header = user
        .get(start..)
        .filter(|tail| tail.len() >= 8 && tail[0] == 1 && tail[1] <= 15)
        .ok_or_else(|| anyhow::anyhow!("用户 SID 结构不完整"))?;
    let length = 8 + usize::from(header[1]) * 4;
    let user_sid = header
        .get(..length)
        .ok_or_else(|| anyhow::anyhow!("用户 SID 长度不完整"))?
        .to_vec();
    Ok(StopProcessOwner {
        user_sid,
        authentication_id: (
            statistics.authentication_id.low,
            statistics.authentication_id.high,
        ),
        session_id,
    })
}

#[cfg(windows)]
fn process_environment_address(handle: HANDLE) -> anyhow::Result<usize> {
    let mut peb32 = 0_usize;
    let mut returned = 0_u32;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            PROCESS_WOW64_INFORMATION_CLASS,
            (&mut peb32 as *mut usize).cast(),
            std::mem::size_of::<usize>() as u32,
            &mut returned,
        )
    };
    anyhow::ensure!(
        status >= 0 && returned as usize == std::mem::size_of::<usize>(),
        "无法核验目标进程位数"
    );
    let (peb, parameters_offset, environment_offset, pointer_is_32_bit) =
        if peb32 != 0 {
            (peb32, X86_PROCESS_PARAMETERS_OFFSET, X86_ENVIRONMENT_OFFSET, true)
        } else {
            anyhow::ensure!(
                std::mem::size_of::<usize>() == 8,
                "当前架构不支持安全读取目标进程环境"
            );
            (
                query_peb_base_address(handle)
                    .ok_or_else(|| anyhow::anyhow!("无法读取进程 PEB"))?,
                X64_PROCESS_PARAMETERS_OFFSET,
                X64_ENVIRONMENT_OFFSET,
                false,
            )
        };
    let read_pointer = |address| {
        if pointer_is_32_bit {
            read_process_memory::<u32>(handle, address).map(|value| value as usize)
        } else {
            read_process_memory::<usize>(handle, address)
        }
        .filter(|address| *address != 0)
    };
    let parameters = peb
        .checked_add(parameters_offset)
        .and_then(read_pointer)
        .ok_or_else(|| anyhow::anyhow!("无法读取进程参数地址"))?;
    parameters
        .checked_add(environment_offset)
        .and_then(read_pointer)
        .ok_or_else(|| anyhow::anyhow!("无法读取进程环境地址"))
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn ProcessIdToSessionId(process_id: u32, session_id: *mut u32) -> BOOL;

    fn ReadProcessMemory(
        process_handle: HANDLE,
        base_address: *const core::ffi::c_void,
        buffer: *mut core::ffi::c_void,
        size: usize,
        bytes_read: *mut usize,
    ) -> i32;
}

/// ProcessIdToSessionId 对其他 RDP 用户可能拒绝访问。独立读取系统进程快照，
/// 仅供排除已确认的其他会话；不打开目标进程，也不授予任何停止权限。
#[cfg(windows)]
pub(crate) fn process_session_snapshot() -> anyhow::Result<std::collections::HashMap<u32, u32>> {
    // winternl.h 的 SYSTEM_PROCESS_INFORMATION 前缀。只读取整数，不解引用映像名。
    #[repr(C)]
    struct ProcessHeader {
        next: u32,
        _threads: u32,
        _reserved: [u8; 48],
        _image: RemoteUnicodeString,
        _priority: i32,
        pid: usize,
        _parent: usize,
        _handles: u32,
        session: u32,
    }
    const SYSTEM_PROCESS_INFORMATION: u32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xc0000004_u32 as i32;
    let mut size = 1024_usize * 1024;
    loop {
        anyhow::ensure!(size <= 64 * 1024 * 1024, "Windows 会话快照超过安全上限");
        let mut buffer = vec![0_u64; size.div_ceil(8)];
        let mut returned = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION,
                buffer.as_mut_ptr().cast(),
                size as u32,
                &mut returned,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            size = (size * 2).max(returned as usize);
            continue;
        }
        let mut remaining = returned as usize;
        anyhow::ensure!(status == 0 && remaining <= size, "无法读取 Windows 会话快照");
        let mut entries = std::collections::HashMap::new();
        let mut cursor = buffer.as_ptr().cast::<u8>();
        loop {
            let header_size = std::mem::size_of::<ProcessHeader>();
            anyhow::ensure!(remaining >= header_size, "Windows 会话快照不完整");
            // 每个偏移都在本次返回的有效字节内，进程记录长度可变。
            let entry = unsafe { cursor.cast::<ProcessHeader>().read_unaligned() };
            anyhow::ensure!(
                entries.insert(u32::try_from(entry.pid)?, entry.session).is_none(),
                "Windows 会话快照包含重复 PID"
            );
            let step = entry.next as usize;
            if step == 0 {
                return Ok(entries);
            }
            anyhow::ensure!((header_size..remaining).contains(&step), "Windows 会话快照偏移无效");
            cursor = cursor.wrapping_add(step);
            remaining -= step;
        }
    }
}

/// 读取进程所属的 Windows 会话；已经退出的 PID 返回 `None`。
#[cfg(windows)]
pub(crate) fn process_session_id(process_id: u32) -> anyhow::Result<Option<u32>> {
    anyhow::ensure!(process_id != 0, "拒绝查询无效进程 PID");
    let mut session_id = 0_u32;
    if unsafe { ProcessIdToSessionId(process_id, &mut session_id).as_bool() } {
        return Ok(Some(session_id));
    }
    let error = std::io::Error::last_os_error();
    // ERROR_INVALID_PARAMETER：PID 已经退出或不再存在。
    if error.raw_os_error() == Some(87) {
        return Ok(None);
    }
    Err(error).context("无法读取进程 Windows 会话")
}

#[cfg(windows)]
fn query_peb_base_address(handle: HANDLE) -> Option<usize> {
    let mut information: ProcessBasicInformation = unsafe { std::mem::zeroed() };
    let mut returned = 0_u32;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            PROCESS_BASIC_INFORMATION_CLASS,
            (&mut information as *mut ProcessBasicInformation).cast(),
            std::mem::size_of::<ProcessBasicInformation>() as u32,
            &mut returned,
        )
    };
    (status >= 0 && !information.peb_base_address.is_null())
        .then_some(information.peb_base_address as usize)
}

/// 32 位（WOW64）目标进程的 PEB 地址；不是 WOW64 进程时返回 `None`。
#[cfg(windows)]
fn query_wow64_peb_address(handle: HANDLE) -> Option<usize> {
    let mut peb32 = 0_usize;
    let mut returned = 0_u32;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            PROCESS_WOW64_INFORMATION_CLASS,
            (&mut peb32 as *mut usize).cast(),
            std::mem::size_of::<usize>() as u32,
            &mut returned,
        )
    };
    (status >= 0 && peb32 != 0).then_some(peb32)
}

#[cfg(windows)]
fn read_command_line_at(
    handle: HANDLE,
    peb: usize,
    parameters_offset: usize,
    command_line_offset: usize,
    pointer_is_32_bit: bool,
) -> Option<String> {
    let parameters_address = peb.checked_add(parameters_offset)?;
    let parameters = if pointer_is_32_bit {
        read_process_memory::<u32>(handle, parameters_address)? as usize
    } else {
        read_process_memory::<usize>(handle, parameters_address)?
    };
    if parameters == 0 {
        return None;
    }
    let command_line: RemoteUnicodeString =
        read_process_memory(handle, parameters.checked_add(command_line_offset)?)?;
    let length = command_line.length as usize;
    // 尺寸自检：长度是字节数、必须为偶数，且不超过其容量与 Windows 命令行上限。
    // 32 位布局误读到 64 位进程时，这里通常就能拦住。
    if length == 0
        || length % 2 != 0
        || length > MAX_COMMAND_LINE_BYTES
        || length > command_line.maximum_length as usize
    {
        return None;
    }
    let mut buffer = vec![0_u16; length / 2];
    let read = read_process_memory_bytes(
        handle,
        command_line.buffer as usize,
        buffer.as_mut_ptr().cast(),
        length,
    )?;
    if read != length {
        return None;
    }
    let command_line = String::from_utf16_lossy(&buffer);
    (!command_line.trim().is_empty()).then_some(command_line)
}

#[cfg(windows)]
fn read_process_memory<T: Copy>(handle: HANDLE, address: usize) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let size = std::mem::size_of::<T>();
    let read = read_process_memory_bytes(handle, address, value.as_mut_ptr().cast(), size)?;
    (read == size).then(|| unsafe { value.assume_init() })
}

#[cfg(windows)]
fn read_process_memory_bytes(
    handle: HANDLE,
    address: usize,
    buffer: *mut core::ffi::c_void,
    size: usize,
) -> Option<usize> {
    if address == 0 || size == 0 {
        return None;
    }
    let mut bytes_read = 0_usize;
    let result = unsafe {
        ReadProcessMemory(
            handle,
            address as *const core::ffi::c_void,
            buffer,
            size,
            &mut bytes_read,
        )
    };
    (result != 0).then_some(bytes_read)
}

/// 持有实际调试端口所属进程的句柄；PID 被复用也不会换成另一个实例。
#[cfg(windows)]
pub(crate) struct TrackedWindowsProcess {
    pub process_id: u32,
    pub birth_id: u64,
    handle: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl TrackedWindowsProcess {
    pub fn capture(
        process_id: u32,
        expected_executable: &std::path::Path,
    ) -> anyhow::Result<Option<Self>> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                process_id,
            )
        }
        .with_context(|| format!("failed to open Windows process id {process_id}"))?;
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        let native_handle = HANDLE(handle.as_raw_handle());
        let mut image = vec![0_u16; 32768];
        let mut len = image.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                native_handle,
                Default::default(),
                PWSTR(image.as_mut_ptr()),
                &mut len,
            )
        }
        .context("failed to query tracked Windows process image")?;
        let actual = PathBuf::from(OsString::from_wide(&image[..len as usize]));
        let expected = std::fs::canonicalize(expected_executable)
            .unwrap_or_else(|_| expected_executable.to_path_buf());
        let normalize = |path: &std::path::Path| {
            path.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_ascii_lowercase()
        };
        if normalize(&actual) != normalize(&expected) {
            return Ok(None);
        }
        let mut birth = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe { GetProcessTimes(native_handle, &mut birth, &mut exit, &mut kernel, &mut user) }
            .context("failed to query tracked Windows process creation time")?;
        Ok(Some(Self {
            process_id,
            birth_id: ((birth.dwHighDateTime as u64) << 32) | birth.dwLowDateTime as u64,
            handle,
        }))
    }

    /// 只从已确认退出的原始句柄取退出码，避免 PID 复用或把 STILL_ACTIVE 当成退出码。
    pub fn exit_code(&self) -> anyhow::Result<Option<u32>> {
        use std::os::windows::io::AsRawHandle;
        if self.is_alive()? {
            return Ok(None);
        }
        let mut code = 0;
        unsafe { GetExitCodeProcess(HANDLE(self.handle.as_raw_handle()), &mut code) }?;
        Ok(Some(code))
    }

    pub fn is_alive(&self) -> anyhow::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        let result = unsafe { WaitForSingleObject(HANDLE(self.handle.as_raw_handle()), 0) };
        if result == WAIT_OBJECT_0 {
            Ok(false)
        } else if result == WAIT_TIMEOUT {
            Ok(true)
        } else {
            Err(std::io::Error::last_os_error()).context("failed to probe tracked Windows process")
        }
    }
}

// Windows SDK 的稳定 IP Helper ABI。只查询 listener，不启动 netstat/PowerShell，
// 也不为这一项查询扩大 windows crate 的 feature 面。
#[cfg(windows)]
#[link(name = "iphlpapi")]
unsafe extern "system" {
    fn GetExtendedTcpTable(
        table: *mut std::ffi::c_void,
        size: *mut u32,
        order: i32,
        family: u32,
        class: i32,
        reserved: u32,
    ) -> u32;
}

#[cfg(windows)]
fn tcp_listener_table(family: u32) -> anyhow::Result<Vec<u8>> {
    tcp_owner_table(family, 3)
}

#[cfg(windows)]
fn tcp_owner_table(family: u32, class: i32) -> anyhow::Result<Vec<u8>> {
    const INSUFFICIENT_BUFFER: u32 = 122;
    let mut size = 0_u32;
    // Vec<u32> 保持 SDK table 的 DWORD 对齐；大小变化时有限重试。
    for _ in 0..4 {
        if size > 16 * 1024 * 1024 {
            anyhow::bail!("Windows TCP listener table exceeds size limit");
        }
        let mut words = vec![0_u32; (size as usize).div_ceil(4)];
        let pointer = if words.is_empty() {
            std::ptr::null_mut()
        } else {
            words.as_mut_ptr().cast()
        };
        let result =
            unsafe { GetExtendedTcpTable(pointer, &mut size, 0, family, class, 0) };
        match result {
            0 => {
                let bytes = words
                    .into_iter()
                    .flat_map(u32::to_ne_bytes)
                    .collect::<Vec<_>>();
                anyhow::ensure!(
                    size as usize <= bytes.len(),
                    "invalid Windows TCP listener table size"
                );
                return Ok(bytes[..size as usize].to_vec());
            }
            INSUFFICIENT_BUFFER => continue,
            code => {
                return Err(std::io::Error::from_raw_os_error(code as i32))
                    .context("failed to query Windows TCP listener owners");
            }
        }
    }
    anyhow::bail!("Windows TCP listener table kept changing during query")
}

/// Match both ends of this connection, not just a process name or the client port.
#[cfg(windows)]
fn image_connection_pid(peer: std::net::SocketAddr, local: std::net::SocketAddr) -> Option<u32> {
    if !peer.ip().is_loopback() || peer.ip() != local.ip() {
        return None;
    }
    let v6 = peer.is_ipv6();
    let table = tcp_owner_table(if v6 { 23 } else { 2 }, 4).ok()?;
    image_peer_from_table(&table, v6, peer.port(), local.port())
}

#[cfg(any(windows, test))]
fn image_peer_from_table(table: &[u8], v6: bool, source: u16, destination: u16) -> Option<u32> {
    let rows = table.get(4..)?;
    let word = |bytes: &[u8]| u32::from_ne_bytes(bytes[..4].try_into().unwrap());
    let len = if v6 { 56 } else { 24 };
    let count = word(table) as usize;
    if count > rows.len() / len { return None; }
    let mut matches = rows.chunks_exact(len).take(count).filter_map(|row| {
        let (src, dst, state, pid) = if v6 {
            if row[..16] != std::net::Ipv6Addr::LOCALHOST.octets() || row[24..40] != row[..16] { return None; }
            (20, 44, 48, 52)
        } else {
            if row[4..8] != [127, 0, 0, 1] || row[12..16] != row[4..8] { return None; }
            (8, 16, 0, 20)
        };
        if word(&row[state..]) != 5 || u16::from_be(word(&row[src..]) as u16) != source
            || u16::from_be(word(&row[dst..]) as u16) != destination { return None; }
        Some(word(&row[pid..]))
    });
    let id = matches.next()?;
    (id > 0 && matches.next().is_none()).then_some(id)
}

/// 本机图片请求必须来自当前已接管窗口的主进程或它的网络服务子进程。
/// 端口相同、进程名相同均不足以确认登录用户或窗口归属。
#[cfg(windows)]
pub(crate) fn native_image_peer(
    peer: std::net::SocketAddr, local: std::net::SocketAddr, port: u16, exe: &std::path::Path,
) -> Option<(u32, u64)> {
    if !crate::app_paths::is_windows_desktop_app_executable_name(exe.file_name()?.to_str()?) {
        return None;
    }
    let dir = exe.parent()?;
    let root = PathBuf::from(std::env::var_os("ProgramFiles")?).join("WindowsApps");
    if !crate::app_paths::is_codex_store_package_dir(dir) || !dir.starts_with(&root) { return None; }
    let pid = image_connection_pid(peer, local)?;
    let listener = capture_debug_listener(port, exe).ok()??;
    let root = VerifiedStopProcess::capture(listener.process_id, false).ok()??;
    let caller = VerifiedStopProcess::capture(pid, false).ok()??;
    let owner = VerifiedStopProcess::capture(std::process::id(), false).ok()??.stop_owner().ok()?;
    if root.birth_id == 0 || root.birth_id != listener.birth_id || caller.birth_id < root.birth_id
        || root.stop_owner().ok()? != owner || caller.stop_owner().ok()? != owner
        || caller.image().ok()? != root.image().ok()? { return None; }
    if pid != listener.process_id {
        let processes = bounded_process_snapshot(32768).ok()?;
        let child = processes.iter().find(|p| p.process_id == pid)?;
        if child.parent_process_id != listener.process_id || !caller.arguments().ok()?.iter()
            .any(|arg| arg == "--utility-sub-type=network.mojom.NetworkService") { return None; }
    }
    if !listener.is_alive().ok()? || !caller.is_alive().ok()? || image_connection_pid(peer, local)? != pid { return None; }
    Some((listener.process_id, listener.birth_id))
}

#[cfg(windows)]
pub(crate) fn loopback_listener_process_ids(port: u16) -> anyhow::Result<Vec<u32>> {
    let mut ids = Vec::new();
    for (family, ipv6) in [(2, false), (23, true)] {
        match tcp_listener_table(family)
            .and_then(|bytes| parse_listener_process_ids(&bytes, ipv6, port))
        {
            Ok(found) => ids.extend(found),
            Err(error)
                if ipv6
                    && error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                        matches!(error.raw_os_error(), Some(50 | 10047 | 10049))
                    }) => {}
            Err(error) => return Err(error),
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// 停止后复核失败时的监听者脱敏身份摘要：只暴露 PID 与映像文件名，不记录完整路径或参数（#3074）。
#[cfg(windows)]
pub(crate) fn loopback_listener_summaries(port: u16) -> anyhow::Result<Vec<String>> {
    Ok(loopback_listener_process_ids(port)?
        .into_iter()
        .map(|process_id| {
            let image = query_process_image_path(process_id).and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            });
            match image {
                Some(name) => format!("pid {process_id}（{name}）"),
                None => format!("pid {process_id}"),
            }
        })
        .collect())
}

#[cfg(any(windows, test))]
fn unique_listener_process_id(ids: &[u32]) -> anyhow::Result<Option<u32>> {
    let first = ids.first().copied();
    anyhow::ensure!(
        ids.iter().all(|pid| Some(*pid) == first),
        "ambiguous Windows debug listener owners across address families"
    );
    Ok(first)
}

#[cfg(windows)]
pub(crate) fn capture_debug_listener(
    port: u16,
    executable: &std::path::Path,
) -> anyhow::Result<Option<TrackedWindowsProcess>> {
    // 两个地址族若归属不同进程，不能按 PID 排序任意挑一个。
    let Some(pid) = unique_listener_process_id(&loopback_listener_process_ids(port)?)? else {
        return Ok(None);
    };
    let Some(process) = TrackedWindowsProcess::capture(pid, executable)? else {
        return Ok(None);
    };
    // 取得句柄后再次核对唯一 owner，拒绝陈旧 TCP table 和 PID 复用。
    if unique_listener_process_id(&loopback_listener_process_ids(port)?)? != Some(pid) {
        return Ok(None);
    }
    Ok(Some(process))
}

/// 两种 SDK row 的 DWORD 布局均为四字节对齐；逐字段读取并检查长度。
#[cfg(any(windows, test))]
fn parse_listener_process_ids(bytes: &[u8], ipv6: bool, port: u16) -> anyhow::Result<Vec<u32>> {
    let word = |bytes: &[u8]| u32::from_ne_bytes(bytes[..4].try_into().unwrap());
    anyhow::ensure!(bytes.len() >= 4, "truncated Windows TCP listener table");
    let row_size = if ipv6 { 56_usize } else { 24_usize };
    let count = word(bytes) as usize;
    anyhow::ensure!(
        count <= (bytes.len() - 4) / row_size,
        "truncated Windows TCP listener rows"
    );
    let mut ids = Vec::new();
    for row in bytes[4..].chunks_exact(row_size).take(count) {
        let (address, local_port, state, pid) = if ipv6 {
            (
                &row[..16],
                word(&row[20..]),
                word(&row[48..]),
                word(&row[52..]),
            )
        } else {
            (&row[4..8], word(&row[8..]), word(row), word(&row[20..]))
        };
        let loopback = if ipv6 {
            address == std::net::Ipv6Addr::LOCALHOST.octets()
        } else {
            address == [127, 0, 0, 1]
        };
        let wildcard = address.iter().all(|byte| *byte == 0);
        if state == 2
            && u16::from_be(local_port as u16) == port
            && (loopback || wildcard)
            && pid != 0
        {
            ids.push(pid);
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod listener_owner_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn minimum_query_survives_vm_read_denial_but_keeps_query_denial_uncertain() {
        use windows::core::{Error, HRESULT};
        let denied = || Error::from_hresult(HRESULT(0x80070005_u32 as i32));
        let open = |access: windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS, pid| {
            if access.0 & PROCESS_VM_READ.0 != 0 {
                return Err(denied());
            }
            assert_eq!(access, PROCESS_QUERY_LIMITED_INFORMATION);
            unsafe { OpenProcess(access, false, pid) }
        };
        let pid = std::process::id();
        assert!(open(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, pid).is_err());
        let (birth, exited) = process_lifetime_with(pid, open).unwrap().unwrap();
        assert_eq!(Some(birth), process_birth_id(pid));
        assert!(!exited);
        let result = process_lifetime_with(pid, |access, _| {
            assert_eq!(access, PROCESS_QUERY_LIMITED_INFORMATION);
            Err(denied())
        });
        assert_eq!(
            result
                .unwrap_err()
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    fn table(ipv6: bool, rows: &[(u32, u16, bool, u32)]) -> Vec<u8> {
        let mut bytes = (rows.len() as u32).to_ne_bytes().to_vec();
        for &(pid, port, local, state) in rows {
            let mut row = vec![0_u8; if ipv6 { 56 } else { 24 }];
            let (port_at, state_at, pid_at) = if ipv6 {
                row[15] = if local { 1 } else { 2 };
                (20, 48, 52)
            } else {
                row[4..8].copy_from_slice(if local {
                    &[127, 0, 0, 1]
                } else {
                    &[192, 0, 2, 1]
                });
                (8, 0, 20)
            };
            row[port_at..port_at + 4].copy_from_slice(&(port.to_be() as u32).to_ne_bytes());
            row[state_at..state_at + 4].copy_from_slice(&state.to_ne_bytes());
            row[pid_at..pid_at + 4].copy_from_slice(&pid.to_ne_bytes());
            bytes.extend(row);
        }
        bytes
    }

    #[test]
    fn native_image_peer_requires_one_established_loopback_pair() {
        for v6 in [true, false] {
            let mut bytes = table(v6, &[(42, 49160, true, 5)]);
            let row = &mut bytes[4..];
            let port = if v6 {
                row[39] = 1;
                44
            } else {
                row[12..16].copy_from_slice(&[127, 0, 0, 1]);
                16
            };
            row[port..port+4].copy_from_slice(&(8000_u16.to_be() as u32).to_ne_bytes());
            assert_eq!(super::image_peer_from_table(&bytes, v6, 49160, 8000), Some(42));
            assert!(super::image_peer_from_table(&bytes, v6, 49160, 8001).is_none());
            assert!(super::image_peer_from_table(&bytes, v6, 49161, 8000).is_none());
            bytes[..4].copy_from_slice(&2_u32.to_ne_bytes());
            assert!(super::image_peer_from_table(&bytes, v6, 49160, 8000).is_none());
            bytes.extend_from_within(4..);
            assert!(super::image_peer_from_table(&bytes, v6, 49160, 8000).is_none());
        }
    }

    #[test]
    fn listener_owners_match_only_requested_loopback_port_for_both_address_families() {
        for ipv6 in [false, true] {
            let bytes = table(
                ipv6,
                &[
                    (10, 9229, true, 2),
                    (20, 9230, true, 2),
                    (30, 9229, false, 2),
                    (40, 9229, true, 5),
                ],
            );
            assert_eq!(
                parse_listener_process_ids(&bytes, ipv6, 9229).unwrap(),
                vec![10]
            );
        }
    }

    #[test]
    fn wildcard_listeners_can_own_the_loopback_endpoint() {
        for ipv6 in [false, true] {
            let mut bytes = table(ipv6, &[(10, 9229, true, 2)]);
            let address = if ipv6 { 4..20 } else { 8..12 };
            bytes[address].fill(0);
            assert_eq!(
                parse_listener_process_ids(&bytes, ipv6, 9229).unwrap(),
                vec![10]
            );
        }
    }

    #[test]
    fn listener_owner_table_rejects_truncated_or_inconsistent_rows() {
        assert!(parse_listener_process_ids(&[], false, 9229).is_err());
        for ipv6 in [false, true] {
            let mut bytes = table(ipv6, &[(10, 9229, true, 2)]);
            bytes.pop();
            assert!(parse_listener_process_ids(&bytes, ipv6, 9229).is_err());
        }
    }

    #[test]
    fn listener_owner_selection_rejects_different_ipv4_and_ipv6_instances() {
        assert_eq!(unique_listener_process_id(&[]).unwrap(), None);
        assert_eq!(unique_listener_process_id(&[10, 10]).unwrap(), Some(10));
        assert!(unique_listener_process_id(&[10, 20]).is_err());
        assert!(unique_listener_process_id(&[20, 10]).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn native_loopback_listener_owner_is_captured_by_handle_and_checked_against_image() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let ids = loopback_listener_process_ids(listener.local_addr().unwrap().port()).unwrap();
        let pid = std::process::id();
        assert!(ids.contains(&pid));
        let executable = std::env::current_exe().unwrap();
        let tracked = TrackedWindowsProcess::capture(pid, &executable)
            .unwrap()
            .unwrap();
        assert!(tracked.is_alive().unwrap());
        assert_eq!(Some(tracked.birth_id), process_birth_id(pid));
        assert!(
            TrackedWindowsProcess::capture(pid, &executable.with_file_name("another.exe"))
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(windows)]
pub fn process_started_at_secs_from_birth_id(birth_id: u64) -> Option<u64> {
    const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
    const TICKS_PER_SECOND: u64 = 10_000_000;

    birth_id
        .checked_sub(WINDOWS_TO_UNIX_EPOCH_100NS)
        .map(|unix_ticks| unix_ticks / TICKS_PER_SECOND)
}

#[cfg(windows)]
pub fn activate_process_window(process_id: u32) -> bool {
    let Some(hwnd) = process_window(process_id, false) else {
        return false;
    };
    // 枚举和显示窗口期间 HWND 可能失效或被其他进程复用。
    let still_owned = || {
        let mut owner = 0;
        let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
        thread != 0 && owner == process_id
    };
    if !still_owned() {
        return false;
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        still_owned() && SetForegroundWindow(hwnd).as_bool()
    }
}

/// 只唤起该进程已经显示（含最小化）的窗口，绝不把隐藏窗口翻出来。
/// 给管理器二次启动用：Win32 直接 ShowWindow 隐藏的 Tauri 窗口会绕过 tao 的可见标记，
/// 轻量模式下主窗口已销毁时还会翻出仅剩的、隐藏着的托盘快捷面板，且之后 hide() 不生效（issue #3223）。
/// 主窗口隐藏或已销毁时返回 false，交给 window-activation 请求文件由主进程用 tauri 显示。
#[cfg(windows)]
pub fn activate_visible_process_window(process_id: u32) -> bool {
    let Some(hwnd) = visible_window_for_process(process_id) else {
        return false;
    };
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd).as_bool()
    }
}

#[cfg(windows)]
pub(crate) fn apply_codexplusplus_taskbar_to_process_window(process_id: u32) -> bool {
    let Some(hwnd) = visible_window_for_process(process_id) else {
        return false;
    };
    crate::windows_taskbar::apply_to_window(hwnd).is_ok()
}

#[cfg(windows)]
fn query_process_image_path(process_id: u32) -> Option<PathBuf> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()? };
    if handle.is_invalid() {
        return None;
    }
    let _guard = HandleGuard(handle);
    process_image_path_from_handle(handle)
}

#[cfg(windows)]
fn process_image_path_from_handle(handle: HANDLE) -> Option<PathBuf> {
    let mut buffer = vec![0u16; MAX_PATH as usize * 4];
    let mut len = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            Default::default(),
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
        .ok()?;
    }
    Some(PathBuf::from(OsString::from_wide(&buffer[..len as usize])))
}

#[cfg(windows)]
fn visible_window_for_process(process_id: u32) -> Option<HWND> {
    process_window(process_id, true)
}

#[cfg(windows)]
fn process_window(process_id: u32, visible_only: bool) -> Option<HWND> {
    let mut state = ActivateWindowState {
        process_id,
        hwnd: HWND::default(),
        visible_only,
        rank: (ProcessWindowScore::None, false),
    };
    unsafe {
        let _ = EnumWindows(
            Some(find_process_window_proc),
            LPARAM((&mut state as *mut ActivateWindowState) as isize),
        );
    }
    if state.hwnd.is_invalid() {
        None
    } else {
        Some(state.hwnd)
    }
}

#[cfg(windows)]
struct ActivateWindowState {
    process_id: u32,
    hwnd: HWND,
    visible_only: bool,
    rank: (ProcessWindowScore, bool),
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ProcessWindowScore {
    None,
    Fallback,
    Titled,
    AppWindow,
    TauriWindow,
}

#[cfg(windows)]
unsafe extern "system" fn find_process_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut ActivateWindowState) };
    if state.visible_only && !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return BOOL(1);
    }
    let mut window_process_id = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut window_process_id));
    }
    if window_process_id == state.process_id {
        let title_length = unsafe { GetWindowTextLengthW(hwnd) };
        let extended_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        let mut class_name = [0u16; 256];
        let class_name_length = unsafe { GetClassNameW(hwnd, &mut class_name) }.max(0) as usize;
        let class_name = String::from_utf16_lossy(&class_name[..class_name_length]);
        let score = process_window_score(title_length > 0, extended_style, &class_name);
        let rank = if state.visible_only {
            (score, true)
        } else {
            activation_window_rank(score, &class_name, unsafe { IsWindowVisible(hwnd) }.as_bool())
        };
        if rank > state.rank {
            state.hwnd = hwnd;
            state.rank = rank;
        }
        if rank == (ProcessWindowScore::TauriWindow, true) {
            return BOOL(0);
        }
    }
    BOOL(1)
}

// 仅用于可恢复隐藏窗口的激活路径。同分优先可见窗口，主窗已销毁时不显示 IME 或托盘窗口。
#[cfg(windows)]
fn activation_window_rank(
    score: ProcessWindowScore,
    class_name: &str,
    visible: bool,
) -> (ProcessWindowScore, bool) {
    if class_name.is_empty() || is_auxiliary_window_class(class_name) {
        (ProcessWindowScore::None, false)
    } else {
        (score, visible)
    }
}

#[cfg(windows)]
fn process_window_score(
    has_title: bool,
    extended_style: u32,
    class_name: &str,
) -> ProcessWindowScore {
    let is_app_window = extended_style & WS_EX_APPWINDOW.0 != 0;
    let is_tool_window = extended_style & WS_EX_TOOLWINDOW.0 != 0;
    if is_tool_window || is_auxiliary_window_class(class_name) {
        ProcessWindowScore::Fallback
    } else if class_name.eq_ignore_ascii_case("Tauri Window") {
        ProcessWindowScore::TauriWindow
    } else if is_app_window && !is_tool_window {
        ProcessWindowScore::AppWindow
    } else if has_title {
        ProcessWindowScore::Titled
    } else {
        ProcessWindowScore::Fallback
    }
}

#[cfg(windows)]
fn is_auxiliary_window_class(class_name: &str) -> bool {
    matches!(
        class_name.to_ascii_lowercase().as_str(),
        "ime" | "msctfime ui" | "tray_icon_app" | "tao thread event target"
    )
}

#[cfg(windows)]
fn with_created_current_user_key<T>(
    subkey: &str,
    f: impl FnOnce(HKEY) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut key = HKEY::default();
    unsafe {
        RegCreateKeyW(
            HKEY_CURRENT_USER,
            PCWSTR(wide_null(subkey).as_ptr()),
            &mut key,
        )
    }
    .ok()
    .with_context(|| format!("打开注册表键 HKCU\\{subkey} 失败"))?;
    let _guard = RegistryKeyGuard(key);
    f(key)
}

#[cfg(windows)]
fn slice_as_u8(value: &[u16]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(value.as_ptr().cast::<u8>(), std::mem::size_of_val(value)) }
}

#[cfg(windows)]
pub fn system_prefers_dark() -> Option<bool> {
    let subkey = wide_null(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value_name = wide_null("AppsUseLightTheme");
    let mut apps_use_light_theme = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: subkey 与 value_name 均为以 NUL 结尾的 UTF-16 缓冲区，输出指向本地 u32。
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut apps_use_light_theme as *mut u32).cast()),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    Some(apps_use_light_theme == 0)
}

/// 给顶层主窗口补充 `WS_CLIPCHILDREN`（#3909）：
/// tao 默认顶层窗口带 `CS_HREDRAW | CS_VREDRAW` 但不带 `WS_CLIPCHILDREN`，最大化或缩放时
/// 父窗口的 `WM_ERASEBKGND` 会连同子窗口区域一起重绘，与异步缩放的 WebView2 叠加造成闪白。
/// 补充 `WS_CLIPCHILDREN` 后，父窗口仅擦除未被子窗口覆盖的新露出区域，不破坏边框与系统动画。
#[cfg(windows)]
pub fn ensure_window_clip_children(raw_hwnd: isize) -> bool {
    if raw_hwnd == 0 {
        return false;
    }
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    // SAFETY: raw_hwnd 来自 Tauri 主窗口句柄；仅在原样式基础上补充 WS_CLIPCHILDREN。
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        if style == 0 {
            return false;
        }
        let clip_children = WS_CLIPCHILDREN.0 as i32;
        if (style & clip_children) != 0 {
            return true;
        }
        SetWindowLongW(hwnd, GWL_STYLE, style | clip_children);
    }
    true
}

#[cfg(windows)]
fn wide_null(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(once(0)).collect()
}

#[cfg(windows)]
fn nul_terminated_wide_to_string(value: &[u16]) -> String {
    let len = value.iter().position(|ch| *ch == 0).unwrap_or(value.len());
    OsString::from_wide(&value[..len])
        .to_string_lossy()
        .to_string()
}

#[cfg(windows)]
struct HandleGuard(HANDLE);

#[cfg(windows)]
impl Drop for HandleGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(windows)]
struct RegistryKeyGuard(HKEY);

#[cfg(windows)]
impl Drop for RegistryKeyGuard {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

#[cfg(test)]
mod shell_activation_tests {
    use super::{build_shell_apps_folder_target, validate_msix_aumid_for_shell_activation};

    #[test]
    fn accepts_valid_msix_aumids_and_builds_apps_folder_target() {
        for aumid in [
            "OpenAI.Codex_2p2nqsd0c76g0!App",
            "OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0!App",
            "OpenAI.Codex_2p2nqsd0c76g0!App.Main-1",
        ] {
            assert_eq!(validate_msix_aumid_for_shell_activation(aumid).unwrap(), aumid);
            assert_eq!(
                build_shell_apps_folder_target(aumid).unwrap(),
                format!("shell:AppsFolder\\{aumid}")
            );
        }
    }

    #[test]
    fn rejects_invalid_or_injected_msix_aumids() {
        for bad in [
            "",
            "   ",
            " OpenAI.Codex_2p2nqsd0c76g0!App",
            "OpenAI.Codex_2p2nqsd0c76g0!App ",
            "OpenAI.Codex_2p2nqsd0c76g0",
            "!App",
            "OpenAI.Codex_2p2nqsd0c76g0!",
            "OpenAI.Codex_2p2nqsd0c76g0!App!Extra",
            "OpenAI.Codex_2p2nqsd0c76g0!App & calc.exe",
            "OpenAI.Codex_2p2nqsd0c76g0!App;calc",
            "OpenAI.Codex_2p2nqsd0c76g0!App|calc",
            "OpenAI.Codex_2p2nqsd0c76g0!App\"quote",
            "..\\OpenAI.Codex_2p2nqsd0c76g0!App",
            "OpenAI.Codex_2p2nqsd0c76g0!..\\App",
            "OpenAI/Codex_2p2nqsd0c76g0!App",
            "OpenAI.Codex_2p2nqsd0c76g0!App\n",
            "OpenAI.Codex_2p2nqsd0c76g0!App%TEMP%",
        ] {
            assert!(
                validate_msix_aumid_for_shell_activation(bad).is_err(),
                "expected rejection for {bad:?}"
            );
            assert!(
                build_shell_apps_folder_target(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }
}

#[cfg(test)]
mod stop_environment_tests {
    use super::stop_process_environment_from_block;

    fn block(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    #[test]
    fn returns_only_needed_environment_keys() {
        let environment = stop_process_environment_from_block(&block(
            "=C:=C:\\work\0OTHER=hidden\0APPDATA=C:\\Users\\test\\AppData\\Roaming\0CODEX_ELECTRON_USER_DATA_PATH=C:\\isolated\0CODEX_ELECTRON_AGENT_RUN_ID=agent\0\0",
        ))
        .unwrap();
        assert_eq!(
            environment.app_data.as_deref(),
            Some(r"C:\Users\test\AppData\Roaming")
        );
        assert_eq!(environment.user_data.as_deref(), Some(r"C:\isolated"));
        assert_eq!(environment.agent_run_id.as_deref(), Some("agent"));
    }

    #[test]
    fn missing_truncated_malformed_and_duplicate_environment_fail_closed() {
        for text in [
            "APPDATA=C:\\test\0",
            "APPDATA=C:\\test\0\0trailing",
            "malformed\0\0",
            "APPDATA=C:\\test\0appdata=C:\\test\0\0",
            "CODEX_ELECTRON_USER_DATA_PATH=C:\\one\0codex_electron_user_data_path=C:\\one\0\0",
        ] {
            assert!(stop_process_environment_from_block(&block(text)).is_err());
        }
        assert!(stop_process_environment_from_block(&[0xd800, 0, 0]).is_err());
        let empty = stop_process_environment_from_block(&[0, 0]).unwrap();
        assert!(empty.app_data.is_none());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn activation_prefers_visible_peers_and_skips_orphaned_helper_windows() {
        let rank = |class: &str, visible| {
            activation_window_rank(process_window_score(true, 0, class), class, visible)
        };
        let none = (ProcessWindowScore::None, false);
        let hidden = rank("Chrome_WidgetWin_1", false);
        assert!(hidden > none);
        assert!(rank("Chrome_WidgetWin_1", true) > hidden);
        for class in ["", "IME", "MSCTFIME UI", "tray_icon_app", "Tao Thread Event Target"] {
            assert_eq!(rank(class, false), none);
            assert_eq!(rank(class, true), none);
        }
    }

    #[test]
    fn application_window_outranks_titled_ime_and_tool_windows() {
        let ime_score = process_window_score(true, 0, "IME");
        let tool_score = process_window_score(false, WS_EX_TOOLWINDOW.0, "Tao Thread Event Target");
        let app_score = process_window_score(true, WS_EX_APPWINDOW.0, "Chrome_WidgetWin_1");
        let tauri_score = process_window_score(true, 0, "Tauri Window");
        let auxiliary_app_score = process_window_score(true, WS_EX_APPWINDOW.0, "tray_icon_app");

        assert!(tauri_score > app_score);
        assert!(app_score > ime_score);
        assert_eq!(ime_score, tool_score);
        assert_eq!(auxiliary_app_score, ProcessWindowScore::Fallback);
    }

    #[test]
    fn system_snapshot_matches_current_process_session() {
        let pid = std::process::id();
        let sessions = process_session_snapshot().unwrap();
        assert_eq!(sessions[&pid], process_session_id(pid).unwrap().unwrap());
    }

    /// 只能在 Windows 上跑：读自身进程命令行（走 PEB）应能看到测试二进制。
    #[test]
    fn current_process_command_line_is_read_back_from_the_peb() {
        let command_line = process_command_line(std::process::id()).expect("读取自身命令行失败");
        let executable_name = std::env::current_exe()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        assert!(
            command_line.to_ascii_lowercase().contains(&executable_name),
            "命令行里应包含自身可执行文件名：{command_line}"
        );
    }

    #[test]
    fn windows_argv_keeps_quoted_directory_values_together() {
        let arguments = command_line_arguments(
            r#""C:\Program Files\Codex\ChatGPT.exe" --user-data-dir "C:\a path\instance" --remote-debugging-port=52106"#,
        )
        .unwrap();
        assert_eq!(
            arguments,
            [
                r"C:\Program Files\Codex\ChatGPT.exe",
                "--user-data-dir",
                r"C:\a path\instance",
                "--remote-debugging-port=52106",
            ]
        );
    }

    #[test]
    #[ignore = "仅由 owned_child_environment_and_owner_are_read_from_held_handles 启动"]
    fn stop_identity_child_process() {
        if std::env::var_os("CODEX_PLUS_STOP_IDENTITY_TEST_CHILD")
            != Some(OsString::from("owned-helper"))
        {
            return;
        }
        use std::io::Read;
        let mut bytes = Vec::new();
        std::io::stdin().read_to_end(&mut bytes).unwrap();
    }

    #[test]
    fn owned_child_environment_and_owner_are_read_from_held_handles() {
        use std::os::windows::process::CommandExt;
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};

        struct OwnedTestChild(Child);
        impl Drop for OwnedTestChild {
            fn drop(&mut self) {
                // Child 的原始进程句柄只指向本测试明确创建的 helper。
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let fixture_root = std::env::temp_dir().join("codex-stop-identity-fixture");
        let app_data = fixture_root.join("app-data");
        let user_data = fixture_root.join("user-data");
        let mut child = OwnedTestChild(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "windows_integration::tests::stop_identity_child_process",
                    "--ignored",
                    "--nocapture",
                ])
                .env_clear()
                .env("CODEX_PLUS_STOP_IDENTITY_TEST_CHILD", "owned-helper")
                .env("APPDATA", &app_data)
                .env("CODEX_ELECTRON_USER_DATA_PATH", &user_data)
                .env("CODEX_ELECTRON_AGENT_RUN_ID", "owned-agent")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap(),
        );
        let held = VerifiedStopProcess::capture(child.0.id(), false)
            .unwrap()
            .unwrap();
        assert!(held.is_alive().unwrap());
        let tracked = TrackedWindowsProcess::capture(child.0.id(), &std::env::current_exe().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(tracked.exit_code().unwrap(), None);
        assert_eq!(child_process_birth_id(&child.0), Some(held.birth_id));
        let environment = held.stop_environment().unwrap();
        assert_eq!(
            environment.app_data.as_deref(),
            app_data.to_str()
        );
        assert_eq!(
            environment.user_data.as_deref(),
            user_data.to_str()
        );
        assert_eq!(environment.agent_run_id.as_deref(), Some("owned-agent"));
        let manager = VerifiedStopProcess::capture(std::process::id(), false)
            .unwrap()
            .unwrap();
        assert_eq!(held.stop_owner().unwrap(), manager.stop_owner().unwrap());
        drop(child.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if child.0.try_wait().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "本次测试 helper 未在宽限内退出");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!held.is_alive().unwrap());
        assert_eq!(tracked.exit_code().unwrap(), Some(0));
    }
}
