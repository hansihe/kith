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
// - window.kith: page.js, a user script given the app's view, which the
//   agent keeps current (`ClientProtocol.viewChanged`). Its `kith` message
//   handler answers the app's own origin only: for the view, and for
//   kith.addBackend, which asks the user here.
// - The page's dialogs and file inputs: WebDialogs. Downloads: Downloads.
// - Around the pages: Chrome (the navigation bar, the theme colour, the
//   subtitle); the rest is in the menu bar.

import AppKit
import Network
import TunnelFFI
import WebKit
import os

let log = Logger(subsystem: "com.bukholm.kith", category: "window")

final class AppWindow: NSObject, NSApplicationDelegate, NSWindowDelegate, WKNavigationDelegate,
    WKScriptMessageHandlerWithReply, ClientProtocol, NSMenuItemValidation
{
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
    /// Around the pages: the navigation bar, the tint, the subtitle.
    private var chrome: Chrome?
    /// The app's page view (JSON), as the agent last said.
    private var view = "null"
    /// What the user script was last made with: the view without its
    /// round-trip times, which pages read only with other changes.
    private var scriptKey = ""
    /// A page's kith.addBackend waiting for the user: one at a time.
    private var backendRequest: ((Any?, String?) -> Void)?
    private(set) lazy var dialogs = WebDialogs(
        appHost: host, label: { [unowned self] in chrome?.chrome.label ?? host },
        openRequest: { [unowned self] in openNewWindow($0) })
    private let downloads = Downloads()

    init(host: String) {
        self.host = host
        let id = Bundle.main.bundleIdentifier ?? ""
        bundleIdPrefix = String(id.dropLast(host.count - ".alt".count))
    }

    func applicationWillFinishLaunching(_ note: Notification) {
        NSApp.mainMenu = mainMenu()
    }

    func applicationDidFinishLaunching(_ note: Notification) {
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
                self.open(config)
            }
        }
    }

    func application(_ app: NSApplication, open urls: [URL]) {
        for url in urls where navigation(appHost: host, url: url.absoluteString) == .same {
            if let webView { webView.load(URLRequest(url: url)) } else { pending = url }
        }
    }

    /// The agent, calling `failed` on the main queue if a call can't be
    /// made or answered.
    private func agentProxy(_ failed: @escaping (String) -> Void) -> AgentProtocol? {
        agent?.remoteObjectProxyWithErrorHandler { error in
            DispatchQueue.main.async { failed(error.localizedDescription) }
        } as? AgentProtocol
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
        view = config.view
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
        configuration.userContentController.addScriptMessageHandler(self, contentWorld: .page, name: "kith")
        configuration.preferences.javaScriptCanOpenWindowsAutomatically = true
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
        webView.uiDelegate = dialogs
        webView.allowsBackForwardNavigationGestures = true
        let window = NSWindow(
            contentRect: webView.frame,
            styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        window.title = config.chrome.label
        window.contentView = webView
        window.delegate = self
        window.setFrameAutosaveName("main")
        window.tabbingMode = .disallowed
        titleObservation = webView.observe(\.title) { [weak window] view, _ in
            if let title = view.title, !title.isEmpty { window?.title = title }
        }
        self.webView = webView
        self.window = window
        chrome = Chrome(window: window, webView: webView, chrome: config.chrome)
        chrome?.viewChanged(view)
        dialogs.window = window
        downloads.window = window
        installScript()
        window.makeKeyAndOrderFront(nil)
        NSApp.activate()

        let start = pending ?? URL(string: config.startUrl) ?? URL(string: "https://\(host)/")!
        pending = nil
        webView.load(URLRequest(url: start))
    }

    // MARK: window.kith

    private static let pageScript: String = {
        guard let url = Bundle(for: AppWindow.self).url(forResource: "page", withExtension: "js"),
            let script = try? String(contentsOf: url, encoding: .utf8)
        else {
            log.fault("page.js is missing: no window.kith")
            return "() => {}"
        }
        return script
    }()

    /// page.js with the view now, for the pages from here on.
    private func installScript() {
        guard let controller = webView?.configuration.userContentController else { return }
        scriptKey = Self.withoutRtt(view)
        let host = String(decoding: (try? JSONEncoder().encode(self.host)) ?? Data("\"\"".utf8), as: UTF8.self)
        controller.removeAllUserScripts()
        controller.addUserScript(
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
            guard let next = try? JSONDecoder().decode(WindowChrome.self, from: data), next != self.chrome?.chrome
            else { return }
            self.chrome?.apply(next)
        }
    }

    nonisolated func viewChanged(_ view: String) {
        DispatchQueue.main.async { self.show(view) }
    }

    private func show(_ next: String) {
        view = next
        chrome?.viewChanged(next)
        if Self.withoutRtt(next) != scriptKey { installScript() }
        // The page there now, and through it its frames of the app.
        webView?.evaluateJavaScript("window.__kithView?.(\(next)); undefined")
    }

    func userContentController(
        _ controller: WKUserContentController, didReceive message: WKScriptMessage,
        replyHandler: @escaping (Any?, String?) -> Void
    ) {
        let origin = message.frameInfo.securityOrigin
        guard origin.protocol == "https", origin.host == host, origin.port == 0 || origin.port == 443,
            let body = message.body as? [String: Any]
        else {
            log.error("kith message from \(origin.host, privacy: .public) refused")
            return replyHandler(nil, "not allowed")
        }
        switch body["type"] as? String {
        case "view": replyHandler(view, nil)
        case "addBackend": requestBackend(body["link"] as? String, reply: replyHandler)
        default: replyHandler(nil, "unknown message")
        }
    }

    // MARK: kith.addBackend

    /// A page asked to add `link` as a backend: the user says whether, in
    /// a sheet on the window, if nothing refuses it first.
    private func requestBackend(_ link: String?, reply: @escaping (Any?, String?) -> Void) {
        func refuse(_ why: String) {
            log.info("BACKEND_REQUEST_REFUSED \(why, privacy: .public)")
            reply(["result": "error", "error": why], nil)
        }
        guard let link, link.count <= 4096 else { return refuse("not a link") }
        guard backendRequest == nil else { return refuse("another request is waiting for the user") }
        guard let window, window.occlusionState.contains(.visible), !window.isMiniaturized else {
            return refuse("the app's window isn't in front")
        }
        backendRequest = reply
        let done = { (why: String?) in
            guard let why else { return self.askForBackend(link) }
            self.backendRequest = nil
            refuse(why)
        }
        agentProxy({ _ in done("Kith isn't running") })?
            .backendRequestRefusal(appHost: host, link: link) { why in
                DispatchQueue.main.async { done(why) }
            }
    }

    private func askForBackend(_ link: String) {
        guard let window else { return answerBackendRequest(["result": "cancelled"]) }
        let label = chrome?.chrome.label ?? host
        let info = try? inspectLink(link: link)
        let existing = (try? JSONSerialization.jsonObject(with: Data(view.utf8)) as? [String: Any])
            .flatMap { $0["backends"] as? [[String: Any]] }?
            .first { $0["id"] as? String == info?.endpointId }

        let alert = NSAlert()
        alert.messageText = "Let \(label) use another server?"
        alert.informativeText =
            "\(label) wants to connect to this server as you. The server knows this Mac by an identity "
            + "used only by \(label)."
            + (info?.hasInvite == true ? " This Mac pairs with it using the invite in the link." : "")
        let stack = NSStackView()
        stack.orientation = .vertical
        stack.alignment = .leading
        if let info {
            let fingerprint = NSTextField(labelWithString: "Fingerprint: \(info.fingerprint)")
            fingerprint.font = .monospacedSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular)
            fingerprint.isSelectable = true
            fingerprint.setAccessibilityIdentifier("backend_request_fingerprint")
            stack.addArrangedSubview(fingerprint)
        }
        let name = NSTextField(string: "")
        if let existing {
            let named = (existing["name"] as? String).map { " (\($0))" } ?? ""
            let note = NSTextField(wrappingLabelWithString: "It's one of \(label)'s servers already\(named).")
            note.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
            stack.addArrangedSubview(note)
        } else {
            name.placeholderString = "Name (optional)"
            name.setAccessibilityIdentifier("backend_request_name")
            name.widthAnchor.constraint(equalToConstant: 260).isActive = true
            stack.addArrangedSubview(name)
        }
        stack.frame.size = stack.fittingSize
        alert.accessoryView = stack

        let allow = alert.addButton(withTitle: "Allow")
        let deny = alert.addButton(withTitle: "Don't Allow")
        // A page brings this up: neither a keystroke nor a click meant for
        // the page confirms it.
        allow.keyEquivalent = ""
        deny.keyEquivalent = "\u{1b}"
        allow.isEnabled = false
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { allow.isEnabled = true }
        allow.setAccessibilityIdentifier("backend_request_allow")
        deny.setAccessibilityIdentifier("backend_request_deny")
        log.info("BACKEND_REQUEST app=\(self.host, privacy: .public)")

        alert.beginSheetModal(for: window) { response in
            guard response == .alertFirstButtonReturn else {
                log.info("BACKEND_REQUEST_CANCELLED app=\(self.host, privacy: .public)")
                return self.answerBackendRequest(["result": "cancelled"])
            }
            let failed = { (error: String) in
                log.error("BACKEND_REQUEST_FAILED app=\(self.host, privacy: .public): \(error, privacy: .public)")
                self.answerBackendRequest(["result": "error", "error": error])
                self.showError("Couldn't add the server", error)
            }
            self.agentProxy({ failed("Kith isn't running: \($0)") })?
                .addBackend(appHost: self.host, link: link, name: name.stringValue) { backend, error in
                    DispatchQueue.main.async {
                        guard let backend else { return failed(error ?? "failed") }
                        log.info("BACKEND_REQUEST_ADDED app=\(self.host, privacy: .public)")
                        self.answerBackendRequest(["result": "added", "host": backend])
                    }
                }
        }
    }

    private func answerBackendRequest(_ answer: [String: String]) {
        backendRequest?(answer, nil)
        backendRequest = nil
    }

    private func showError(_ title: String, _ message: String) {
        guard let window else { return }
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = message
        alert.beginSheetModal(for: window)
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
        // `<a download>` (same origin, or blob: and data:) saves the file.
        let allow: WKNavigationActionPolicy = action.shouldPerformDownload ? .download : .allow
        if let frame = action.targetFrame, !frame.isMainFrame {
            return decisionHandler(frameAllowed(appHost: host, url: url) ? allow : .cancel)
        }
        guard action.targetFrame != nil else {
            // window.open / target=_blank: here, for now.
            decisionHandler(.cancel)
            return openNewWindow(action.request)
        }
        switch navigation(appHost: host, url: url) {
        case .same, .inline:
            // Sending a form again (back or forward to its page). A reload
            // of such a page is a GET in WebKit: nothing is sent again.
            let again: Set<WKNavigationType> = [.formResubmitted, .reload, .backForward]
            if again.contains(action.navigationType), action.request.httpMethod == "POST" {
                return dialogs.confirmResend { decisionHandler($0 ? allow : .cancel) }
            }
            decisionHandler(allow)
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

    /// A load meant for a new window: this window has the app's own pages,
    /// and the others go where links to them go.
    private func openNewWindow(_ request: URLRequest) {
        guard let url = request.url else { return }
        switch navigation(appHost: host, url: url.absoluteString) {
        case .same, .inline: webView?.load(request)
        case .drop(let why): log.info("dropped \(url, privacy: .public): \(why, privacy: .public)")
        case .app(let other): openApp(other, url: url)
        case .out: NSWorkspace.shared.open(url)
        }
    }

    /// Responses to save rather than show: attachments, and what WebKit
    /// can't show.
    func webView(
        _ webView: WKWebView, decidePolicyFor response: WKNavigationResponse,
        decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void
    ) {
        let disposition = (response.response as? HTTPURLResponse)?.value(forHTTPHeaderField: "Content-Disposition")
        let attachment = disposition?.trimmingCharacters(in: .whitespaces).lowercased().hasPrefix("attachment")
        decisionHandler(attachment == true || !response.canShowMIMEType ? .download : .allow)
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        download.delegate = downloads
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        download.delegate = downloads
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

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        switch item.action {
        case #selector(toggleNavigationBar(_:)):
            item.title = chrome?.chrome.barShown == true ? "Hide Navigation Bar" : "Show Navigation Bar"
            return chrome != nil
        case #selector(actualSize(_:)): return webView.map { $0.pageZoom != 1 } ?? false
        default: return webView != nil
        }
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        webView.reload()
    }

    // MARK: menus

    /// The user's "Show Navigation Bar", kept with the app (as on Android):
    /// every window of it follows, now and next time.
    @objc func toggleNavigationBar(_ sender: Any?) {
        guard let chrome else { return }
        agentProxy({ self.showError("Couldn't change the navigation bar", $0) })?
            .setShowBar(host: host, show: !chrome.chrome.barShown) { error in
                guard let error else { return }
                DispatchQueue.main.async { self.showError("Couldn't change the navigation bar", error) }
            }
    }

    @objc func actualSize(_ sender: Any?) { webView?.pageZoom = 1 }
    @objc func zoomIn(_ sender: Any?) { zoom(by: 1.1) }
    @objc func zoomOut(_ sender: Any?) { zoom(by: 1 / 1.1) }

    private func zoom(by factor: CGFloat) {
        guard let webView else { return }
        webView.pageZoom = min(3, max(0.5, webView.pageZoom * factor))
    }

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
            item("Show Navigation Bar", #selector(toggleNavigationBar(_:)), "b", [.command, .shift]),
            .separator(),
            item("Reload Page", #selector(WKWebView.reload(_:)), "r"),
            item("Back", #selector(WKWebView.goBack(_:)), "["),
            item("Forward", #selector(WKWebView.goForward(_:)), "]"),
            .separator(),
            item("Actual Size", #selector(actualSize(_:)), "0"),
            item("Zoom In", #selector(zoomIn(_:)), "+"),
            item("Zoom Out", #selector(zoomOut(_:)), "-"),
            .separator(),
            item("Enter Full Screen", #selector(NSWindow.toggleFullScreen(_:)), "f", [.command, .control]),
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
        // `kill -USR1 <pid>`: the page's text into the log, to see where a
        // page got to (e2e/test_macos.py).
        signal(SIGUSR1, SIG_IGN)
        sigusr1 = DispatchSource.makeSignalSource(signal: SIGUSR1, queue: .main)
        sigusr1?.setEventHandler {
            let visible = delegate?.window?.occlusionState.contains(.visible) ?? false
            log.info("page: window visible: \(visible), app active: \(NSApp.isActive)")
            delegate?.webView?.evaluateJavaScript("location.href + '\\n' + document.body.innerText") { text, error in
                for line in String(describing: text ?? error as Any).split(separator: "\n") {
                    log.info("page: \(line, privacy: .public)")
                }
            }
        }
        sigusr1?.resume()
    #endif
    app.run()
    return 0
}
