// An app's window, in its generated bundle's process (KithStub loads this
// framework and calls `kith_window_main`). The bundle's Info.plist names
// the app (`KithAppHost`) and the agent; the agent hands over the proxy
// and the CA.
//
// - WebKit's default data store, which is per bundle id: per app.
// - A SOCKS5 proxy for `.alt` only, the app's host as the username, so the
//   tunnel lets this window reach this app and its backends only.
// - The tunnel's CA as the only anchor for `.alt`, in this window only
//   (with the bundle's ATS exception, see KithAgent/Bundles.swift).
// - Tracking prevention off (private API): WebKit takes every `.alt` host
//   for its own site, and would block a backend's cookies.
// - Where loads go: tunnel-ffi's `navigation` and `frameAllowed`.

import AppKit
import Network
import TunnelFFI
import WebKit
import os

let log = Logger(subsystem: "com.bukholm.kith", category: "window")

final class AppWindow: NSObject, NSApplicationDelegate, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate {
    let host: String
    let bundleIdPrefix: String
    var agent: NSXPCConnection?
    var config: WindowConfig?
    var ca: SecCertificate?
    var window: NSWindow?
    var webView: WKWebView?
    /// A URL given before the window was up (opened by a link elsewhere).
    var pending: URL?
    private var titleObservation: NSKeyValueObservation?

    init(host: String) {
        self.host = host
        let id = Bundle.main.bundleIdentifier ?? ""
        bundleIdPrefix = String(id.dropLast(host.count - ".alt".count))
    }

    func applicationWillFinishLaunching(_ note: Notification) {
        NSApp.mainMenu = mainMenu()
    }

    func applicationDidFinishLaunching(_ note: Notification) {
        agent = AgentXPC.connect()
        let proxy = agent?.remoteObjectProxyWithErrorHandler { error in
            DispatchQueue.main.async { self.fail("Kith isn't running: \(error.localizedDescription)") }
        } as? AgentProtocol
        guard let proxy else { return fail("This app's bundle names no Kith agent.") }
        proxy.windowConfig(host: host) { data, error in
            DispatchQueue.main.async {
                guard let data, let config = try? JSONDecoder().decode(WindowConfig.self, from: data) else {
                    return self.fail(error ?? "Kith sent nothing.")
                }
                self.open(config)
            }
        }
    }

    func application(_ app: NSApplication, open urls: [URL]) {
        for url in urls where navigation(appHost: host, url: url.absoluteString) == .same {
            if let webView { webView.load(URLRequest(url: url)) } else { pending = url }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ app: NSApplication) -> Bool { true }

    private func fail(_ message: String) {
        log.error("\(self.host, privacy: .public): \(message, privacy: .public)")
        let alert = NSAlert()
        alert.messageText = "Can't open this app"
        alert.informativeText = message
        alert.runModal()
        NSApp.terminate(nil)
    }

    private func open(_ config: WindowConfig) {
        self.config = config
        ca = SecCertificateCreateWithData(nil, config.ca as CFData)

        let store = WKWebsiteDataStore.default()
        var proxy = ProxyConfiguration(
            socksv5Proxy: .hostPort(host: "127.0.0.1", port: .init(rawValue: config.port)!))
        proxy.applyCredential(username: host, password: config.password)
        proxy.matchDomains = ["alt"]
        store.proxyConfigurations = [proxy]
        trackingPreventionOff(store)

        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = store
        #if DEBUG
            // The end-to-end checks' windows open behind whatever the user
            // has in front (a launch from a terminal doesn't take focus),
            // where WebKit would throttle and then suspend the page.
            if ProcessInfo.processInfo.environment["KITH_TEST_UNTHROTTLED"] == "1" {
                configuration.preferences.inactiveSchedulingPolicy = .none
            }
        #endif
        let webView = WKWebView(frame: .init(x: 0, y: 0, width: 1000, height: 720), configuration: configuration)
        webView.navigationDelegate = self
        webView.uiDelegate = self
        webView.allowsBackForwardNavigationGestures = true
        let window = NSWindow(
            contentRect: webView.frame,
            styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        window.title = config.label
        window.contentView = webView
        window.delegate = self
        window.setFrameAutosaveName("main")
        window.tabbingMode = .disallowed
        titleObservation = webView.observe(\.title) { [weak window] view, _ in
            if let title = view.title, !title.isEmpty { window?.title = title }
        }
        self.webView = webView
        self.window = window
        window.makeKeyAndOrderFront(nil)
        NSApp.activate()

        let start = pending ?? URL(string: config.startUrl) ?? URL(string: "https://\(host)/")!
        pending = nil
        webView.load(URLRequest(url: start))
    }

    // MARK: the tunnel's certificates

    func webView(
        _ webView: WKWebView, didReceive challenge: URLAuthenticationChallenge,
        completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void
    ) {
        let space = challenge.protectionSpace
        guard space.authenticationMethod == NSURLAuthenticationMethodServerTrust,
            space.host.lowercased().hasSuffix(".alt"), let trust = space.serverTrust, let ca
        else {
            return completionHandler(.performDefaultHandling, nil)
        }
        SecTrustSetAnchorCertificates(trust, [ca] as CFArray)
        SecTrustSetAnchorCertificatesOnly(trust, true)
        if SecTrustEvaluateWithError(trust, nil) {
            completionHandler(.useCredential, URLCredential(trust: trust))
        } else {
            log.error("refused the certificate of \(space.host, privacy: .public)")
            completionHandler(.cancelAuthenticationChallenge, nil)
        }
    }

    // MARK: where loads go

    func webView(
        _ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
        decisionHandler: @escaping (WKNavigationActionPolicy) -> Void
    ) {
        guard let url = action.request.url?.absoluteString else { return decisionHandler(.cancel) }
        if let frame = action.targetFrame, !frame.isMainFrame {
            return decisionHandler(frameAllowed(appHost: host, url: url) ? .allow : .cancel)
        }
        switch navigation(appHost: host, url: url) {
        case .same, .inline:
            if action.targetFrame == nil {
                // window.open / target=_blank: here, for now.
                webView.load(action.request)
                return decisionHandler(.cancel)
            }
            decisionHandler(.allow)
        case .drop(let why):
            log.info("dropped \(url, privacy: .public): \(why, privacy: .public)")
            decisionHandler(.cancel)
        case .app(let other):
            decisionHandler(.cancel)
            openApp(other, url: action.request.url!)
        case .out:
            decisionHandler(.cancel)
            NSWorkspace.shared.open(action.request.url!)
        }
    }

    /// Another app's page: in that app's bundle.
    private func openApp(_ other: String, url: URL) {
        let id = bundleIdPrefix + other.dropLast(".alt".count)
        guard let app = NSWorkspace.shared.urlForApplication(withBundleIdentifier: id) else {
            log.info("\(other, privacy: .public) isn't on the list")
            NSSound.beep()
            return
        }
        NSWorkspace.shared.open([url], withApplicationAt: app, configuration: NSWorkspace.OpenConfiguration())
    }

    func webView(
        _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
        for action: WKNavigationAction, windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
        // Decided in decidePolicyFor (targetFrame nil).
        nil
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        webView.reload()
    }

    // MARK: menus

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
            item("Reload Page", #selector(WKWebView.reload(_:)), "r"),
            item("Back", #selector(WKWebView.goBack(_:)), "["),
            item("Forward", #selector(WKWebView.goForward(_:)), "]"),
        ])
        let windowMenu = [
            item("Minimize", #selector(NSWindow.performMiniaturize(_:)), "m"),
            item("Zoom", #selector(NSWindow.performZoom(_:)), ""),
            item("Close", #selector(NSWindow.performClose(_:)), "w"),
        ]
        submenu("Window", windowMenu)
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

private var delegate: AppWindow?
private var sigterm: DispatchSourceSignal?
private var sigusr1: DispatchSourceSignal?

@_cdecl("kith_window_main")
public func kithWindowMain() -> Int32 {
    guard let host = Bundle.main.object(forInfoDictionaryKey: AgentXPC.Key.host) as? String else {
        log.fault("no \(AgentXPC.Key.host, privacy: .public) in the bundle")
        return 1
    }
    let app = NSApplication.shared
    delegate = AppWindow(host: host)
    app.delegate = delegate
    app.setActivationPolicy(.regular)
    // Quit properly on SIGTERM too, so WebKit keeps what the page stored.
    signal(SIGTERM, SIG_IGN)
    sigterm = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
    sigterm?.setEventHandler { NSApp.terminate(nil) }
    sigterm?.resume()
    #if DEBUG
        // `kill -USR1 <pid>`: the page's text into the log, to see where a
        // page got to (e2e/test_macos.py).
        signal(SIGUSR1, SIG_IGN)
        sigusr1 = DispatchSource.makeSignalSource(signal: SIGUSR1, queue: .main)
        sigusr1?.setEventHandler {
            let visible = delegate?.window?.occlusionState.contains(.visible) ?? false
            log.info("page: window visible: \(visible), app active: \(NSApp.isActive)")
            delegate?.webView?.evaluateJavaScript("location.href + '\\n' + document.body.innerText") { text, error in
                for line in String(describing: text ?? error).split(separator: "\n") {
                    log.info("page: \(line, privacy: .public)")
                }
            }
        }
        sigusr1?.resume()
    #endif
    app.run()
    return 0
}
