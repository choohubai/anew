use super::{PanelEvent, TITLE, configure_webview};
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::{NSAlert, NSApplication, NSMenu, NSMenuItem};
use objc2_foundation::NSString;
use tao::{event_loop::EventLoopProxy, window::Window};
use wry::{PageLoadEvent, WebView, WebViewBuilder, WebViewBuilderExtDarwin};

/// Runs credential writes under the same executable that serves Harness credentials.
pub(super) fn panel_worker() -> bool {
    use std::{os::unix::process::CommandExt, process::Command};

    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    // macOS Keychain trusts the writer's executable, not its sibling settings app.
    let error = Command::new(executable.with_file_name("anew"))
        .arg("--panel-worker")
        .exec();
    eprintln!("无法启动配置工作程序：{error}");
    false
}

/// Installs standard AppKit actions so WebKit fields can use macOS editing shortcuts.
pub(super) fn install_menu() {
    let mtm = MainThreadMarker::new().expect("main thread");
    let menu_bar = NSMenu::new(mtm);
    for (title, commands) in [
        ("anew", &[("退出 anew", sel!(terminate:), "q")][..]),
        (
            "编辑",
            &[
                ("撤销", sel!(undo:), "z"),
                ("重做", sel!(redo:), "Z"),
                ("剪切", sel!(cut:), "x"),
                ("复制", sel!(copy:), "c"),
                ("粘贴", sel!(paste:), "v"),
                ("全选", sel!(selectAll:), "a"),
            ][..],
        ),
    ] {
        let section = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(title));
        for &(name, action, key) in commands {
            // Standard AppKit selectors are resolved through the focused responder.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(name),
                    Some(action),
                    &NSString::from_str(key),
                )
            };
            section.addItem(&item);
        }
        let item = NSMenuItem::new(mtm);
        item.setSubmenu(Some(&section));
        menu_bar.addItem(&item);
    }
    NSApplication::sharedApplication(mtm).setMainMenu(Some(&menu_bar));
}

/// Opens the panel in the system WebKit host without using the default browser.
pub(super) fn webview(
    window: &Window,
    url: &str,
    proxy: EventLoopProxy<PanelEvent>,
) -> Result<WebView, String> {
    let loaded = proxy.clone();
    configure_webview(WebViewBuilder::new(), url)?
        .with_on_page_load_handler(move |event, _| {
            if matches!(event, PageLoadEvent::Finished) {
                let _ = loaded.send_event(PanelEvent::Loaded);
            }
        })
        .with_on_web_content_process_terminate_handler(move || {
            let _ = proxy.send_event(PanelEvent::Failed(
                "WebKit 设置页面进程异常，请重新打开设置窗口",
            ));
        })
        .with_url(url)
        .build(window)
        .map_err(|e| format!("无法启动 WebKit 设置窗口：{e}"))
}

/// Reports a startup or runtime failure even when Finder owns the launch.
pub(super) fn show_error(message: &str) {
    objc2::rc::autoreleasepool(|_| {
        let alert = NSAlert::new(MainThreadMarker::new().expect("main thread"));
        alert.setMessageText(&NSString::from_str(TITLE));
        alert.setInformativeText(&NSString::from_str(message));
        alert.runModal();
    });
}
