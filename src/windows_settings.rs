use super::{PanelEvent, TITLE, configure_webview};
use tao::{event_loop::EventLoopProxy, window::Window};
use webview2_com::{
    Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
    },
    NavigationCompletedEventHandler, ProcessFailedEventHandler,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use wry::{WebContext, WebView, WebViewBuilder, WebViewExtWindows};

/// Creates the WebView2 host and subscribes before navigating to the panel.
pub(super) fn webview(
    window: &Window,
    url: &str,
    proxy: EventLoopProxy<PanelEvent>,
) -> Result<WebView, String> {
    let dirs =
        directories::ProjectDirs::from("", "", "anew").ok_or("无法定位 WebView2 数据目录")?;
    let mut context = WebContext::new(Some(dirs.data_local_dir().join("webview2")));
    let webview = configure_webview(WebViewBuilder::new_with_web_context(&mut context), url)?
        .build(window)
        .map_err(|e| {
            format!(
                "无法启动 WebView2 设置窗口。请确认已安装 Microsoft Edge WebView2 Runtime。\n\n{e}"
            )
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
                let loaded = args
                    .is_some_and(|args| args.IsSuccess(&mut success).is_ok() && success.as_bool());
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
        .load_url(url)
        .map_err(|e| format!("无法打开本地 Agent 设置页面：{e}"))?;
    Ok(webview)
}

/// Reports a startup or runtime failure in a native Windows dialog.
pub(super) fn show_error(message: &str) {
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
