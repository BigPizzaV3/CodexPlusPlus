Unicode true
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "StrFunc.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
${Using:StrFunc} StrStr
${Using:StrFunc} UnStrStr

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef ARCH
  !define ARCH "x64"
!endif
!define ROOT "..\..\.."

Name "Codex++"
OutFile "${ROOT}\dist\windows\CodexPlusPlus-${VERSION}-windows-${ARCH}-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\Codex++"
; 沿用旧安装目录登记，覆盖升级继续安装到原目录。
InstallDirRegKey HKCU "Software\Codex++" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma
CRCCheck force
AllowSkipFiles off
Var ExistingInstall
Var HadDesktopEntry
Var BackupTries
Var StageDir

!define MUI_ICON "${ROOT}\apps\codex-plus-manager\src-tauri\icons\icon.ico"
!define MUI_UNICON "${ROOT}\apps\codex-plus-manager\src-tauri\icons\icon.ico"

!insertmacro MUI_PAGE_WELCOME
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirectoryPageLeave
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

; 安装包的版本资源（#3148）：没有它时文件属性里产品名、版本都是空的，
; 按产品名放行软件的企业管控会把新版本安装包拦下。
; VIProductVersion 只收 X.X.X.X：由构建脚本按 VERSION 算好传 VI_VERSION（去掉预发布后缀），
; 没传（本地手动编译）时用 0.0.0.0，不让版本资源挡住编译。
!ifndef VI_VERSION
  !define VI_VERSION "0.0.0.0"
!endif
VIProductVersion "${VI_VERSION}"
VIFileVersion "${VI_VERSION}"
!macro CODEX_PLUS_VERSION_KEYS LANG
  VIAddVersionKey /LANG=${LANG} "ProductName" "Codex++"
  VIAddVersionKey /LANG=${LANG} "FileDescription" "Codex++ Setup"
  VIAddVersionKey /LANG=${LANG} "CompanyName" "BigPizzaV3"
  VIAddVersionKey /LANG=${LANG} "LegalCopyright" "Copyright (c) BigPizzaV3"
  VIAddVersionKey /LANG=${LANG} "ProductVersion" "${VERSION}"
  VIAddVersionKey /LANG=${LANG} "FileVersion" "${VERSION}"
  VIAddVersionKey /LANG=${LANG} "OriginalFilename" "CodexPlusPlus-${VERSION}-windows-${ARCH}-setup.exe"
!macroend
!insertmacro CODEX_PLUS_VERSION_KEYS ${LANG_SIMPCHINESE}
!insertmacro CODEX_PLUS_VERSION_KEYS ${LANG_ENGLISH}

; 架构检查：装错包时直接提示并退出，不装上一个启动不了的程序。
; arm64 包只能装在 ARM64 设备上；x64 包在 Windows 11 ARM64 上可经模拟运行（已有 ARM64 用户这样用），只拦 32 位系统。
; 静默安装（/S，更新器）时消息框按 /SD 自动确认，直接中止。
Function .onInit
!if "${ARCH}" == "arm64"
  ${IfNot} ${IsNativeARM64}
    MessageBox MB_OK|MB_ICONSTOP "此安装包仅适用于 Windows ARM64 设备，请下载 x64 版本（windows-x64-setup.exe）。" /SD IDOK
    Abort
  ${EndIf}
!else
  ${IfNot} ${IsNativeAMD64}
  ${AndIfNot} ${IsNativeARM64}
    MessageBox MB_OK|MB_ICONSTOP "此安装包需要 64 位 Windows（x64 或 ARM64）。" /SD IDOK
    Abort
  ${EndIf}
!endif
FunctionEnd

; 主程序退出时负责恢复系统浏览器及清理后台服务，安装器不能强制结束进程。
; 每 500ms 检查一次；10 秒仍未退出时提示从托盘退出，再重试或取消安装/卸载。
; 确认进程退出后再补 500ms 文件锁释放缓冲，避免 File/Delete 撞上残留锁（issue #2362）。
;
; 只等 Codex++ 自己（管理界面、多开实例）。Codex / Claude 等程序按各自配置拉起的
; `codex-plus-plus.exe --codex-plus-<名称>-mcp` 子进程归那些程序管，Codex++ 退出后照样在跑，
; 托盘里也找不到；按进程名一律等待会一直弹「请从托盘退出」，点取消又中止整次更新（issue #3153）。
; 所以先用 PowerShell 按命令行排除这类 MCP 子进程；PowerShell 不可用时退回 tasklist 按进程名判断。
; tasklist 判据用输出 + 字符串包含，不用其退出码（实测 Win11 无匹配仍返回 0），
; 也不用 cmd 管道 find（PATH 里的 Unix find.exe 会劫持、多层引号易变形）。
!macro WAIT_FOR_PROCESS_EXIT UNFUNC UNSTR
  Function ${UNFUNC}
    Pop $1
    StrCpy $2 0
  wait_loop:
    ; nsExec 直接 CreateProcess，不经 cmd；外层用反引号，里面的单双引号都不用转义，$$ 是字面 $。
    nsExec::ExecToStack `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "$$ErrorActionPreference='Stop'; $$n=@(Get-CimInstance Win32_Process -Filter 'Name=''$1''' | Where-Object { $$_.CommandLine -notmatch '--codex-plus-[a-z0-9-]*-mcp' }).Count; 'CODEX_PLUS_RUNNING=' + $$n"`
    Pop $0
    Pop $9
    StrCmp $0 "0" 0 wait_tasklist
    !if "${UNSTR}" == ""
      ${StrStr} $8 "$9" "CODEX_PLUS_RUNNING="
    !else
      ${UnStrStr} $8 "$9" "CODEX_PLUS_RUNNING="
    !endif
    StrCmp $8 "" wait_tasklist 0
    StrCpy $8 $8 "" 19
    IntOp $8 $8 + 0
    IntCmp $8 0 wait_done wait_done wait_running
  wait_tasklist:
    nsExec::ExecToStack '$SYSDIR\tasklist.exe /FI "IMAGENAME eq $1" /NH'
    Pop $0
    Pop $9
    !if "${UNSTR}" == ""
      ${StrStr} $8 "$9" "$1"
    !else
      ${UnStrStr} $8 "$9" "$1"
    !endif
    StrCmp $8 "" wait_done 0
  wait_running:
    IntOp $2 $2 + 1
    IntCmp $2 20 wait_prompt 0 wait_prompt
    Sleep 500
    Goto wait_loop
  wait_prompt:
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Codex++ 仍在运行（$1）。请从系统托盘退出 Codex++、关闭多开实例，等待后台服务清理完成后点“重试”。$\n$\n点“取消”会中止本次操作。" /SD IDCANCEL IDRETRY wait_retry IDCANCEL wait_cancel
  wait_retry:
    StrCpy $2 0
    Goto wait_loop
  wait_cancel:
    Abort
  wait_done:
    Sleep 500
  FunctionEnd
!macroend
!insertmacro WAIT_FOR_PROCESS_EXIT WaitForProcessExit ""
!insertmacro WAIT_FOR_PROCESS_EXIT un.WaitForProcessExit un.

; 安装目录若被手动改到 Program Files 等系统目录，普通权限写不进
; codex-plus-plus.exe，安装时报“无权限操作”并要求提权（issue #3061）。
; 默认目录在用户目录下无需提权；发现是系统目录时先提示，默认回到目录页改选，
; 而不是装到一半失败。以管理员身份运行、确实要装到系统目录的用户仍可选「是」继续。
Function DirectoryPageLeave
  StrLen $3 "$PROGRAMFILES64"
  StrCpy $4 "$INSTDIR" $3
  StrCmp "$4" "$PROGRAMFILES64" 0 protected_dir_check_next
    Call ProtectedDirWarn
    Goto protected_dir_done
  protected_dir_check_next:
  StrLen $3 "$PROGRAMFILES"
  StrCpy $4 "$INSTDIR" $3
  StrCmp "$4" "$PROGRAMFILES" 0 protected_dir_done
    Call ProtectedDirWarn
  protected_dir_done:
FunctionEnd

Function ProtectedDirWarn
  MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "所选安装目录位于系统目录（Program Files），普通权限无法替换其中的程序文件，安装时会报“无权限操作”。$\n$\n建议保持默认安装目录（用户目录下，无需管理员权限），或改选其他非系统目录。$\n$\n仍要安装到这里吗？（需要以管理员身份运行安装器）" IDYES protected_dir_confirmed
    Abort
  protected_dir_confirmed:
FunctionEnd

; 解包中止也只清理本次暂存的新文件。回滚未完成时，保留 previous-* 和所在目录。
Function .onInstFailed
  StrCmp $StageDir "" staged_cleanup_done
  SetOutPath "$INSTDIR"
  Delete "$StageDir\codex-plus-plus.exe"
  Delete "$StageDir\uninstall.exe"
  RMDir "$StageDir"
  staged_cleanup_done:
FunctionEnd

Section "Install"
  ; 与 Rust 安装入口共用卸载登记，必须在本轮写登记之前判断是否覆盖升级。
  ReadRegStr $ExistingInstall HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "InstallLocation"
  StrCmp $ExistingInstall "" 0 existing_install_checked
  ReadRegStr $ExistingInstall HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex++" "InstallLocation"
  existing_install_checked:

  Push "codex-plus-plus.exe"
  Call WaitForProcessExit
  Push "codex-plus-plus-manager.exe"
  Call WaitForProcessExit

  ; 两个新文件都在目标卷解包完成后才动旧版。写入失败不能选“忽略”继续安装。
  ClearErrors
  SetOutPath "$INSTDIR"
  IfErrors stage_failed
  GetTempFileName $0 "$INSTDIR"
  IfErrors stage_failed
  Delete "$0"
  IfErrors stage_failed
  CreateDirectory "$0"
  IfErrors stage_failed
  StrCpy $StageDir "$0"
  SetOutPath "$StageDir"
  IfErrors stage_failed
  SetOverwrite on
  File "${ROOT}\dist\windows\app\codex-plus-plus.exe"
  IfErrors stage_failed
  IfFileExists "$StageDir\codex-plus-plus.exe" 0 stage_failed
  WriteUninstaller "$StageDir\uninstall.exe"
  IfErrors stage_failed
  IfFileExists "$StageDir\uninstall.exe" 0 stage_failed
  SetOutPath "$INSTDIR"
  IfErrors stage_failed

  ; 旧管理工具退出后锁可能延迟释放（#2460）。保留两份旧程序到切换完成。
  IfFileExists "$INSTDIR\codex-plus-plus-manager.exe" 0 legacy_binary_ready
  StrCpy $BackupTries 0
  legacy_binary_backup_loop:
    ClearErrors
    Rename "$INSTDIR\codex-plus-plus-manager.exe" "$StageDir\previous-manager.exe"
    IfErrors 0 legacy_binary_ready
    IntOp $BackupTries $BackupTries + 1
    IntCmp $BackupTries 20 legacy_binary_backup_failed
    Sleep 500
    Goto legacy_binary_backup_loop
  legacy_binary_backup_failed:
    MessageBox MB_OK|MB_ICONSTOP "旧管理工具仍被占用。请退出 Codex++ 后重新安装。" /SD IDOK
    Abort
  legacy_binary_ready:
  ; 外部客户端的 MCP 可继续使用改名后的旧映像（#3153），主程序被锁时保留重试（#3061）。
  IfFileExists "$INSTDIR\codex-plus-plus.exe" 0 main_binary_ready
  StrCpy $BackupTries 0
  main_binary_backup_loop:
    ClearErrors
    Rename "$INSTDIR\codex-plus-plus.exe" "$StageDir\previous-app.exe"
    IfErrors 0 main_binary_ready
    IntOp $BackupTries $BackupTries + 1
    IntCmp $BackupTries 20 main_binary_backup_failed
    Sleep 500
    Goto main_binary_backup_loop
  main_binary_backup_failed:
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "无法替换 codex-plus-plus.exe：文件仍被占用或无写入权限。请从系统托盘退出 Codex++，检查杀毒软件是否锁定该文件。若安装目录在 Program Files 等系统目录，请改用默认安装目录或以管理员身份运行安装器。$\n$\n点“重试”继续等待，点“取消”中止安装。" /SD IDCANCEL IDRETRY main_binary_backup_retry IDCANCEL restore_previous
  main_binary_backup_retry:
    StrCpy $BackupTries 0
    Goto main_binary_backup_loop
  main_binary_ready:
  IfFileExists "$INSTDIR\uninstall.exe" 0 install_new_files
  ClearErrors
  Rename "$INSTDIR\uninstall.exe" "$StageDir\previous-uninstaller.exe"
  IfErrors restore_previous
  install_new_files:
  ClearErrors
  Rename "$StageDir\uninstall.exe" "$INSTDIR\uninstall.exe"
  IfErrors restore_previous
  Rename "$StageDir\codex-plus-plus.exe" "$INSTDIR\codex-plus-plus.exe"
  IfErrors 0 files_committed
  Rename "$INSTDIR\uninstall.exe" "$StageDir\uninstall.exe"

  ; 每份备份独立恢复。原位置若被其他文件占用，Rename 会保留备份。
  restore_previous:
  IfFileExists "$StageDir\previous-app.exe" 0 +2
    Rename "$StageDir\previous-app.exe" "$INSTDIR\codex-plus-plus.exe"
  IfFileExists "$StageDir\previous-manager.exe" 0 +2
    Rename "$StageDir\previous-manager.exe" "$INSTDIR\codex-plus-plus-manager.exe"
  IfFileExists "$StageDir\previous-uninstaller.exe" 0 +2
    Rename "$StageDir\previous-uninstaller.exe" "$INSTDIR\uninstall.exe"
  IfFileExists "$StageDir\previous-app.exe" rollback_incomplete
  IfFileExists "$StageDir\previous-manager.exe" rollback_incomplete
  IfFileExists "$StageDir\previous-uninstaller.exe" rollback_incomplete
  stage_failed:
    MessageBox MB_OK|MB_ICONSTOP "安装失败，原有程序已保留。请检查磁盘空间和安装目录的写入权限后再试。" /SD IDOK
    Abort
  rollback_incomplete:
    MessageBox MB_OK|MB_ICONSTOP "安装失败，未能完全恢复旧版。请保留以下目录内的 previous-*.exe 备份并手动恢复：$\n$StageDir" /SD IDOK
    Abort

  files_committed:
  Delete "$INSTDIR\codex-plus-plus.exe.*.old"
  Delete "$StageDir\previous-manager.exe"
  Delete "$StageDir\previous-uninstaller.exe"
  Delete "$StageDir\previous-app.exe"
  IfFileExists "$StageDir\previous-app.exe" 0 backup_cleanup_done
    ; 仍由 MCP 使用的旧映像留到下次升级或卸载时再清理。
    ${GetFileName} "$StageDir" $0
    Rename "$StageDir\previous-app.exe" "$INSTDIR\codex-plus-plus.exe.$0.old"
  backup_cleanup_done:
  RMDir "$StageDir"
  StrCpy $StageDir ""

  ; 只迁移确实存在的桌面入口，用户删掉的入口在升级时仍不补建（issue #2376）。
  StrCpy $HadDesktopEntry 0
  IfFileExists "$DESKTOP\Codex++.lnk" desktop_entry_found 0
  IfFileExists "$DESKTOP\Codex++ 管理工具.lnk" desktop_entry_found 0
  IfFileExists "$DESKTOP\Codex++ 绠＄悊宸ュ叿.lnk" desktop_entry_found desktop_entry_checked
  desktop_entry_found:
  StrCpy $HadDesktopEntry 1
  desktop_entry_checked:
  Delete "$DESKTOP\Codex++.lnk"
  Delete "$DESKTOP\Codex++ 管理工具.lnk"
  Delete "$DESKTOP\Codex++ 绠＄悊宸ュ叿.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++ 管理工具.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++ 绠＄悊宸ュ叿.lnk"
  Delete "$SMPROGRAMS\Codex++\卸载 Codex++.lnk"

  StrCmp $ExistingInstall "" desktop_entry_create 0
  StrCmp $HadDesktopEntry 1 desktop_entry_create desktop_entry_done
  desktop_entry_create:
  CreateShortcut "$DESKTOP\Codex++.lnk" "$INSTDIR\codex-plus-plus.exe" "" "$INSTDIR\codex-plus-plus.exe"
  desktop_entry_done:
  CreateDirectory "$SMPROGRAMS\Codex++"
  CreateShortcut "$SMPROGRAMS\Codex++\Codex++.lnk" "$INSTDIR\codex-plus-plus.exe" "" "$INSTDIR\codex-plus-plus.exe"
  CreateShortcut "$SMPROGRAMS\Codex++\卸载 Codex++.lnk" "$INSTDIR\uninstall.exe" "" "$INSTDIR\codex-plus-plus.exe"

  ClearErrors
  WriteRegStr HKCU "Software\Codex++" "InstallDir" "$INSTDIR"
  ; 卸载项键名统一到运行时的正式键 CodexPlusPlus（issue #2339）。
  ; 运行时 install/windows.rs 把 Uninstall\CodexPlusPlus 当正式键、Uninstall\Codex++
  ; 当 legacy；这里若继续写 Codex++，经安装器装过又被管理工具碰过的机器会留下两条
  ; 卸载项，而运行时装过、之后走 NSIS 卸载的机器永远删不掉 CodexPlusPlus 那条。
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "DisplayName" "Codex++"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "Publisher" "BigPizzaV3"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "DisplayIcon" "$INSTDIR\codex-plus-plus.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  ; 确认新卸载命令登记成功后才清理旧键。
  IfErrors +2
    DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex++"

  ; 注册 codexplusplus:// 与 dreamskin:// URL 协议（issue #2354）。
  ; 键名与值同 codex-plus-core 的 install::windows::register_url_protocol 保持一致，
  ; 应用内"修复快捷方式"会以相同键幂等覆盖，两边互不冲突。
  WriteRegStr HKCU "Software\Classes\codexplusplus" "" "URL:Codex++ Import Protocol"
  WriteRegStr HKCU "Software\Classes\codexplusplus" "URL Protocol" ""
  WriteRegStr HKCU "Software\Classes\codexplusplus\shell\open\command" "" '"$INSTDIR\codex-plus-plus.exe" "%1"'
  WriteRegStr HKCU "Software\Classes\dreamskin" "" "URL:DreamSkin Community Theme Protocol"
  WriteRegStr HKCU "Software\Classes\dreamskin" "URL Protocol" ""
  WriteRegStr HKCU "Software\Classes\dreamskin\shell\open\command" "" '"$INSTDIR\codex-plus-plus.exe" "%1"'

  ; 仅迁移已经存在的自有开机项；不补建未启用的项，也不改 watcher.disabled。
  ; 新参数只打开界面，并由主程序检查禁用标记，旧 --debug-port 参数不再承担启动职责。
  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "CodexPlusPlusWatcher"
  StrCmp $0 "" watcher_run_done 0
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "CodexPlusPlusWatcher" '"$INSTDIR\codex-plus-plus.exe" --autostart'
  watcher_run_done:
  IfFileExists "$SMSTARTUP\CodexPlusPlusWatcher.lnk" 0 watcher_shortcut_done
  CreateShortcut "$SMSTARTUP\CodexPlusPlusWatcher.lnk" "$INSTDIR\codex-plus-plus.exe" "--autostart" "$INSTDIR\codex-plus-plus.exe"
  watcher_shortcut_done:

  ; 更新器在主进程退出后等待本安装器完成。只有走到安装段末尾才启动新版本，
  ; 取消、写入失败和回滚路径都会在这里之前 Abort，不会误启动旧版或半成品。
  Exec '"$INSTDIR\codex-plus-plus.exe" --autostart'
SectionEnd

Section "Uninstall"
  Push "codex-plus-plus.exe"
  Call un.WaitForProcessExit
  Push "codex-plus-plus-manager.exe"
  Call un.WaitForProcessExit

  ; 删除主程序前恢复 config.toml：仍指向本机代理 127.0.0.1:57321 时清回官方配置，
  ; 否则卸载后官方 Codex 每次请求都 502（issue #406）。静默卸载同样执行；
  ; 主程序失败也以 0 退出，不阻塞卸载。
  IfFileExists "$INSTDIR\codex-plus-plus.exe" 0 +2
    ExecWait '"$INSTDIR\codex-plus-plus.exe" --codex-plus-uninstall-cleanup'

  ; 外部 MCP 可能一直占用主程序或旧映像。所有程序文件删完之前保留卸载入口。
  uninstall_retry:
  Delete "$INSTDIR\codex-plus-plus.exe.*.old"
  IfFileExists "$INSTDIR\codex-plus-plus.exe.*.old" uninstall_busy
  Delete "$INSTDIR\codex-plus-plus-manager.exe"
  IfFileExists "$INSTDIR\codex-plus-plus-manager.exe" uninstall_busy
  Delete "$INSTDIR\codex-plus-plus.exe"
  IfFileExists "$INSTDIR\codex-plus-plus.exe" uninstall_busy
  Delete "$INSTDIR\uninstall.exe"
  IfFileExists "$INSTDIR\uninstall.exe" uninstall_busy uninstall_removed
  uninstall_busy:
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "程序文件仍被占用或无法删除。请关闭 Codex、Claude 等使用 MCP 的客户端和 Codex++，检查目录权限后点“重试”。点“取消”将保留卸载入口，稍后可再次卸载。" /SD IDCANCEL IDRETRY uninstall_retry IDCANCEL uninstall_cancel
  uninstall_cancel:
    SetErrorLevel 2
    Abort
  uninstall_removed:
  Delete "$DESKTOP\Codex++.lnk"
  Delete "$DESKTOP\Codex++ 管理工具.lnk"
  Delete "$DESKTOP\Codex++ 绠＄悊宸ュ叿.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++.lnk"
  Delete "$SMPROGRAMS\Codex++\卸载 Codex++.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++ 管理工具.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++ 绠＄悊宸ュ叿.lnk"
  RMDir "$SMPROGRAMS\Codex++"
  RMDir "$INSTDIR"

  ; 正式键 + legacy 键都删（issue #2339）：正式键是运行时写入的 CodexPlusPlus，
  ; legacy 是历史安装器和旧版运行时的 Codex++，存量机器上可能两条并存。
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex++"
  DeleteRegKey HKCU "Software\Codex++"

  ; 清理安装器注册的 URL 协议（与 install::windows::uninstall_shortcuts 行为一致）。
  ; 仅删除本产品自有键，不影响用户其他协议注册。
  DeleteRegKey HKCU "Software\Classes\codexplusplus"
  DeleteRegKey HKCU "Software\Classes\dreamskin"

  ; 清理开机自启动项（注册表 Run 与启动文件夹快捷方式）。
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "CodexPlusPlusWatcher"
  Delete "$SMSTARTUP\CodexPlusPlusWatcher.lnk"
SectionEnd
