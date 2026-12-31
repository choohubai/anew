#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
#[path = "desktop_settings/macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
mod windows_settings;
#[cfg(windows)]
use windows_settings as platform;

#[cfg(any(windows, target_os = "macos"))]
use {
    anew::{agent_config::Store, panel},
    std::process::ExitCode,
    tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        platform::run_return::EventLoopExtRunReturn,
        window::WindowBuilder,
    },
    wry::{NewWindowResponse, WebView, WebViewBuilder},
};

#[cfg(any(windows, target_os = "macos"))]
const TITLE: &str = "anew 设置";

#[cfg(any(windows, target_os = "macos"))]
enum PanelEvent {
    Loaded,
    Failed(&'static str),
    #[cfg(target_os = "macos")]
    LoadTimedOut,
}

/// Starts the settings window or handles the panel's internal worker command.
#[cfg(any(windows, target_os = "macos"))]
fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some("--panel-worker"), None) => {
            #[cfg(target_os = "macos")]
            let success = platform::panel_worker();
            #[cfg(windows)]
            let success = panel::worker().is_ok();
            if success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        (Some("--version"), None) => {
            println!("anew-settings {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        (None, None) => match run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                platform::show_error(&message);
                ExitCode::FAILURE
            }
        },
        _ => ExitCode::FAILURE,
    }
}

/// Builds a private WebView confined to the settings server's exact origin.
#[cfg(any(windows, target_os = "macos"))]
fn configure_webview<'a>(
    builder: WebViewBuilder<'a>,
    url: &str,
) -> Result<WebViewBuilder<'a>, String> {
    let origin = url::Url::parse(url)
        .map_err(|e| format!("本地面板地址无效：{e}"))?
        .origin();
    Ok(builder
        .with_incognito(true)
        .with_general_autofill_enabled(false)
        .with_navigation_handler(move |request| {
            url::Url::parse(&request).is_ok_and(|address| address.origin() == origin)
        })
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny))
}

/// Owns the WebView, panel and gateway until the last settings window closes.
#[cfg(any(windows, target_os = "macos"))]
fn run() -> Result<(), String> {
    let store = Store::local()?;
    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("无法启动面板：{e}"))?;
    let (url, server) = runtime.block_on(panel::listen_desktop(store))?;
    let mut events = EventLoopBuilder::<PanelEvent>::with_user_event().build();
    let proxy = events.create_proxy();
    let server_events = proxy.clone();
    runtime.spawn(async move {
        if let Err(error) = server.await {
            let _ = server_events.send_event(PanelEvent::Failed(error));
        }
    });
    let window = WindowBuilder::new()
        .with_title(TITLE)
        .with_inner_size(LogicalSize::new(1000, 720))
        .with_visible(false)
        .build(&events)
        .map_err(|e| format!("无法创建设置窗口：{e}"))?;
    #[cfg(target_os = "macos")]
    {
        platform::install_menu();
        let startup_events = proxy.clone();
        // WebKit does not report a failed initial navigation through Wry's load handler.
        runtime.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            let _ = startup_events.send_event(PanelEvent::LoadTimedOut);
        });
    }
    let webview: WebView = platform::webview(&window, &url, proxy)?;
    let mut runtime = Some(runtime);
    let mut result = Ok(());
    #[cfg(target_os = "macos")]
    let mut loaded = false;
    let code = events.run_return(|event, _, flow| match event {
        Event::LoopDestroyed => {
            // Cancel listeners and workers without waiting for blocked upstream reads.
            // Handle native Quit here because AppKit may not return from the event loop.
            if let Some(runtime) = runtime.take() {
                runtime.shutdown_timeout(std::time::Duration::from_secs(1));
            }
        }
        Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } => *flow = ControlFlow::Exit,
        Event::UserEvent(PanelEvent::Loaded) => {
            window.set_visible(true);
            #[cfg(target_os = "macos")]
            {
                loaded = true;
            }
        }
        Event::UserEvent(PanelEvent::Failed(error)) => {
            result = Err(error.to_owned());
            *flow = ControlFlow::Exit;
        }
        #[cfg(target_os = "macos")]
        Event::UserEvent(PanelEvent::LoadTimedOut) if !loaded => {
            result = Err("无法加载本地 Agent 设置页面".into());
            *flow = ControlFlow::Exit;
        }
        _ => {}
    });
    drop(webview);
    if code != 0 {
        return Err(format!("设置窗口异常退出（{code}）"));
    }
    result
}

/// Reports that only Windows and macOS have a native settings host.
#[cfg(not(any(windows, target_os = "macos")))]
fn main() -> std::process::ExitCode {
    eprintln!("anew-settings requires Windows or macOS");
    std::process::ExitCode::FAILURE
}
