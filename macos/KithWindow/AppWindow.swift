// One of an app's windows (AppProcess has the process and the rest): a
// WKWebView of the app's pages.
//
// - Where loads go: tunnel-ffi's `navigation` and `frameAllowed`. A
//   window.open or target=_blank to the app's own pages opens another
//   window, in front of this one and the size the page asked for; one
//   elsewhere goes where a link there goes.
// - The page's dialogs and file inputs: WebDialogs. Downloads: Downloads.
// - Around the pages: Chrome (the navigation bar, the theme colour, the
//   subtitle); the rest is in the menu bar.
// - Instead of the page while it can't load: Offline (connecting and
//   offline screens, tunnel-ffi's `Recovery`).
// - kith.addBackend asks the user in a sheet on the page's window.
//
// Closing the window (the user, or the page's window.close()) ends its
// page: `pagehide` and `unload` run, so a page can close the windows it
// opened with it.

import AppKit
import TunnelFFI
import WebKit

final class AppWindow: NSObject, NSWindowDelegate, WKNavigationDelegate, NSMenuItemValidation {
    private unowned let app: AppProcess
    let window: NSWindow
    let webView: WKWebView
    /// The connecting and offline screens.
    let offline: Offline
    /// Around the pages: the navigation bar, the tint, the subtitle.
    private let chrome: Chrome
    private(set) lazy var dialogs = WebDialogs(
        appHost: app.host, label: { [unowned self] in app.label },
        openWindow: { [unowned self] in openWindow($0, $1, $2) },
        closed: { [unowned self] in window.close() })
    private let downloads = Downloads()
    private var titleObservation: NSKeyValueObservation?
    /// Opened by a page, and nothing of the app shown in it yet: a window
    /// whose first load goes elsewhere closes again.
    private var blank: Bool
    /// A page's kith.addBackend waiting for the user.
    private var backendRequest: ((Any?, String?) -> Void)?

    private var host: String { app.host }

    /// A window for `configuration`'s pages: the first (`after` nil, where
    /// it was last time), or one a page of `after` opened, `size` big.
    init(app: AppProcess, configuration: WKWebViewConfiguration, size: NSSize?, after opener: AppWindow?) {
        self.app = app
        let config = app.config!
        let frame = NSRect(origin: .zero, size: size ?? NSSize(width: 1000, height: 720))
        let webView = WKWebView(frame: frame, configuration: configuration)
        let window = NSWindow(
            contentRect: frame, styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered,
            defer: false)
        self.webView = webView
        self.window = window
        offline = Offline(
            host: app.host, state: app.state ?? config.state, chrome: config.chrome,
            load: { [weak webView] in webView?.load(URLRequest(url: $0)) },
            retry: { [weak app] answer in app?.retryServer(answer) },
            openKith: { [weak app] in app?.openKith() })
        chrome = Chrome(window: window, webView: webView, chrome: config.chrome)
        blank = opener != nil
        super.init()

        webView.navigationDelegate = self
        webView.uiDelegate = dialogs
        webView.allowsBackForwardNavigationGestures = true
        let content = NSView(frame: frame)
        for view in [webView, offline.overlay] {
            view.frame = content.bounds
            view.autoresizingMask = [.width, .height]
            content.addSubview(view)
        }
        window.isReleasedWhenClosed = false
        window.title = config.chrome.label
        window.contentView = content
        window.delegate = self
        window.tabbingMode = .disallowed
        if let opener {
            let top = NSPoint(x: opener.window.frame.minX, y: opener.window.frame.maxY)
            window.cascadeTopLeft(from: NSPoint(x: top.x + 24, y: top.y - 24))
        } else {
            window.setFrameAutosaveName("main")
        }
        titleObservation = webView.observe(\.title) { [weak window] view, _ in
            if let title = view.title, !title.isEmpty { window?.title = title }
        }
        chrome.viewChanged(app.view)
        dialogs.window = window
        downloads.window = window
    }

    func load(_ url: URL) {
        webView.load(URLRequest(url: url))
    }

    // MARK: from the agent, through AppProcess

    func chromeChanged(_ next: WindowChrome) {
        chrome.apply(next)
        offline.chromeChanged(next)
    }

    func viewChanged(_ next: String) {
        chrome.viewChanged(next)
        // The page there now, and through it its frames of the app.
        webView.evaluateJavaScript("window.__kithView?.(\(next)); undefined")
    }

    // MARK: the window

    /// Only a window one can see keeps its server in use.
    func windowDidChangeOcclusionState(_ note: Notification) {
        offline.setForeground(window.occlusionState.contains(.visible))
    }

    /// The page goes with the window: once nothing holds the web view,
    /// WebKit ends the page (`pagehide`, `unload`).
    func windowWillClose(_ note: Notification) {
        titleObservation = nil
        answerBackendRequest(["result": "cancelled"])
        webView.stopLoading()
        webView.removeFromSuperview()
        app.windowClosed(self)
    }

    /// window.open and target=_blank: another window for the app's own
    /// pages (and blank ones a script fills); the rest goes where a link
    /// there goes.
    private func openWindow(
        _ configuration: WKWebViewConfiguration, _ action: WKNavigationAction, _ features: WKWindowFeatures
    ) -> WKWebView? {
        let url = action.request.url
        if let refusal = exposedRefusal(action, url?.absoluteString ?? "") {
            log.info("EXPOSED_REFUSED \(refusal, privacy: .public)")
            return nil
        }
        let target = url.map { navigation(appHost: host, url: $0.absoluteString) } ?? .inline
        switch target {
        case .same, .inline:
            return app.openWindow(configuration: configuration, features: features, opener: self)
        default:
            if let url { goElsewhere(target, url) }
            return nil
        }
    }

    // MARK: kith.addBackend

    var backendRequestWaiting: Bool { backendRequest != nil }

    /// A page asked to add `link` as a backend: the user says whether, in
    /// a sheet on the window, if nothing refuses it first.
    func requestBackend(_ link: String?, reply: @escaping (Any?, String?) -> Void) {
        func refuse(_ why: String) {
            log.info("BACKEND_REQUEST_REFUSED \(why, privacy: .public)")
            reply(["result": "error", "error": why], nil)
        }
        guard let link, link.count <= 4096 else { return refuse("not a link") }
        guard !app.backendRequestWaiting else { return refuse("another request is waiting for the user") }
        guard window.occlusionState.contains(.visible), !window.isMiniaturized else {
            return refuse("the app's window isn't in front")
        }
        backendRequest = reply
        let done = { (why: String?) in
            guard let why else { return self.askForBackend(link) }
            self.backendRequest = nil
            refuse(why)
        }
        app.agentProxy({ _ in done("Kith isn't running") })?
            .backendRequestRefusal(appHost: host, link: link) { why in
                DispatchQueue.main.async { done(why) }
            }
    }

    private func askForBackend(_ link: String) {
        guard window.isVisible else { return answerBackendRequest(["result": "cancelled"]) }
        let label = app.label
        let info = try? inspectLink(link: link)
        let existing = (try? JSONSerialization.jsonObject(with: Data(app.view.utf8)) as? [String: Any])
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
            self.app.agentProxy({ failed("Kith isn't running: \($0)") })?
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
        guard window.isVisible else { return }
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = message
        alert.beginSheetModal(for: window)
    }

    // MARK: loads, for the offline screen

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        blank = false
        offline.committed()
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        offline.loaded()
    }

    /// The main document didn't load: the server didn't answer, or it
    /// failed. Not a load stopped on purpose (a download, a link elsewhere,
    /// another load).
    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        let error = error as NSError
        if error.domain == NSURLErrorDomain, error.code == NSURLErrorCancelled { return }
        if error.domain == "WebKitErrorDomain", error.code == 102 { return }  // frame load interrupted
        let failing = (error.userInfo[NSURLErrorFailingURLErrorKey] as? URL) ?? webView.url
        guard let url = failing, url.host?.lowercased() == host else { return }
        log.info("load failed: \(error.domain, privacy: .public) \(error.code)")
        blank = false
        offline.failed(url, error)
    }

    // MARK: the tunnel's certificates

    func webView(
        _ webView: WKWebView, didReceive challenge: URLAuthenticationChallenge,
        completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void
    ) {
        let space = challenge.protectionSpace
        guard space.authenticationMethod == NSURLAuthenticationMethodServerTrust,
            space.host.lowercased().hasSuffix(".alt"), let trust = space.serverTrust, let ca = app.ca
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
        if let refusal = exposedRefusal(action, url) {
            log.info("EXPOSED_REFUSED \(refusal, privacy: .public)")
            return decisionHandler(.cancel)
        }
        if let frame = action.targetFrame, !frame.isMainFrame {
            return decisionHandler(frameAllowed(appHost: host, url: url) ? allow : .cancel)
        }
        let target = navigation(appHost: host, url: url)
        switch target {
        case .same, .inline:
            // target=_blank: allowed, WebKit asks WebDialogs for the window.
            if action.targetFrame == nil { return decisionHandler(allow) }
            // Sending a form again (back or forward to its page). A reload
            // of such a page is a GET in WebKit: nothing is sent again.
            let again: Set<WKNavigationType> = [.formResubmitted, .reload, .backForward]
            if again.contains(action.navigationType), action.request.httpMethod == "POST" {
                return dialogs.confirmResend { decisionHandler($0 ? allow : .cancel) }
            }
            decisionHandler(allow)
        default:
            decisionHandler(.cancel)
            goElsewhere(target, action.request.url!)
            // A window a page opened for somewhere else has nothing to show.
            if blank, action.targetFrame != nil { window.close() }
        }
    }

    /// Why a load to or from what the app's server exposes (`<label>-<host>`,
    /// docs/design.md, "Framing") must not happen, or nil. `frameAllowed`
    /// lets the app's exposed hosts into frames, and `navigation` never
    /// makes one the page; on top of those:
    /// 1. an exposed host is framed only by the app's own pages or itself,
    ///    and only while the rule list keeping its requests from the app is
    ///    in (`AppProcess.exposedFramesGuarded`);
    /// 2. a document on an exposed host loads nothing of the app's (`.alt`
    ///    hosts other than itself), in a frame or as the window's page,
    ///    which `window.open` also comes through (`openWindow`).
    private func exposedRefusal(_ action: WKNavigationAction, _ url: String) -> String? {
        let to = URL(string: url)?.host?.lowercased()
        // The source frame's origin, also for the about:blank and srcdoc
        // frames an exposed page makes (they have its origin).
        let from = action.sourceFrame.securityOrigin.host.lowercased()
        if exposedApp(host: from) != nil, let to, to.hasSuffix(".alt"), to != from {
            return "\(to) from \(from)"
        }
        if let to, exposedApp(host: to) != nil, action.targetFrame?.isMainFrame == false {
            if !app.exposedFramesGuarded { return "\(to): no rule list" }
            if from != host && from != to { return "\(to) framed by \(from)" }
        }
        return nil
    }

    /// A load that doesn't stay in the app's windows.
    private func goElsewhere(_ target: Navigation, _ url: URL) {
        switch target {
        case .same, .inline: break
        case .drop(let why): log.info("dropped \(url, privacy: .public): \(why, privacy: .public)")
        case .app(let other): app.openApp(other, url: url)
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

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        webView.reload()
    }

    // MARK: menus (through the key window: its delegate)

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        switch item.action {
        case #selector(toggleNavigationBar(_:)):
            item.title = chrome.chrome.barShown ? "Hide Navigation Bar" : "Show Navigation Bar"
            return true
        case #selector(actualSize(_:)): return webView.pageZoom != 1
        default: return true
        }
    }

    /// Reload: while the offline screen is up, try again (dial, and load
    /// the page if the server answers); otherwise reload the page.
    @objc func reloadPage(_ sender: Any?) {
        if !offline.retryNow("reload") { webView.reload() }
    }

    /// The user's "Show Navigation Bar", kept with the app (as on Android):
    /// every window of it follows, now and next time.
    @objc func toggleNavigationBar(_ sender: Any?) {
        app.agentProxy({ self.showError("Couldn't change the navigation bar", $0) })?
            .setShowBar(host: host, show: !chrome.chrome.barShown) { error in
                guard let error else { return }
                DispatchQueue.main.async { self.showError("Couldn't change the navigation bar", error) }
            }
    }

    @objc func actualSize(_ sender: Any?) { webView.pageZoom = 1 }
    @objc func zoomIn(_ sender: Any?) { zoom(by: 1.1) }
    @objc func zoomOut(_ sender: Any?) { zoom(by: 1 / 1.1) }

    private func zoom(by factor: CGFloat) {
        webView.pageZoom = min(3, max(0.5, webView.pageZoom * factor))
    }
}
