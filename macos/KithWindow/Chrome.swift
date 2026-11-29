// What an app's window shows around its pages, as the tunnel decides it
// (`WindowChrome`, from the manifest and the user's choices) and as a Mac
// window says it, with as little of Kith's own as possible:
//
// - The navigation bar (`browser`, `minimal-ui`, or the user's choice):
//   back, forward and reload in the title bar, beside the title.
// - The theme colour tints the title bar: the page's `theme-color` meta
//   tag (WebKit follows it live), else the manifest's. Its text is light
//   or dark to match; the page keeps the system's light or dark mode.
// - `fullscreen` starts in full screen.
// - The window's subtitle says what's wrong (offline, not paired,
//   reconnecting), after a moment so blips don't flash, and when a signed
//   app's new version is ready. Nothing while all is well.
//
// Everything else lives in the menu bar (AppWindow's menus).

import AppKit
import WebKit

final class Chrome: NSObject, NSToolbarDelegate {
    private weak var window: NSWindow?
    private weak var webView: WKWebView?
    private(set) var chrome: WindowChrome
    private var observations: [NSKeyValueObservation] = []
    private var items: [NSToolbarItem.Identifier: NSToolbarItem] = [:]
    /// The problem the subtitle is about to show, after `problemDelay`.
    private var pendingProblem: DispatchWorkItem?
    private var startedFullScreen = false
    private static let problemDelay: TimeInterval = 2

    private static let back = NSToolbarItem.Identifier("back")
    private static let forward = NSToolbarItem.Identifier("forward")
    private static let reload = NSToolbarItem.Identifier("reload")

    init(window: NSWindow, webView: WKWebView, chrome: WindowChrome) {
        self.window = window
        self.webView = webView
        self.chrome = chrome
        super.init()
        window.toolbarStyle = .unified
        observations = [
            webView.observe(\.themeColor) { [weak self] _, _ in self?.applyTheme() },
            webView.observe(\.canGoBack) { [weak self] view, _ in self?.items[Self.back]?.isEnabled = view.canGoBack },
            webView.observe(\.canGoForward) { [weak self] view, _ in
                self?.items[Self.forward]?.isEnabled = view.canGoForward
            },
            // The page follows the system's light or dark mode, whatever the
            // title bar's tint makes the window's.
            NSApp.observe(\.effectiveAppearance, options: [.initial]) { [weak self] app, _ in
                self?.webView?.appearance = app.effectiveAppearance
            },
        ]
        apply(chrome)
    }

    func apply(_ chrome: WindowChrome) {
        self.chrome = chrome
        guard let window else { return }
        if chrome.barShown, window.toolbar == nil {
            let toolbar = NSToolbar(identifier: "navigation")
            toolbar.delegate = self
            toolbar.displayMode = .iconOnly
            toolbar.allowsUserCustomization = false
            window.toolbar = toolbar
        } else if !chrome.barShown, window.toolbar != nil {
            window.toolbar = nil
            items = [:]
        }
        if chrome.display == "fullscreen", !startedFullScreen {
            startedFullScreen = true
            if !window.styleMask.contains(.fullScreen) { window.toggleFullScreen(nil) }
        }
        webView?.underPageBackgroundColor = chrome.backgroundColor.map(Self.colour) ?? .windowBackgroundColor
        applyTheme()
    }

    private func applyTheme() {
        guard let window else { return }
        let manifest = chrome.themeColor.map(Self.colour)
        if let colour = webView?.themeColor ?? manifest {
            window.titlebarAppearsTransparent = true
            window.backgroundColor = colour
            window.appearance = NSAppearance(named: Self.isDark(colour) ? .darkAqua : .aqua)
        } else {
            window.titlebarAppearsTransparent = false
            window.backgroundColor = .windowBackgroundColor
            window.appearance = nil
        }
    }

    /// The page view (`page_view.rs`'s JSON) changed: the subtitle follows.
    func viewChanged(_ json: String) {
        let view = (try? JSONSerialization.jsonObject(with: Data(json.utf8))) as? [String: Any]
        let connection = view?["connection"] as? [String: Any]
        let update = view?["update"] as? [String: Any]
        var problem: String?
        switch connection?["state"] as? String {
        case "unreachable": problem = "Offline"
        case "not-paired": problem = "Not paired: this app's server doesn't know this Mac"
        case "connecting" where (connection?["generation"] as? Int ?? 0) > 0: problem = "Reconnecting…"
        default: break
        }
        pendingProblem?.cancel()
        pendingProblem = nil
        if let problem {
            // A problem shown already changes at once; a new one waits.
            if window?.subtitle.isEmpty == false { return show(problem) }
            let work = DispatchWorkItem { [weak self] in self?.show(problem) }
            pendingProblem = work
            DispatchQueue.main.asyncAfter(deadline: .now() + Self.problemDelay, execute: work)
        } else if update?["ready"] as? Bool == true, let version = update?["version"] {
            show("Version \(version) is ready: reload to use it")
        } else {
            show("")
        }
    }

    private func show(_ subtitle: String) {
        if window?.subtitle != subtitle { window?.subtitle = subtitle }
    }

    // MARK: NSToolbarDelegate

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [Self.back, Self.forward, Self.reload]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        toolbarDefaultItemIdentifiers(toolbar)
    }

    func toolbar(
        _ toolbar: NSToolbar, itemForItemIdentifier id: NSToolbarItem.Identifier, willBeInsertedIntoToolbar _: Bool
    ) -> NSToolbarItem? {
        let (label, symbol, action): (String, String, Selector) =
            switch id {
            case Self.back: ("Back", "chevron.backward", #selector(WKWebView.goBack(_:)))
            case Self.forward: ("Forward", "chevron.forward", #selector(WKWebView.goForward(_:)))
            default: ("Reload", "arrow.clockwise", #selector(AppWindow.reloadPage(_:)))
            }
        let item = NSToolbarItem(itemIdentifier: id)
        item.label = label
        item.toolTip = label
        item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: label)
        // Reload goes up the responder chain to the window's delegate,
        // which knows about the offline screen.
        item.target = id == Self.reload ? nil : webView
        item.action = action
        item.isBordered = true
        // Beside the window's buttons, before the title, as in Safari.
        item.isNavigational = true
        item.autovalidates = false
        item.isEnabled =
            switch id {
            case Self.back: webView?.canGoBack ?? false
            case Self.forward: webView?.canGoForward ?? false
            default: true
            }
        items[id] = item
        return item
    }

    // MARK: colours

    /// `0xffrrggbb`, as the manifest's colours are.
    static func colour(_ argb: UInt32) -> NSColor {
        NSColor(
            srgbRed: CGFloat((argb >> 16) & 0xff) / 255, green: CGFloat((argb >> 8) & 0xff) / 255,
            blue: CGFloat(argb & 0xff) / 255, alpha: 1)
    }

    /// Whether light text reads better on `colour` (its relative luminance).
    static func isDark(_ colour: NSColor) -> Bool {
        guard let rgb = colour.usingColorSpace(.sRGB) else { return false }
        func linear(_ c: CGFloat) -> CGFloat { c <= 0.03928 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4) }
        let luminance =
            0.2126 * linear(rgb.redComponent) + 0.7152 * linear(rgb.greenComponent) + 0.0722 * linear(rgb.blueComponent)
        // Where black and white text have equal contrast.
        return luminance < 0.179
    }
}
