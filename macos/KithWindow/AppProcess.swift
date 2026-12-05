// An app's process, in its generated bundle (KithStub loads this framework
// and calls `kith_window_main`). The bundle's Info.plist names the app
// (`KithAppHost`) and the agent; the agent hands over the proxy and the CA.
//
// - WebKit's default data store, which is per bundle id: per app.
// - A SOCKS5 proxy for `.alt` only, the app's host as the username, so the
//   tunnel lets this process reach this app and its backends only.
// - The tunnel's CA as the only anchor for `.alt`, in this process only
//   (with the bundle's ATS exception, see KithAgent/Bundles.swift).
// - Tracking prevention off (private API): WebKit takes every `.alt` host
//   for its own site, and would block a backend's cookies.
// - window.kith: page.js, a user script given the app's view, which the
//   agent keeps current (`ClientProtocol.viewChanged`). Its `kith` message
//   handler answers the app's own origin only: for the view, for
//   kith.addBackend, which asks the user in that page's window, and for
//   window.close().
//
// Windows are the app's to open and close (AppWindow): the first opens at
// launch, and the others when its pages call window.open or follow a
// target=_blank link to the app's own pages. There is no New Window for the
// user. A page's window.close() closes its window, the first one too; the
// app quits when its last window closes. Which window is "the main one"
// (closing the rest with it) is the app's own doing, in `pagehide`.

import AppKit
import Network
import TunnelFFI
import WebKit
import os

let log = Logger(subsystem: "com.bukholm.kith", category: "window")

final class AppProcess: NSObject, NSApplicationDelegate, WKScriptMessageHandlerWithReply, ClientProtocol {
    let host: String
    let bundleIdPrefix: String
    var agent: NSXPCConnection?
    private(set) var config: WindowConfig?
    private(set) var ca: SecCertificate?
    /// The app's server, as the agent last said: for windows opened later.
    private(set) var state: WindowState?
    /// Open, oldest first.
    private(set) var windows: [AppWindow] = []
    /// A URL given before the first window was up (opened by a link elsewhere).
    private var pending: URL?
    /// The app's page view (JSON), as the agent last said.
    private(set) var view = "null"
    /// What the user script was last made with: the view without its
    /// round-trip times, which pages read only with other changes.
    private var scriptKey = ""
    /// The pages' scripts and the `kith` handler, for every window: a window
    /// opened by a page gets its opener's configuration, this with it.
    private let userContent = WKUserContentController()
    /// Whether frames may show what the app's server exposes
    /// (`<label>-<host>`): only once the rule list that keeps their
    /// requests from the app is in (see `guardExposedFrames`). Stays false
    /// where WebKit can't compile it.
    private(set) var exposedFramesGuarded = false
    /// A runaway window.open loop stops here.
    static let maxWindows = 20

    init(host: String) {
        self.host = host
        let id = Bundle.main.bundleIdentifier ?? ""
        bundleIdPrefix = String(id.dropLast(host.count - ".alt".count))
    }

    var label: String { config?.chrome.label ?? host }

    /// The window in front: the key one, or the newest.
    var front: AppWindow? {
        windows.first { $0.window.isKeyWindow } ?? windows.first { $0.window.isMainWindow } ?? windows.last
    }

    // MARK: launch

    func applicationWillFinishLaunching(_ note: Notification) {
        NSApp.mainMenu = mainMenu()
    }

    func applicationDidFinishLaunching(_ note: Notification) {
        TunnelLog.start()
        #if DEBUG
            TestControl.start(self)
        #endif
        agent = AgentXPC.connect(exporting: self)
        guard let proxy = agentProxy({ error in self.fail("Kith isn't running: \(error)") }) else {
            return fail("This app's bundle names no Kith agent.")
        }
        proxy.windowConfig(host: host) { data, error in
            DispatchQueue.main.async {
                guard let data, let config = try? JSONDecoder().decode(WindowConfig.self, from: data) else {
                    return self.fail(error ?? "Kith sent nothing.")
                }
                self.start(config)
            }
        }
    }

    /// A link to the app from elsewhere: in the window in front.
    func application(_ app: NSApplication, open urls: [URL]) {
        for url in urls where navigation(appHost: host, url: url.absoluteString) == .same {
            if let front {
                front.load(url)
                front.window.makeKeyAndOrderFront(nil)
            } else {
                pending = url
            }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ app: NSApplication) -> Bool { true }

    /// Back to the app: an offline screen tries again at once, as on the
    /// phone.
    func applicationDidBecomeActive(_ note: Notification) {
        for window in windows { window.offline.retryNow("foreground") }
    }

    private func fail(_ message: String) {
        log.error("\(self.host, privacy: .public): \(message, privacy: .public)")
        let alert = NSAlert()
        alert.messageText = "Can't open this app"
        alert.informativeText = message
        alert.runModal()
        NSApp.terminate(nil)
    }

    private func start(_ config: WindowConfig) {
        self.config = config
        view = config.view
        state = config.state
        ca = SecCertificateCreateWithData(nil, config.ca as CFData)

        Self.makeNetworkContext()
        let store = WKWebsiteDataStore.default()
        var proxy = ProxyConfiguration(
            socksv5Proxy: .hostPort(host: "127.0.0.1", port: .init(rawValue: config.port)!))
        proxy.applyCredential(username: host, password: config.password)
        proxy.matchDomains = ["alt"]
        store.proxyConfigurations = [proxy]
        trackingPreventionOff(store)

        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = store
        configuration.userContentController = userContent
        userContent.addScriptMessageHandler(self, contentWorld: .page, name: "kith")
        configuration.preferences.javaScriptCanOpenWindowsAutomatically = true
        #if DEBUG
            // The end-to-end checks' windows open behind whatever the user
            // has in front (a launch from a terminal doesn't take focus),
            // where WebKit would throttle and then suspend the page.
            if ProcessInfo.processInfo.environment["KITH_TEST_UNTHROTTLED"] == "1" {
                configuration.preferences.inactiveSchedulingPolicy = .none
            }
        #endif
        installScript()
        guardExposedFrames()

        let first = AppWindow(app: self, configuration: configuration, size: nil, after: nil)
        windows.append(first)
        first.window.makeKeyAndOrderFront(nil)
        NSApp.activate()
        first.load(pending ?? URL(string: config.startUrl) ?? URL(string: "https://\(host)/")!)
        pending = nil
    }

    /// What the app's server exposes (`<label>-<host>`, docs/design.md,
    /// "Exposed hosts") is another site its pages show in frames. Their
    /// requests carry this window's SOCKS username, so the tunnel can't
    /// tell them from the app's: a content rule list blocks requests to the
    /// app and its backends from a frame on an exposed host. It sees each
    /// request's own frame only, so frames such a page makes without a
    /// host of their own (about:blank, srcdoc, blob:, data:) get past it;
    /// their requests are cross-site, which the server's check refuses.
    ///
    /// Compiled in the background, so it costs the launch nothing; exposed
    /// frames are refused until it is in, and for good if WebKit can't
    /// compile it (`if-frame-url` is new: tried on macOS 26 only).
    private func guardExposedFrames() {
        let app = NSRegularExpression.escapedPattern(for: host)
        let exposedFrame = ["^https?://[a-z0-9]+-\(app)[:/]"]
        let rules: [[String: Any]] = [
            // The app's origin, and its backends.
            "^https?://\(app)[:/]", "^https?://[a-z0-9.]+\\.\(app)[:/]",
        ].map { target in
            ["trigger": ["url-filter": target, "if-frame-url": exposedFrame], "action": ["type": "block"]]
        }
        guard let data = try? JSONSerialization.data(withJSONObject: rules),
            let json = String(data: data, encoding: .utf8)
        else { return }
        WKContentRuleListStore.default().compileContentRuleList(
            forIdentifier: "exposed-frames-v1", encodedContentRuleList: json
        ) { list, error in
            DispatchQueue.main.async {
                guard let list else {
                    log.error(
                        "EXPOSED_FRAMES_UNGUARDED \(String(describing: error), privacy: .public): their frames stay refused"
                    )
                    return
                }
                self.userContent.add(list)
                self.exposedFramesGuarded = true
                log.info("EXPOSED_FRAMES_GUARDED")
            }
        }
    }

    /// Network.framework's implicit context, made now. The proxy
    /// configuration makes Network watch the system's network settings
    /// (`com.apple.system.networkd.settings`) but makes no context, and this
    /// process does no networking of its own (WebKit's is in its own
    /// process). The first settings change (a VPN going up) then makes the
    /// context in the watch's handler, which holds the settings lock, and
    /// the context reads a setting: "Trying to recursively lock an
    /// os_unfair_lock", and the app dies (macOS 26.7). A path monitor makes
    /// the context, outside the lock.
    private static func makeNetworkContext() {
        let monitor = NWPathMonitor()
        monitor.start(queue: .main)
        monitor.cancel()
    }

    /// The agent, calling `failed` on the main queue if a call can't be
    /// made or answered.
    func agentProxy(_ failed: @escaping (String) -> Void) -> AgentProtocol? {
        agent?.remoteObjectProxyWithErrorHandler { error in
            DispatchQueue.main.async { failed(error.localizedDescription) }
        } as? AgentProtocol
    }

    // MARK: windows

    /// A window for a page's window.open or target=_blank, which WebKit
    /// loads: in front of `opener`, the size the page asked for. Nil past
    /// `maxWindows`.
    func openWindow(
        configuration: WKWebViewConfiguration, features: WKWindowFeatures, opener: AppWindow
    ) -> WKWebView? {
        guard windows.count < Self.maxWindows else {
            log.error("WINDOW_REFUSED: \(Self.maxWindows) windows open already")
            return nil
        }
        let size = NSSize(
            width: features.width.map { CGFloat($0.doubleValue) } ?? opener.webView.frame.width,
            height: features.height.map { CGFloat($0.doubleValue) } ?? opener.webView.frame.height)
        let window = AppWindow(app: self, configuration: configuration, size: size, after: opener)
        windows.append(window)
        window.window.makeKeyAndOrderFront(nil)
        log.info("WINDOW_OPENED \(self.windows.count) open")
        return window.webView
    }

    func windowClosed(_ window: AppWindow) {
        windows.removeAll { $0 === window }
        log.info("WINDOW_CLOSED \(self.windows.count) open")
    }

    // MARK: window.kith

    private static let pageScript: String = {
        guard let url = Bundle(for: AppProcess.self).url(forResource: "page", withExtension: "js"),
            let script = try? String(contentsOf: url, encoding: .utf8)
        else {
            log.fault("page.js is missing: no window.kith")
            return "() => {}"
        }
        return script
    }()

    /// page.js with the view now, for the pages from here on.
    private func installScript() {
        scriptKey = Self.withoutRtt(view)
        let host = String(decoding: (try? JSONEncoder().encode(self.host)) ?? Data("\"\"".utf8), as: UTF8.self)
        userContent.removeAllUserScripts()
        userContent.addUserScript(
            WKUserScript(
                source: "(\(Self.pageScript))(\(view), \(host));", injectionTime: .atDocumentStart,
                forMainFrameOnly: false, in: .page))
    }

    private static func withoutRtt(_ view: String) -> String {
        view.replacingOccurrences(of: #""rttMs":[^,}]*"#, with: "", options: .regularExpression)
    }

    nonisolated func appsChanged(_ apps: Data) {}

    nonisolated func chromeChanged(_ data: Data) {
        DispatchQueue.main.async {
            guard let next = try? JSONDecoder().decode(WindowChrome.self, from: data), next != self.config?.chrome
            else { return }
            self.config?.chrome = next
            for window in self.windows { window.chromeChanged(next) }
        }
    }

    nonisolated func stateChanged(_ data: Data) {
        DispatchQueue.main.async {
            guard let state = try? JSONDecoder().decode(WindowState.self, from: data) else { return }
            self.state = state
            for window in self.windows { window.offline.stateChanged(state) }
        }
    }

    nonisolated func viewChanged(_ view: String) {
        DispatchQueue.main.async { self.show(view) }
    }

    private func show(_ next: String) {
        view = next
        if Self.withoutRtt(next) != scriptKey { installScript() }
        for window in windows { window.viewChanged(next) }
    }

    func userContentController(
        _ controller: WKUserContentController, didReceive message: WKScriptMessage,
        replyHandler: @escaping (Any?, String?) -> Void
    ) {
        let origin = message.frameInfo.securityOrigin
        guard origin.protocol == "https", origin.host == host, origin.port == 0 || origin.port == 443,
            let body = message.body as? [String: Any],
            let window = windows.first(where: { $0.webView === message.webView })
        else {
            log.error("kith message from \(origin.host, privacy: .public) refused")
            return replyHandler(nil, "not allowed")
        }
        switch body["type"] as? String {
        case "view": replyHandler(view, nil)
        case "addBackend": window.requestBackend(body["link"] as? String, reply: replyHandler)
        case "close" where message.frameInfo.isMainFrame:
            replyHandler(nil, nil)
            window.window.close()
        default: replyHandler(nil, "unknown message")
        }
    }

    /// Whether a page's kith.addBackend is waiting for the user: one at a
    /// time, in any window.
    var backendRequestWaiting: Bool { windows.contains { $0.backendRequestWaiting } }

    // MARK: for the windows

    /// Dials the app's server now, for an offline screen: `answer` gets
    /// its state once the attempt is over.
    func retryServer(_ answer: @escaping (WindowState) -> Void) {
        let failed = { (error: String) in
            answer(WindowState(connection: .unreachable(sinceMs: 0, error: "Kith isn't running: \(error)"), lastSeenMs: nil))
        }
        agentProxy(failed)?.retry(host: host) { data in
            DispatchQueue.main.async {
                guard let state = try? JSONDecoder().decode(WindowState.self, from: data) else { return failed("no answer") }
                answer(state)
            }
        }
    }

    /// Kith.app, to add a new invite link.
    func openKith() {
        let id = String(bundleIdPrefix.dropLast(".app.".count))
        guard let kith = NSWorkspace.shared.urlForApplication(withBundleIdentifier: id) else { return NSSound.beep() }
        NSWorkspace.shared.openApplication(at: kith, configuration: NSWorkspace.OpenConfiguration())
    }

    /// Another app's page: in that app's bundle.
    func openApp(_ other: String, url: URL) {
        let id = bundleIdPrefix + other.dropLast(".alt".count)
        guard let app = NSWorkspace.shared.urlForApplication(withBundleIdentifier: id) else {
            log.info("\(other, privacy: .public) isn't on the list")
            NSSound.beep()
            return
        }
        NSWorkspace.shared.open([url], withApplicationAt: app, configuration: NSWorkspace.OpenConfiguration())
    }

    // MARK: menus

    /// The window's own items (reload, zoom, the navigation bar) are
    /// AppWindow's, found through the key window.
    private func mainMenu() -> NSMenu {
        let name = Bundle.main.object(forInfoDictionaryKey: "CFBundleName") as? String ?? "App"
        let menu = NSMenu()
        func submenu(_ title: String, _ items: [NSMenuItem]) {
            let item = NSMenuItem()
            let sub = NSMenu(title: title)
            items.forEach(sub.addItem)
            item.submenu = sub
            menu.addItem(item)
        }
        func item(_ title: String, _ action: Selector, _ key: String, _ mods: NSEvent.ModifierFlags = .command) -> NSMenuItem {
            let item = NSMenuItem(title: title, action: action, keyEquivalent: key)
            item.keyEquivalentModifierMask = mods
            return item
        }
        submenu(name, [
            item("About \(name)", #selector(NSApplication.orderFrontStandardAboutPanel(_:)), ""),
            .separator(),
            item("Hide \(name)", #selector(NSApplication.hide(_:)), "h"),
            item("Hide Others", #selector(NSApplication.hideOtherApplications(_:)), "h", [.command, .option]),
            item("Show All", #selector(NSApplication.unhideAllApplications(_:)), ""),
            .separator(),
            item("Quit \(name)", #selector(NSApplication.terminate(_:)), "q"),
        ])
        submenu("Edit", [
            item("Undo", Selector(("undo:")), "z"),
            item("Redo", Selector(("redo:")), "z", [.command, .shift]),
            .separator(),
            item("Cut", #selector(NSText.cut(_:)), "x"),
            item("Copy", #selector(NSText.copy(_:)), "c"),
            item("Paste", #selector(NSText.paste(_:)), "v"),
            item("Select All", #selector(NSText.selectAll(_:)), "a"),
        ])
        submenu("View", [
            item("Show Navigation Bar", #selector(AppWindow.toggleNavigationBar(_:)), "b", [.command, .shift]),
            .separator(),
            item("Reload Page", #selector(AppWindow.reloadPage(_:)), "r"),
            item("Back", #selector(WKWebView.goBack(_:)), "["),
            item("Forward", #selector(WKWebView.goForward(_:)), "]"),
            .separator(),
            item("Actual Size", #selector(AppWindow.actualSize(_:)), "0"),
            item("Zoom In", #selector(AppWindow.zoomIn(_:)), "+"),
            item("Zoom Out", #selector(AppWindow.zoomOut(_:)), "-"),
            .separator(),
            item("Enter Full Screen", #selector(NSWindow.toggleFullScreen(_:)), "f", [.command, .control]),
        ])
        submenu("Window", [
            item("Minimize", #selector(NSWindow.performMiniaturize(_:)), "m"),
            item("Zoom", #selector(NSWindow.performZoom(_:)), ""),
            item("Close", #selector(NSWindow.performClose(_:)), "w"),
        ])
        NSApp.windowsMenu = menu.items.last?.submenu
        return menu
    }
}

/// Private: `_setResourceLoadStatisticsEnabled:` and
/// `_setThirdPartyCookieBlockingMode:onlyOnSitesWithoutUserInteraction:completionHandler:`.
private func trackingPreventionOff(_ store: WKWebsiteDataStore) {
    let stats = NSSelectorFromString("_setResourceLoadStatisticsEnabled:")
    let cookies = NSSelectorFromString(
        "_setThirdPartyCookieBlockingMode:onlyOnSitesWithoutUserInteraction:completionHandler:")
    guard store.responds(to: stats), store.responds(to: cookies) else {
        return log.error("tracking prevention can't be turned off: backends' cookies will be blocked")
    }
    typealias SetBool = @convention(c) (AnyObject, Selector, Bool) -> Void
    unsafeBitCast(store.method(for: stats), to: SetBool.self)(store, stats, false)
    typealias SetMode = @convention(c) (AnyObject, Selector, Bool, Bool, @escaping @convention(block) () -> Void) -> Void
    unsafeBitCast(store.method(for: cookies), to: SetMode.self)(store, cookies, false, false, {})
}

private var delegate: AppProcess?
private var sigterm: DispatchSourceSignal?
private var sigusr1: DispatchSourceSignal?

@_cdecl("kith_window_main")
public func kithWindowMain() -> Int32 {
    guard let host = Bundle.main.object(forInfoDictionaryKey: AgentXPC.Key.host) as? String else {
        log.fault("no \(AgentXPC.Key.host, privacy: .public) in the bundle")
        return 1
    }
    let app = NSApplication.shared
    delegate = AppProcess(host: host)
    app.delegate = delegate
    app.setActivationPolicy(.regular)
    // Quit properly on SIGTERM too, so WebKit keeps what the page stored.
    // AppKit doesn't quit with a sheet up: those end first (answered as
    // cancelled, or "stay").
    signal(SIGTERM, SIG_IGN)
    sigterm = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
    sigterm?.setEventHandler {
        for window in NSApp.windows {
            if let sheet = window.attachedSheet { window.endSheet(sheet) }
        }
        DispatchQueue.main.async { NSApp.terminate(nil) }
    }
    sigterm?.resume()
    #if DEBUG
        // `kill -USR1 <pid>`: each window's page text into the log, to see
        // where a page got to (e2e/test_macos.py).
        signal(SIGUSR1, SIG_IGN)
        sigusr1 = DispatchSource.makeSignalSource(signal: SIGUSR1, queue: .main)
        sigusr1?.setEventHandler {
            for (i, window) in (delegate?.windows ?? []).enumerated() {
                let visible = window.window.occlusionState.contains(.visible)
                log.info("page \(i): window visible: \(visible), app active: \(NSApp.isActive)")
                window.webView.evaluateJavaScript("location.href + '\\n' + document.body.innerText") { text, error in
                    for line in String(describing: text ?? error as Any).split(separator: "\n") {
                        log.info("page \(i): \(line, privacy: .public)")
                    }
                }
            }
        }
        sigusr1?.resume()
    #endif
    app.run()
    return 0
}
