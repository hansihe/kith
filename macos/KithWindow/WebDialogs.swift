// Web dialogs for an app's window: WebKit's UI delegate, answered with
// sheets on the window (alert, confirm, prompt, leaving a page, sending a
// form again) and the open panel for file inputs. WebKit draws `<select>`
// and the date and time inputs itself. Popups are allowed, as on Android:
// AppWindow decides where they open, and closes its window when WebKit
// says the page closed.
//
// Each logs `PROMPT <type>` and then `PROMPT_ANSWER <type> <answer>`. The
// buttons carry the identifiers the Android app's dialogs have as test tags
// (prompt_ok, prompt_cancel, prompt_field, prompt_leave, prompt_stay,
// prompt_resend), as accessibility identifiers for the e2e checks.

import AppKit
import UniformTypeIdentifiers
import WebKit

final class WebDialogs: NSObject, WKUIDelegate {
    private let appHost: String
    /// The app's name, for the sheets' titles.
    private let label: () -> String
    /// window.open and target=_blank: the web view for the new window, or
    /// nil when it opens elsewhere.
    private let openWindow: (WKWebViewConfiguration, WKNavigationAction, WKWindowFeatures) -> WKWebView?
    /// The page closed its window.
    private let closed: () -> Void
    weak var window: NSWindow?
    /// The open panel being shown, for the e2e checks.
    private(set) var openPanel: NSOpenPanel?

    init(
        appHost: String, label: @escaping () -> String,
        openWindow: @escaping (WKWebViewConfiguration, WKNavigationAction, WKWindowFeatures) -> WKWebView?,
        closed: @escaping () -> Void
    ) {
        self.appHost = appHost
        self.label = label
        self.openWindow = openWindow
        self.closed = closed
    }

    // MARK: sheets

    /// An alert from `frame`: titled with the app's name, or with the
    /// frame's host when another origin (a backend) asks.
    private func alert(_ frame: WKFrameInfo, _ message: String) -> NSAlert {
        let alert = NSAlert()
        let origin = frame.securityOrigin.host
        alert.messageText = origin == appHost || origin.isEmpty ? label() : origin
        alert.informativeText = message.count > 2000 ? message.prefix(2000) + "…" : message
        return alert
    }

    @discardableResult
    private func button(_ alert: NSAlert, _ title: String, _ id: String) -> NSButton {
        let button = alert.addButton(withTitle: title)
        button.setAccessibilityIdentifier(id)
        return button
    }

    /// Shows `alert` on the window; `done` gets whether its first button
    /// was chosen (false without a window).
    private func ask(_ type: String, _ alert: NSAlert, _ done: @escaping (Bool) -> Void) {
        guard let window else {
            log.error("PROMPT \(type, privacy: .public) dismissed: no window")
            return done(false)
        }
        log.info("PROMPT \(type, privacy: .public)")
        alert.beginSheetModal(for: window) { done($0 == .alertFirstButtonReturn) }
    }

    private func answered(_ type: String, _ answer: String) {
        log.info("PROMPT_ANSWER \(type, privacy: .public) \(answer, privacy: .public)")
    }

    func webView(
        _ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
        initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping () -> Void
    ) {
        let alert = alert(frame, message)
        button(alert, "OK", "prompt_ok")
        ask("alert", alert) { _ in
            self.answered("alert", "ok")
            completionHandler()
        }
    }

    func webView(
        _ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
        initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (Bool) -> Void
    ) {
        let alert = alert(frame, message)
        button(alert, "OK", "prompt_ok")
        button(alert, "Cancel", "prompt_cancel")
        ask("confirm", alert) { ok in
            self.answered("confirm", ok ? "ok" : "cancel")
            completionHandler(ok)
        }
    }

    func webView(
        _ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String, defaultText: String?,
        initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (String?) -> Void
    ) {
        let alert = alert(frame, prompt)
        let field = NSTextField(string: defaultText ?? "")
        field.frame.size = NSSize(width: 260, height: field.fittingSize.height)
        field.setAccessibilityIdentifier("prompt_field")
        alert.accessoryView = field
        button(alert, "OK", "prompt_ok")
        button(alert, "Cancel", "prompt_cancel")
        alert.window.initialFirstResponder = field
        ask("prompt", alert) { ok in
            self.answered("prompt", ok ? "ok" : "cancel")
            completionHandler(ok ? field.stringValue : nil)
        }
    }

    /// Leaving a page whose beforeunload asked to stay (WebKit asks only
    /// once the user did something on it). Private API: WebKit leaves
    /// without asking when the UI delegate doesn't answer this.
    @objc(_webView:runBeforeUnloadConfirmPanelWithMessage:initiatedByFrame:completionHandler:)
    func webView(
        _ webView: WKWebView, runBeforeUnloadConfirmPanelWithMessage message: String,
        initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (Bool) -> Void
    ) {
        // Like browsers, not the page's message.
        let alert = NSAlert()
        alert.messageText = "Leave this page?"
        alert.informativeText = "Changes you made in \(label()) may not be saved."
        button(alert, "Leave", "prompt_leave")
        button(alert, "Stay", "prompt_stay").keyEquivalent = "\u{1b}"
        ask("beforeunload", alert) { leave in
            self.answered("beforeunload", leave ? "leave" : "stay")
            completionHandler(leave)
        }
    }

    /// Loading a page again that came from a form, by sending the form
    /// again: `done` gets whether to.
    func confirmResend(_ done: @escaping (Bool) -> Void) {
        let alert = NSAlert()
        alert.messageText = "Send the form again?"
        alert.informativeText =
            "To show this page again, \(label()) sends what you entered again, which repeats whatever it did."
        button(alert, "Send Again", "prompt_resend")
        button(alert, "Cancel", "prompt_cancel")
        ask("repost", alert) { resend in
            self.answered("repost", resend ? "resend" : "cancel")
            done(resend)
        }
    }

    // MARK: files

    func webView(
        _ webView: WKWebView, runOpenPanelWith parameters: WKOpenPanelParameters,
        initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping ([URL]?) -> Void
    ) {
        let types = Self.acceptedTypes(parameters)
        log.info(
            "PROMPT file multiple=\(parameters.allowsMultipleSelection) directories=\(parameters.allowsDirectories) types=\(types.map(\.identifier), privacy: .public)"
        )
        let done = { (urls: [URL]?) in
            self.answered("file", urls.map { "\($0.count) picked" } ?? "cancel")
            completionHandler(urls)
        }
        #if DEBUG
            if let pick = TestControl.takePick() { return done(pick.isEmpty ? nil : pick) }
        #endif
        guard let window else { return done(nil) }
        openPanel?.cancel(nil)
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = parameters.allowsMultipleSelection
        panel.canChooseDirectories = parameters.allowsDirectories
        panel.canChooseFiles = !parameters.allowsDirectories
        if !types.isEmpty { panel.allowedContentTypes = types }
        openPanel = panel
        panel.beginSheetModal(for: window) { response in
            if self.openPanel === panel { self.openPanel = nil }
            done(response == .OK ? panel.urls : nil)
        }
    }

    /// What the input's `accept` asks for, or none (any file) when some of
    /// it has no type here: accept is a hint, and a file it meant should
    /// stay pickable. Private API: WKOpenPanelParameters has no accept
    /// types in public.
    private static func acceptedTypes(_ parameters: WKOpenPanelParameters) -> [UTType] {
        func strings(_ name: String) -> [String] {
            let selector = NSSelectorFromString(name)
            guard parameters.responds(to: selector) else { return [] }
            return parameters.perform(selector)?.takeUnretainedValue() as? [String] ?? []
        }
        var types: [UTType] = []
        for mime in strings("_acceptedMIMETypes") {
            let wildcards: [String: UTType] = ["image/*": .image, "video/*": .movie, "audio/*": .audio, "text/*": .text]
            guard let type = wildcards[mime.lowercased()] ?? UTType(mimeType: mime) else { return [] }
            types.append(type)
        }
        for ext in strings("_acceptedFileExtensions") {
            let ext = ext.hasPrefix(".") ? String(ext.dropFirst()) : ext
            guard let type = UTType(filenameExtension: ext) else { return [] }
            types.append(type)
        }
        return types
    }

    // MARK: new windows

    /// window.open and target=_blank. A page's own popups (not in answer
    /// to a click) are allowed (`javaScriptCanOpenWindowsAutomatically`).
    func webView(
        _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
        for action: WKNavigationAction, windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
        log.info("PROMPT popup")
        return openWindow(configuration, action, windowFeatures)
    }

    /// window.close() from a page WebKit lets close its window (one a
    /// script opened); page.js asks AppProcess for the others.
    func webViewDidClose(_ webView: WKWebView) {
        closed()
    }
}
