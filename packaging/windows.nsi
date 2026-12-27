Unicode true
RequestExecutionLevel user

!include "MUI2.nsh"
!include "x64.nsh"

!define UninstallKey "Software\Microsoft\Windows\CurrentVersion\Uninstall\anew-setup"
!define PanelLink "$SMPROGRAMS\anew Settings.lnk"

# A delete-on-close lock file under LocalAppData scopes the lock to this user
# across desktop sessions. Keep its handle until setup (or uninstaller) exits.
!macro LockSetup
    System::Call 'kernel32::CreateFileW(w "$LOCALAPPDATA\anew-setup.lock", i 0x40010000, i 0, p 0, i 4, i 0x04000080, p 0) p.r0'
    ${If} $0 P= -1
        MessageBox MB_OK|MB_ICONSTOP "$(SetupLocked)" /SD IDOK
        SetErrorLevel 1
        Abort
    ${EndIf}
!macroend

# Request write/delete access without sharing before removing anything.
# An executable mapped by a running process cannot be opened for writing.
!macro CheckRemovable Path
    System::Call 'kernel32::CreateFileW(w "${Path}", i 0x40010000, i 0, p 0, i 3, i 0, p 0) p.r0 ?e'
    Pop $1
    ${If} $0 P= -1
    ${AndIf} $1 != 2 ; ERROR_FILE_NOT_FOUND: an earlier attempt may have removed it
        Goto failed
    ${EndIf}
    ${IfNot} $0 P= -1
        System::Call 'kernel32::CloseHandle(p r0)'
    ${EndIf}
!macroend

Name "anew"
OutFile "${SETUP}"
InstallDir "$LOCALAPPDATA\Programs\anew"
VIProductVersion "${VERSION}.0"

!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION OpenPanel
!define MUI_FINISHPAGE_RUN_TEXT "$(OpenPanelText)"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

LangString OpenPanelText ${LANG_ENGLISH} "Open the anew settings panel"
LangString OpenPanelText ${LANG_SIMPCHINESE} "打开 anew 设置面板"
LangString NeedX64 ${LANG_ENGLISH} "This setup requires Windows on an x64 (AMD64) processor."
LangString NeedX64 ${LANG_SIMPCHINESE} "此安装程序需要使用 x64（AMD64）处理器的 Windows。"
LangString SetupLocked ${LANG_ENGLISH} "Another anew installation or removal is open, or the installation lock cannot be created."
LangString SetupLocked ${LANG_SIMPCHINESE} "另一个 anew 安装或卸载程序正在运行，或无法创建安装锁。"
LangString AlreadyInstalled ${LANG_ENGLISH} "anew is already installed through this setup. Uninstall it in Windows Settings before reinstalling."
LangString AlreadyInstalled ${LANG_SIMPCHINESE} "已通过此安装程序安装 anew。重新安装前，请先在 Windows 设置中卸载。"
LangString OccupiedFolder ${LANG_ENGLISH} "Choose a new or empty installation folder. Nothing was overwritten:$\r$\n$INSTDIR"
LangString OccupiedFolder ${LANG_SIMPCHINESE} "请选择新的或空的安装目录。未覆盖任何文件：$\r$\n$INSTDIR"
LangString OccupiedShortcut ${LANG_ENGLISH} "The Start menu shortcut already exists. Remove the old installation or shortcut before installing: ${PanelLink}"
LangString OccupiedShortcut ${LANG_SIMPCHINESE} "开始菜单快捷方式已存在。请先卸载旧版本或删除旧快捷方式：${PanelLink}"
LangString InstallFailed ${LANG_ENGLISH} "Could not install anew in $INSTDIR or register it for the current user."
LangString InstallFailed ${LANG_SIMPCHINESE} "无法将 anew 安装到 $INSTDIR 或为当前用户注册。"
LangString OpenFailed ${LANG_ENGLISH} "Could not start the panel. Try anew Settings from the Start menu."
LangString OpenFailed ${LANG_SIMPCHINESE} "无法启动面板。请从开始菜单打开 anew Settings。"
LangString UninstallFailed ${LANG_ENGLISH} "Could not uninstall anew from $INSTDIR. Close the settings window and any running anew commands, then try again."
LangString UninstallFailed ${LANG_SIMPCHINESE} "无法从 $INSTDIR 卸载 anew。请关闭设置窗口并结束仍在运行的 anew 命令，然后重试。"
LangString UninstallRegistrationFailed ${LANG_ENGLISH} "Could not remove the Windows uninstall entry. The uninstaller was kept for retry."
LangString UninstallRegistrationFailed ${LANG_SIMPCHINESE} "无法移除 Windows 卸载项。已保留卸载程序，可重试。"
LangString UninstallCleanupFailed ${LANG_ENGLISH} "The application was removed, but the uninstaller could not be deleted from $INSTDIR."
LangString UninstallCleanupFailed ${LANG_SIMPCHINESE} "应用已移除，但无法删除 $INSTDIR 中的卸载程序。"

Function .onInit
    SetShellVarContext current
    ${IfNot} ${IsNativeAMD64}
        MessageBox MB_OK|MB_ICONSTOP "$(NeedX64)" /SD IDOK
        SetErrorLevel 1
        Abort
    ${EndIf}
    !insertmacro LockSetup
    SetRegView 64
    ReadRegStr $0 HKCU "${UninstallKey}" "InstallLocation"
    ${If} $0 != ""
        MessageBox MB_OK|MB_ICONSTOP "$(AlreadyInstalled)" /SD IDOK
        SetErrorLevel 1
        Abort
    ${EndIf}
FunctionEnd

Section
    IfFileExists "${PanelLink}" shortcutOccupied
    IfFileExists "$INSTDIR" 0 install
    FindFirst $0 $1 "$INSTDIR\*"
    IfErrors folderOccupied
    checkEntry:
        StrCmp $1 "." nextEntry
        StrCmp $1 ".." nextEntry
        FindClose $0
        Goto folderOccupied
    nextEntry:
        FindNext $0 $1
        IfErrors 0 checkEntry
        FindClose $0

    install:
        ClearErrors
        SetOutPath "$INSTDIR"
        IfErrors failed
        File /oname=anew.exe "${BINARY}"
        IfErrors rollback
        File /oname=anew-settings.exe "${SETTINGS}"
        IfErrors rollback
!ifdef WEBVIEW_LOADER
        File /oname=WebView2Loader.dll "${WEBVIEW_LOADER}"
        IfErrors rollback
!endif
        File /oname=LICENSE "${LICENSE}"
        IfErrors rollback
        WriteUninstaller "$INSTDIR\Uninstall.exe"
        IfErrors rollback
        CreateShortcut "${PanelLink}" "$INSTDIR\anew-settings.exe"
        IfErrors rollback
        WriteRegStr HKCU "${UninstallKey}" "DisplayName" "anew"
        WriteRegStr HKCU "${UninstallKey}" "DisplayVersion" "${VERSION}"
        WriteRegStr HKCU "${UninstallKey}" "DisplayIcon" "$\"$INSTDIR\anew-settings.exe$\""
        WriteRegStr HKCU "${UninstallKey}" "UninstallString" "$\"$INSTDIR\Uninstall.exe$\""
        WriteRegStr HKCU "${UninstallKey}" "InstallLocation" "$INSTDIR"
        WriteRegDWORD HKCU "${UninstallKey}" "NoModify" 1
        WriteRegDWORD HKCU "${UninstallKey}" "NoRepair" 1
        IfErrors rollback
        Goto done

    rollback:
        DeleteRegKey HKCU "${UninstallKey}"
        Delete "${PanelLink}"
        Delete "$INSTDIR\Uninstall.exe"
        Delete "$INSTDIR\LICENSE"
!ifdef WEBVIEW_LOADER
        Delete "$INSTDIR\WebView2Loader.dll"
!endif
        Delete "$INSTDIR\anew-settings.exe"
        Delete "$INSTDIR\anew.exe"
        SetOutPath "$TEMP"
        RMDir "$INSTDIR"
    failed:
        MessageBox MB_OK|MB_ICONSTOP "$(InstallFailed)" /SD IDOK
        SetErrorLevel 1
        Abort
    shortcutOccupied:
        MessageBox MB_OK|MB_ICONSTOP "$(OccupiedShortcut)" /SD IDOK
        SetErrorLevel 1
        Abort
    folderOccupied:
        MessageBox MB_OK|MB_ICONSTOP "$(OccupiedFolder)" /SD IDOK
        SetErrorLevel 1
        Abort
    done:
SectionEnd

Function OpenPanel
    Exec '"$INSTDIR\anew-settings.exe"'
    IfErrors 0 +2
    MessageBox MB_OK|MB_ICONSTOP "$(OpenFailed)"
FunctionEnd

Function un.onInit
    SetShellVarContext current
    !insertmacro LockSetup
    SetRegView 64
FunctionEnd

Section "Uninstall"
    ReadRegStr $0 HKCU "${UninstallKey}" "InstallLocation"
    StrCmp $0 "$INSTDIR" 0 failed

    !insertmacro CheckRemovable "$INSTDIR\anew.exe"
    !insertmacro CheckRemovable "$INSTDIR\anew-settings.exe"
    !insertmacro CheckRemovable "$INSTDIR\LICENSE"
!ifdef WEBVIEW_LOADER
    !insertmacro CheckRemovable "$INSTDIR\WebView2Loader.dll"
!endif
    !insertmacro CheckRemovable "${PanelLink}"
    !insertmacro CheckRemovable "$INSTDIR\Uninstall.exe"

    ClearErrors
    Delete "$INSTDIR\anew.exe"
    IfErrors failed
    Delete "$INSTDIR\anew-settings.exe"
    IfErrors failed
    Delete "$INSTDIR\LICENSE"
    IfErrors failed
!ifdef WEBVIEW_LOADER
    Delete "$INSTDIR\WebView2Loader.dll"
    IfErrors failed
!endif
    Delete "${PanelLink}"
    IfErrors failed
    DeleteRegKey HKCU "${UninstallKey}"
    IfErrors registrationFailed
    Delete "$INSTDIR\Uninstall.exe"
    IfErrors cleanupFailed
    SetOutPath "$TEMP"
    RMDir "$INSTDIR" ; Leave files not installed by this package alone.
    Goto done
    failed:
        MessageBox MB_OK|MB_ICONSTOP "$(UninstallFailed)" /SD IDOK
        SetErrorLevel 1
        Abort
    registrationFailed:
        MessageBox MB_OK|MB_ICONSTOP "$(UninstallRegistrationFailed)" /SD IDOK
        SetErrorLevel 1
        Abort
    cleanupFailed:
        MessageBox MB_OK|MB_ICONSTOP "$(UninstallCleanupFailed)" /SD IDOK
        SetErrorLevel 1
        Abort
    done:
SectionEnd
