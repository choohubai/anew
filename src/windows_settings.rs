#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use anew::panel;
    use std::process::ExitCode;

    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (Some("--panel-worker"), None) => {
            if panel::worker().is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        (Some("--version"), None) => {
            println!("anew-settings {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        (None, None) => match desktop::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                desktop::show_error(&message);
                ExitCode::FAILURE
            }
        },
        _ => ExitCode::FAILURE,
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("anew-settings requires Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
mod desktop {
    use anew::{agent_config::Store, panel};
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        platform::run_return::EventLoopExtRunReturn,
        window::WindowBuilder,
    };
    use webview2_com::{
        Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
        },
        NavigationCompletedEventHandler, ProcessFailedEventHandler,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use wry::{NewWindowResponse, WebContext, WebViewBuilder, WebViewExtWindows};

    const TITLE: &str = "anew 设置";

    enum PanelEvent {
        Loaded,
        Failed(&'static str),
    }

    pub fn run() -> Result<(), String> {
        let store = Store::local()?;
        let dirs =
            directories::ProjectDirs::from("", "", "anew").ok_or("无法定位 WebView2 数据目录")?;
        let mut context = WebContext::new(Some(dirs.data_local_dir().join("webview2")));
        let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("无法启动面板：{e}"))?;
        let (url, server) = runtime.block_on(panel::listen(store, 0))?;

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
        let origin = url::Url::parse(&url)
            .map_err(|e| format!("本地面板地址无效：{e}"))?
            .origin();
        let webview = WebViewBuilder::new_with_web_context(&mut context)
            .with_incognito(true)
            .with_general_autofill_enabled(false)
            .with_navigation_handler(move |request| {
                url::Url::parse(&request).is_ok_and(|address| address.origin() == origin)
            })
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .build(&window)
            .map_err(|e| {
                format!("无法启动 WebView2 设置窗口。请确认已安装 Microsoft Edge WebView2 Runtime。\n\n{e}")
            })?;
        let view = webview.webview();
        let navigation_events = proxy.clone();
        let mut navigation_token = 0;
        let mut process_token = 0;
        // Subscribe before requesting navigation, including the first load.
        unsafe {
            view.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                    let mut success = Default::default();
                    let loaded = args.is_some_and(|args| {
                        args.IsSuccess(&mut success).is_ok() && success.as_bool()
                    });
                    let _ = navigation_events.send_event(if loaded {
                        PanelEvent::Loaded
                    } else {
                        PanelEvent::Failed("无法加载本地 Agent 设置页面")
                    });
                    Ok(())
                })),
                &mut navigation_token,
            )
            .map_err(|e| format!("无法监听 WebView2 页面加载：{e}"))?;
            view.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                    let mut kind = Default::default();
                    if args.is_none_or(|args| args.ProcessFailedKind(&mut kind).is_err())
                        || [
                            COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
                            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
                            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
                        ]
                        .contains(&kind)
                    {
                        let _ = proxy.send_event(PanelEvent::Failed(
                            "WebView2 设置页面进程异常，请重新打开设置窗口",
                        ));
                    }
                    Ok(())
                })),
                &mut process_token,
            )
            .map_err(|e| format!("无法监听 WebView2 进程：{e}"))?;
        }
        webview
            .load_url(&url)
            .map_err(|e| format!("无法打开本地 Agent 设置页面：{e}"))?;
        let mut result = Ok(());
        let code = events.run_return(|event, _, flow| match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *flow = ControlFlow::Exit,
            Event::UserEvent(PanelEvent::Loaded) => window.set_visible(true),
            Event::UserEvent(PanelEvent::Failed(error)) => {
                result = Err(error.to_owned());
                *flow = ControlFlow::Exit;
            }
            _ => {}
        });
        drop(view);
        drop(webview);
        if code != 0 {
            return Err(format!("设置窗口异常退出（{code}）"));
        }
        result
    }

    pub fn show_error(message: &str) {
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<_>>();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                wide(message).as_ptr(),
                wide(TITLE).as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}
