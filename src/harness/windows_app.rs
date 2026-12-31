//! Native Windows package registration and activation for the desktop clients.
use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr::null_mut,
};

use windows_sys::Win32::{
    Foundation::{
        APPMODEL_ERROR_NO_PACKAGE, CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER,
        ERROR_SUCCESS, GetLastError,
    },
    Security::{TOKEN_DUPLICATE, TOKEN_QUERY},
    Storage::Packaging::Appx::{
        GetPackageFamilyName, GetPackagesByPackageFamily, PACKAGE_FAMILY_NAME_MAX_LENGTH,
    },
    System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
    UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
};

use super::matching_windows_process;
use crate::agent_config::ConfigResult;

const CODEX_FAMILY: &str = "OpenAI.Codex_2p2nqsd0c76g0";
const CODEX_AUMID: &str = "OpenAI.Codex_2p2nqsd0c76g0!App";
const CLAUDE_FAMILY: &str = "Claude_pzs8sxrjxfjjc";
const CLAUDE_AUMID: &str = "Claude_pzs8sxrjxfjjc!Claude";
const CHECK_RUNNING: &str = "无法确认 Microsoft Store 版 ChatGPT 已退出";

pub(super) fn check_claude_installed() -> ConfigResult<()> {
    match package_registered(CLAUDE_FAMILY) {
        Ok(true) => Ok(()),
        Ok(false) => Err(
            "当前用户未安装受支持的 Claude Desktop MSIX；非打包版请指定 ANEW_CLAUDE_EXE，未写入配置",
        ),
        Err(()) => Err("无法确认 Claude Desktop MSIX 是否已安装，未写入配置"),
    }
}

pub(super) fn activate_claude() -> ConfigResult<()> {
    activate(CLAUDE_AUMID).map_err(|()| "未能发起 Claude Desktop 启动；配置已记录，可还原")
}

pub(super) struct CodexStoreApp;

impl CodexStoreApp {
    pub(super) fn check_launch(&self) -> ConfigResult<()> {
        match package_registered(CODEX_FAMILY) {
            Ok(true) => self.check_closed(),
            Ok(false) => Err("当前用户未安装 Microsoft Store 版 ChatGPT（Codex），未写入配置"),
            Err(()) => Err("无法确认 Microsoft Store 版 ChatGPT 是否已安装，未写入配置"),
        }
    }

    pub(super) fn check_closed(&self) -> ConfigResult<()> {
        if matching_windows_process("ChatGPT", has_codex_package)? {
            return Err("请完全退出 Microsoft Store 版 ChatGPT 后再执行；anew 不会强制关闭客户端");
        }
        Ok(())
    }

    pub(super) fn activate(&self) -> ConfigResult<()> {
        activate(CODEX_AUMID)
            .map_err(|()| "未能发起 Microsoft Store 版 ChatGPT 启动；配置已记录，可还原")
    }
}

fn package_registered(family: &str) -> Result<bool, ()> {
    let family = wide(family);
    let mut count = 0;
    let mut len = 0;
    // A size-only query of registrations for the current user.
    let status = unsafe {
        GetPackagesByPackageFamily(
            family.as_ptr(),
            &mut count,
            null_mut(),
            &mut len,
            null_mut(),
        )
    };
    match status {
        ERROR_SUCCESS | ERROR_INSUFFICIENT_BUFFER => Ok(count > 0),
        _ => Err(()),
    }
}

fn activate(aumid: &str) -> Result<(), ()> {
    let explorer = wide("explorer.exe");
    let app = wide(&format!(r"shell:AppsFolder\{aumid}"));
    // Activate the registered app through the shell, not an EXE or execution alias.
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            std::ptr::null(),
            explorer.as_ptr(),
            app.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        return Err(());
    }
    Ok(())
}

fn has_codex_package(pid: u32) -> ConfigResult<bool> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return if GetLastError() == ERROR_INVALID_PARAMETER {
                Ok(false) // Exited since the process snapshot.
            } else {
                Err(CHECK_RUNNING)
            };
        }
        let mut family = [0; PACKAGE_FAMILY_NAME_MAX_LENGTH as usize + 1];
        let mut len = family.len() as u32;
        let status = GetPackageFamilyName(process, &mut len, family.as_mut_ptr());
        CloseHandle(process);
        match status {
            ERROR_SUCCESS => {
                Ok(OsString::from_wide(&family[..len as usize - 1])
                    .eq_ignore_ascii_case(CODEX_FAMILY))
            }
            APPMODEL_ERROR_NO_PACKAGE => Ok(false),
            _ => Err(CHECK_RUNNING),
        }
    }
}

pub(super) fn codex_home() -> ConfigResult<PathBuf> {
    let configured = desktop_codex_home_variable()?;
    let home = directories::BaseDirs::new().ok_or("无法确定 Windows 用户主目录")?;
    resolve_home(home.home_dir(), configured)
}

fn desktop_codex_home_variable() -> ConfigResult<Option<OsString>> {
    const ERROR: &str = "无法读取 Windows 桌面环境的 CODEX_HOME，未写入配置";
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        ) == 0
        {
            return Err(ERROR);
        }
        let mut block = null_mut();
        // Windows expands user/system variables without inheriting this terminal's environment.
        let created = CreateEnvironmentBlock(&mut block, token, 0);
        CloseHandle(token);
        if created == 0 {
            return Err(ERROR);
        }
        // SAFETY: Windows returns NUL-terminated UTF-16 entries, followed by an empty entry.
        let mut entry = block.cast::<u16>();
        let mut result = None;
        while *entry != 0 {
            let mut len = 0;
            while *entry.add(len) != 0 {
                len += 1;
            }
            if let Some(value) = codex_home_entry(std::slice::from_raw_parts(entry, len)) {
                result = Some(value);
                break;
            }
            entry = entry.add(len + 1);
        }
        DestroyEnvironmentBlock(block);
        Ok(result)
    }
}

fn codex_home_entry(entry: &[u16]) -> Option<OsString> {
    let split = entry.iter().position(|&ch| ch == u16::from(b'='))?;
    OsString::from_wide(&entry[..split])
        .eq_ignore_ascii_case("CODEX_HOME")
        .then(|| OsString::from_wide(&entry[split + 1..]))
}

fn resolve_home(profile: &Path, configured: Option<OsString>) -> ConfigResult<PathBuf> {
    let Some(configured) = configured.filter(|value| !value.is_empty()) else {
        return crate::codex::default_home(profile);
    };
    let path = PathBuf::from(configured);
    if !path.is_absolute() {
        return Err("Windows 桌面环境的 CODEX_HOME 必须是绝对路径");
    }
    match path.canonicalize() {
        Ok(dir) if dir.is_dir() => Ok(dir),
        _ => Err("Windows 桌面环境的 Codex 配置目录不可用"),
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_codex_home_from_a_native_environment_entry() {
        let entry = |text: &str| codex_home_entry(&text.encode_utf16().collect::<Vec<_>>());
        assert_eq!(
            entry(r"Codex_Home=C:\工作=配置"),
            Some(r"C:\工作=配置".into())
        );
        assert_eq!(entry("CODEX_HOME="), Some(OsString::new()));
        assert_eq!(entry(r"CODEX_HOME_BACKUP=C:\backup"), None);
        assert_eq!(entry(r"=C:=C:\work"), None);
    }

    #[test]
    fn uses_the_native_home_or_the_configured_desktop_home() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().canonicalize().unwrap();
        assert_eq!(
            resolve_home(&profile, None).unwrap(),
            profile.join(".codex")
        );
        assert!(!profile.join(".codex").exists());
        assert!(resolve_home(&profile, Some("relative".into())).is_err());
        assert!(resolve_home(&profile, Some(profile.join("missing").into())).is_err());
        let desktop_home = profile.join("configured-桌面");
        std::fs::create_dir(&desktop_home).unwrap();
        assert_eq!(
            resolve_home(&profile, Some(desktop_home.clone().into())).unwrap(),
            desktop_home
        );
    }
}
