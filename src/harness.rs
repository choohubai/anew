//! Desktop launcher. The panel never calls this module.
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::{
    agent_config::{Agent, ConfigResult, EditResult, Store},
    claude, codex,
};

#[cfg(windows)]
mod windows_app;

const USAGE: &str = "用法：anew launch claude | anew launch gpt [--import <会话 ID> ...]";

pub fn launch(mut args: impl Iterator<Item = String>) -> EditResult<()> {
    let agent = match args.next().as_deref() {
        Some("claude") => Agent::Claude,
        Some("gpt") => Agent::Gpt,
        _ => return Err(USAGE.into()),
    };
    let threads = match args.next().as_deref() {
        None => Vec::new(),
        Some("--import") if agent == Agent::Gpt => codex::parse_threads(args)?,
        _ => return Err(USAGE.into()),
    };
    let store = Store::local()?;
    store.check_agent_enabled(agent)?;
    match agent {
        Agent::Claude => {
            launch_claude(&store)?;
            println!("已写入所选模型并发起 Claude Desktop 启动；历史由客户端原生导入器确认。");
        }
        Agent::Gpt => {
            #[cfg(windows)]
            if uses_store_app() {
                let app = windows_app::CodexStoreApp;
                let home = windows_app::codex_home()?;
                codex::launch(
                    &store,
                    &home,
                    codex::Target::StoreApp,
                    threads,
                    || app.check_launch(),
                    || app.activate(),
                )?;
                println!("已写入所选模型并发起 Microsoft Store 版 ChatGPT 启动。");
                return Ok(());
            }
            let exe = executable(agent)?;
            let home = isolated_codex_home(&store)?;
            let user_data = home.join("desktop-data");
            if std::fs::symlink_metadata(&user_data).is_ok_and(|meta| !meta.is_dir()) {
                return Err("隔离客户端数据路径不是普通目录".into());
            }
            let thread_count = threads.len();
            codex::launch(
                &store,
                &home,
                codex::Target::Isolated,
                threads,
                || ensure_closed(agent),
                || spawn(&exe, Some(&home)),
            )?;
            println!("已写入所选模型并发起隔离 ChatGPT 桌面客户端启动。");
            if thread_count != 0 {
                println!("已迁移 {thread_count} 个 Codex 会话的供应商标记；未改写消息。");
            }
        }
    }
    Ok(())
}

fn launch_claude(store: &Store) -> EditResult<()> {
    let closed = || ensure_closed(Agent::Claude);
    #[cfg(windows)]
    if std::env::var_os("ANEW_CLAUDE_EXE").is_none() {
        windows_app::check_claude_installed()?;
        return claude::launch(store, &claude_home()?, closed, windows_app::activate_claude);
    }
    let exe = executable(Agent::Claude)?;
    claude::launch(store, &claude_home()?, closed, || spawn(&exe, None))
}

pub fn restore(mut args: impl Iterator<Item = String>) -> EditResult<()> {
    let agent = match (args.next().as_deref(), args.next()) {
        (Some("claude"), None) => Agent::Claude,
        (Some("gpt"), None) => Agent::Gpt,
        _ => return Err("用法：anew restore <claude|gpt>".into()),
    };
    let store = Store::local()?;
    match agent {
        Agent::Claude => claude::restore(&store, &claude_home()?, || ensure_closed(agent))?,
        Agent::Gpt => {
            #[cfg(windows)]
            if uses_store_app() {
                let app = windows_app::CodexStoreApp;
                let home = windows_app::codex_home()?;
                codex::restore_settings(&store, &home, || app.check_closed())?;
                println!("已还原 Microsoft Store 版 ChatGPT 的 Codex 配置；未改动会话。");
                return Ok(());
            }
            codex::restore_settings(&store, &isolated_codex_home(&store)?, || {
                ensure_closed(agent)
            })?;
        }
    }
    println!("已还原客户端配置。");
    if agent == Agent::Gpt {
        println!(
            "在自定义供应商下新建的会话未改动；重新接入同一供应商地址和同一条已保存密钥后可再次访问。"
        );
    }
    Ok(())
}

pub fn undo_import(mut args: impl Iterator<Item = String>) -> EditResult<()> {
    if args.next().as_deref() != Some("gpt") || args.next().is_some() {
        return Err("用法：anew undo-import gpt".into());
    }
    #[cfg(windows)]
    if uses_store_app() {
        return Err("商店版未修改默认 Codex 历史；撤销隔离库导入请使用原来的 ANEW_CHATGPT_EXE 和 ANEW_CODEX_HOME".into());
    }
    let store = Store::local()?;
    let count = codex::undo_history(&store, &isolated_codex_home(&store)?, || {
        ensure_closed(Agent::Gpt)
    })?;
    println!("已还原 {count} 个 Codex 会话的供应商标记；未改写消息。");
    Ok(())
}

#[cfg(windows)]
fn uses_store_app() -> bool {
    store_app_selected(
        std::env::var_os("ANEW_CHATGPT_EXE").as_deref(),
        std::env::var_os("ANEW_CODEX_HOME").as_deref(),
    )
}

#[cfg(windows)]
fn store_app_selected(exe: Option<&OsStr>, isolated_home: Option<&OsStr>) -> bool {
    exe.is_none() && isolated_home.is_none()
}

#[cfg(all(windows, test))]
#[test]
fn an_explicit_isolated_target_does_not_switch_to_the_store_home() {
    assert!(store_app_selected(None, None));
    assert!(!store_app_selected(Some(OsStr::new("")), None));
    assert!(!store_app_selected(None, Some(OsStr::new("isolated"))));
}

fn isolated_codex_home(store: &Store) -> ConfigResult<PathBuf> {
    let default = default_codex_home()?;
    #[cfg(windows)]
    let desktop = windows_app::codex_home()?;
    #[cfg(not(windows))]
    let desktop = default.clone();
    codex::isolated_home(store, &desktop, &default)
}

fn default_codex_home() -> ConfigResult<PathBuf> {
    #[cfg(windows)]
    let profile = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_owned());
    #[cfg(not(windows))]
    let profile = std::env::home_dir();
    codex::default_home(&profile.ok_or("无法确定默认 Codex 目录")?)
}

fn client_name(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "Claude",
        Agent::Gpt => "ChatGPT",
    }
}

fn executable(agent: Agent) -> ConfigResult<PathBuf> {
    let var = match agent {
        Agent::Claude => "ANEW_CLAUDE_EXE",
        Agent::Gpt => "ANEW_CHATGPT_EXE",
    };
    let name = client_name(agent);
    let supplied = std::env::var_os(var);
    #[cfg(target_os = "macos")]
    let exe = supplied.map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(format!("/Applications/{name}.app/Contents/MacOS/{name}"))
    });
    #[cfg(not(target_os = "macos"))]
    let exe = supplied.map(PathBuf::from).ok_or(match agent {
        Agent::Claude => "请设置 ANEW_CLAUDE_EXE 为 Claude Desktop 的直接启动程序路径",
        Agent::Gpt => "隔离启动需设置 ANEW_CHATGPT_EXE；商店版请移除 ANEW_CODEX_HOME",
    })?;
    let expected = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.into()
    };
    let matches_name = |path: &Path| {
        path.file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|file| {
                if cfg!(windows) {
                    file.eq_ignore_ascii_case(&expected)
                } else {
                    file == expected
                }
            })
    };
    if !exe.is_absolute() {
        return Err("需要桌面客户端的绝对程序路径");
    }
    // Direct launch is only for unpackaged executables; Store activation uses its app ID.
    #[cfg(windows)]
    if exe
        .components()
        .any(|part| part.as_os_str().eq_ignore_ascii_case("WindowsApps"))
    {
        return Err(match agent {
            Agent::Claude => "不支持直接运行 Windows 商店包或应用执行别名，未写入配置",
            Agent::Gpt => {
                "商店版请移除 ANEW_CHATGPT_EXE 和 ANEW_CODEX_HOME，再执行 anew launch gpt"
            }
        });
    }
    if !matches_name(&exe) || !exe.is_file() {
        return Err("客户端启动程序不存在或不是指定的桌面应用");
    }
    #[cfg(target_os = "macos")]
    {
        let plist = exe
            .parent()
            .and_then(Path::parent)
            .filter(|p| p.file_name() == Some(OsStr::new("Contents")))
            .ok_or("需要 macOS 桌面应用包内的可执行文件")?
            .join("Info.plist");
        let id = Command::new("/usr/bin/plutil")
            .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
            .arg(plist)
            .output()
            .map_err(|_| "无法读取桌面应用标识")?;
        let expected = match agent {
            Agent::Claude => "com.anthropic.claudefordesktop",
            Agent::Gpt => "com.openai.codex",
        };
        if !id.status.success() || std::str::from_utf8(&id.stdout).map(str::trim) != Ok(expected) {
            return Err("不是目标桌面客户端，未写入配置");
        }
    }
    Ok(exe)
}

fn claude_home() -> ConfigResult<PathBuf> {
    #[cfg(target_os = "macos")]
    let root = std::env::home_dir().map(|home| home.join("Library/Application Support"));
    #[cfg(windows)]
    let root = directories::BaseDirs::new().map(|dirs| dirs.data_local_dir().to_owned());
    #[cfg(not(any(windows, target_os = "macos")))]
    let root: Option<PathBuf> = None;
    Ok(root
        .ok_or("无法确定 Claude Desktop 本地配置目录")?
        .join("Claude-3p"))
}

fn spawn(exe: &Path, codex_home: Option<&Path>) -> ConfigResult<()> {
    let mut command = Command::new(exe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(home) = codex_home {
        let mut user_data = std::ffi::OsString::from("--user-data-dir=");
        user_data.push(home.join("desktop-data"));
        command
            .env("CODEX_HOME", home)
            .env("CODEX_SQLITE_HOME", home)
            .arg(user_data);
    }
    command
        .spawn()
        .map_err(|_| "客户端未能启动；配置变更已记录，可还原")?;
    Ok(())
}

fn ensure_closed(agent: Agent) -> ConfigResult<()> {
    if is_running(client_name(agent))? {
        return Err("请完全退出该客户端后再执行；anew 不会强制关闭客户端");
    }
    Ok(())
}

#[cfg(windows)]
fn is_running(name: &str) -> ConfigResult<bool> {
    matching_windows_process(name, |_| Ok(true))
}

#[cfg(windows)]
fn matching_windows_process(
    name: &str,
    mut matches_pid: impl FnMut(u32) -> ConfigResult<bool>,
) -> ConfigResult<bool> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
    };
    const ERROR: &str = "无法确认客户端已退出";
    let expected = format!("{name}.exe");
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(ERROR);
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of_val(&entry) as u32;
        let result = if Process32FirstW(snapshot, &mut entry) == 0 {
            Err(ERROR)
        } else {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|ch| *ch == 0)
                    .unwrap_or(entry.szExeFile.len());
                if String::from_utf16_lossy(&entry.szExeFile[..end]).eq_ignore_ascii_case(&expected)
                {
                    match matches_pid(entry.th32ProcessID) {
                        Ok(false) => {}
                        result => break result,
                    }
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break if GetLastError() == ERROR_NO_MORE_FILES {
                        Ok(false)
                    } else {
                        Err(ERROR)
                    };
                }
            }
        };
        CloseHandle(snapshot);
        result
    }
}

#[cfg(target_os = "macos")]
fn is_running(name: &str) -> ConfigResult<bool> {
    let status = Command::new("/usr/bin/pgrep")
        .args(["-x", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "无法检查客户端进程")?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err("无法确认客户端已退出"),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn is_running(_: &str) -> ConfigResult<bool> {
    Err("仅支持 Windows 和 macOS 桌面客户端")
}
