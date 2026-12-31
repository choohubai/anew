import AppKit
import ApplicationServices

struct SmokeError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

// Launch Services and WebKit deliver events asynchronously on the main run loop.
func waitFor<T>(_ message: String, _ find: () -> T?) throws -> T {
    let deadline = ProcessInfo.processInfo.systemUptime + 20
    repeat {
        if let value = find() { return value }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.1))
    } while ProcessInfo.processInfo.systemUptime < deadline
    throw SmokeError(message: message)
}

// Read only the accessibility attributes needed for the rendered panel.
func attribute<T>(_ element: AXUIElement, _ key: String) -> T? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, key as CFString, &value) == .success else { return nil }
    return value as? T
}

// Search this app's accessibility tree, not other windows on the desktop.
func findElement(_ element: AXUIElement, role: String, title: String, matching key: String = kAXTitleAttribute as String) -> AXUIElement? {
    if attribute(element, kAXRoleAttribute) == role && attribute(element, key) == title {
        return element
    }
    let children: [AXUIElement] = attribute(element, kAXChildrenAttribute) ?? []
    for child in children {
        if let found = findElement(child, role: role, title: title, matching: key) { return found }
    }
    return nil
}

// Use the same launch and close surfaces as Finder, then check the process exited.
func smokeTest() throws {
    guard CommandLine.arguments.count == 2, let configHome = ProcessInfo.processInfo.environment["XDG_CONFIG_HOME"] else {
        throw SmokeError(message: "Provide an app path and isolated XDG_CONFIG_HOME.")
    }
    guard AXIsProcessTrusted() else {
        throw SmokeError(message: "Accessibility permission is required for the optional window test.")
    }
    let config = NSWorkspace.OpenConfiguration()
    config.createsNewApplicationInstance = true
    config.environment = ["XDG_CONFIG_HOME": configHome]
    var launch: Result<NSRunningApplication, Error>?
    NSWorkspace.shared.openApplication(at: URL(fileURLWithPath: CommandLine.arguments[1]), configuration: config) { app, error in
        DispatchQueue.main.async {
            if let app { launch = .success(app) }
            else { launch = .failure(error ?? SmokeError(message: "Launch Services did not return an app.")) }
        }
    }
    let app = try waitFor("Launch Services did not complete.") { launch }.get()
    defer { if !app.isTerminated { _ = app.forceTerminate() } }
    let ax = AXUIElementCreateApplication(app.processIdentifier)
    let window = try waitFor("Native settings window did not appear.") {
        (attribute(ax, kAXWindowsAttribute) as [AXUIElement]?)?.first { attribute($0, kAXTitleAttribute) == "anew 设置" }
    }
    _ = try waitFor("WebKit did not show the running gateway address.") {
        findElement(window, role: kAXStaticTextRole, title: "网关 127.0.0.1:47123", matching: kAXValueAttribute as String)
    }
    let edit = try waitFor("WebKit did not render both Agent rows.") {
        guard findElement(window, role: kAXHeadingRole, title: "ChatGPT（Codex）") != nil else { return nil as AXUIElement? }
        return findElement(window, role: kAXButtonRole, title: "编辑 Claude Desktop")
    }
    guard AXUIElementPerformAction(edit, kAXPressAction as CFString) == .success else {
        throw SmokeError(message: "Could not open the Claude Desktop editor.")
    }
    _ = try waitFor("The Agent editor did not render the isolated model selection.") {
        guard findElement(window, role: kAXHeadingRole, title: "anew smoke fixture") != nil else {
            return nil as AXUIElement?
        }
        return findElement(window, role: kAXButtonRole, title: "保存配置")
    }
    let menuBar: AXUIElement = try waitFor("The app has no native menu bar.") {
        attribute(ax, kAXMenuBarAttribute)
    }
    guard let paste = findElement(menuBar, role: kAXMenuItemRole, title: "粘贴"),
          attribute(paste, kAXMenuItemCmdCharAttribute) as String? == "V" else {
        throw SmokeError(message: "The Edit menu does not expose the standard Paste shortcut.")
    }
    guard let close: AXUIElement = attribute(window, kAXCloseButtonAttribute),
          AXUIElementPerformAction(close, kAXPressAction as CFString) == .success else {
        throw SmokeError(message: "Could not close the settings window.")
    }
    // Launch Services exposes process termination, not the process exit status.
    _ = try waitFor("Closing the window did not stop the app process.") { app.isTerminated ? true : nil }
    print("Verified the running gateway indicator, both Agent rows, the editor, the native Paste shortcut, and process termination on window close (exit status not checked).")
}

try smokeTest()
