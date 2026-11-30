Unicode true
!include "MUI2.nsh"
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
Var ExistingInstall
Var HadDesktopEntry
Var LegacyDeleteTries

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
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Codex++ 仍在运行（$1）。请从系统托盘退出 Codex++、关闭多开实例，等待后台服务清理完成后点“重试”。$\n$\n点“取消”会中止本次安装。" IDRETRY wait_retry IDCANCEL wait_cancel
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

Section "Install"
  SetOutPath "$INSTDIR"
  ; 与 Rust 安装入口共用卸载登记，必须在本轮写登记之前判断是否覆盖升级。
  ReadRegStr $ExistingInstall HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "InstallLocation"
  StrCmp $ExistingInstall "" 0 existing_install_checked
  ReadRegStr $ExistingInstall HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex++" "InstallLocation"
  existing_install_checked:

  Push "codex-plus-plus.exe"
  Call WaitForProcessExit
  Push "codex-plus-plus-manager.exe"
  Call WaitForProcessExit

  ; 双程序版本升级时只保留统一应用。旧管理工具可能在本安装器被拉起后
  ; 才真正退出（更新入口本身就跑在 manager 里），WaitForProcessExit 看到
  ; 进程名消失时文件锁未必立刻释放，Delete 会静默失败；此处再轮询重试，
  ; 而不是一次失败就把整次安装 Abort 掉（issue #2460）。
  StrCpy $LegacyDeleteTries 0
  legacy_binary_delete_loop:
  Delete "$INSTDIR\codex-plus-plus-manager.exe"
  IfFileExists "$INSTDIR\codex-plus-plus-manager.exe" 0 legacy_binary_removed
    IntOp $LegacyDeleteTries $LegacyDeleteTries + 1
    IntCmp $LegacyDeleteTries 20 legacy_binary_delete_failed
    Sleep 500
    Goto legacy_binary_delete_loop
  legacy_binary_delete_failed:
    MessageBox MB_OK|MB_ICONSTOP "旧管理工具仍被占用。请退出 Codex++ 后重新安装。"
    Abort
  legacy_binary_removed:
  ; 上次升级挪开的旧 exe（见下）：占着它的 MCP 子进程多半已经退出，这次顺手删掉，删不掉的留到下次。
  Delete "$INSTDIR\codex-plus-plus.exe.*.old"
  ; 主 exe 同样先轮询删除再 File：进程退出后文件锁未必立刻释放，且 Delete 静默
  ; 失败会让 File 直接弹出系统级“无权限操作/无法写入”对话框，用户误以为缺权限
  ; 去找管理员提权（issue #3061）。这里换成明确的中文提示，覆盖进程占用、杀软
  ; 锁定与装进系统目录三种成因，可重试而不是一次失败就中止。
  StrCpy $LegacyDeleteTries 0
  main_binary_delete_loop:
  Delete "$INSTDIR\codex-plus-plus.exe"
  IfFileExists "$INSTDIR\codex-plus-plus.exe" 0 main_binary_removed
    ; Codex / Claude 拉起的 MCP 子进程还在跑旧 exe（issue #3153）：运行中的 exe 删不掉，但能改名。
    ; 挪到一边再写新文件，那些子进程继续用旧映像，宿主下次拉起时就是新版。
    ; 改名目标带重试计数：上次留下、仍被占用的同名旧文件不会挡住这次。
    Rename "$INSTDIR\codex-plus-plus.exe" "$INSTDIR\codex-plus-plus.exe.$LegacyDeleteTries.old"
    IfFileExists "$INSTDIR\codex-plus-plus.exe" 0 main_binary_removed
    IntOp $LegacyDeleteTries $LegacyDeleteTries + 1
    IntCmp $LegacyDeleteTries 20 main_binary_delete_failed
    Sleep 500
    Goto main_binary_delete_loop
  main_binary_delete_failed:
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "无法替换 codex-plus-plus.exe：文件仍被占用或无写入权限。请确认已从系统托盘退出 Codex++（或在任务管理器结束 codex-plus-plus.exe）；若仍失败，请检查杀毒软件是否锁定该文件。若安装目录在 Program Files 等系统目录，普通权限无法写入，请改用默认安装目录或以管理员身份运行安装器。$\n$\n点“重试”继续等待，点“取消”中止安装。" IDRETRY main_binary_delete_retry IDCANCEL main_binary_abort
  main_binary_delete_retry:
    ; 重试要重新计数，否则计数已过 20，IntCmp 不再命中，会无提示地一直轮询。
    StrCpy $LegacyDeleteTries 0
    Goto main_binary_delete_loop
  main_binary_abort:
    Abort
  main_binary_removed:
  File "${ROOT}\dist\windows\app\codex-plus-plus.exe"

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

  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKCU "Software\Codex++" "InstallDir" "$INSTDIR"
  ; 卸载项键名统一到运行时的正式键 CodexPlusPlus（issue #2339）。
  ; 运行时 install/windows.rs 把 Uninstall\CodexPlusPlus 当正式键、Uninstall\Codex++
  ; 当 legacy；这里若继续写 Codex++，经安装器装过又被管理工具碰过的机器会留下两条
  ; 卸载项，而运行时装过、之后走 NSIS 卸载的机器永远删不掉 CodexPlusPlus 那条。
  ; 写之前先清掉 legacy 键：存量用户靠这一步收尸，别删。
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Codex++"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "DisplayName" "Codex++"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "Publisher" "BigPizzaV3"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "DisplayIcon" "$INSTDIR\codex-plus-plus.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\CodexPlusPlus" "UninstallString" "$INSTDIR\uninstall.exe"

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

  Delete "$DESKTOP\Codex++.lnk"
  Delete "$DESKTOP\Codex++ 管理工具.lnk"
  Delete "$DESKTOP\Codex++ 绠＄悊宸ュ叿.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++.lnk"
  Delete "$SMPROGRAMS\Codex++\卸载 Codex++.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++ 管理工具.lnk"
  Delete "$SMPROGRAMS\Codex++\Codex++ 绠＄悊宸ュ叿.lnk"
  Delete "$SMPROGRAMS\Codex++\卸载 Codex++.lnk"
  RMDir "$SMPROGRAMS\Codex++"

  Delete "$INSTDIR\codex-plus-plus.exe"
  Delete "$INSTDIR\codex-plus-plus-manager.exe"
  Delete "$INSTDIR\codex-plus-plus.exe.*.old"

  ; NSIS 的 Delete 遇到被占用文件会静默失败，用户会误以为卸载干净。
  ; 残留检测提示用户先从托盘退出，避免“卸载后重装”继续失败（issue #2362）。
  IfFileExists "$INSTDIR\codex-plus-plus.exe" 0 +2
    MessageBox MB_OK|MB_ICONEXCLAMATION "Codex++ 仍被占用，未能删除。请从系统托盘退出 Codex++（或结束该进程）后重新卸载或安装。"

  Delete "$INSTDIR\uninstall.exe"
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
SectionEnd
