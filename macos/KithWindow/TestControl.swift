// Debug builds only: the end-to-end checks (e2e/test_macos.py) drive an
// app's window from inside its process, rather than with the pointer and
// keyboard as XCUITest would (which takes over the desktop). Launched
// with KITH_TEST_CONTROL=<directory>, the window listens on
// <directory>/<the app host's first 16 characters>.sock for JSON
// requests, one per line, each answered with one line:
//
// - {"op": "find", "id": ...}: whether the control with that
//   accessibility identifier is there (in any window or sheet), and
//   enabled.
// - {"op": "click", "id": ...}: clicks it (`performClick`, which runs its
//   action as a click does); refused while it's disabled.
// - {"op": "set", "id": ..., "value": ...}: a text field's text.
// - {"op": "js", "script": ...}: runs the script in the page (as an async
//   function body, in the page's world) and answers its value; an error
//   after 10 s (while the page waits in alert(), it runs nothing).
// - {"op": "front"}: the window in front of the others, without taking
//   focus from the app that has it.
// - {"op": "pick", "paths": [...]}: the next file input gets these files
//   (none: as if cancelled) without the open panel.
// - {"op": "panel"}: whether the open panel is up; {"op": "cancel-panel"}
//   cancels it.
//
// Answers are {"ok": true, ...} or {"ok": false, "error": ...}.

#if DEBUG
    import AppKit
    import WebKit

    enum TestControl {
        /// The answer for the next file input, from `pick`.
        private static var pick: [URL]?

        static func takePick() -> [URL]? {
            defer { pick = nil }
            return pick
        }

        static func start(_ app: AppProcess) {
            guard let dir = ProcessInfo.processInfo.environment["KITH_TEST_CONTROL"] else { return }
            let path = "\(dir)/\(app.host.prefix(16)).sock"
            var addr = sockaddr_un()
            addr.sun_family = sa_family_t(AF_UNIX)
            let bytes = Array(path.utf8)
            guard bytes.count < MemoryLayout.size(ofValue: addr.sun_path) else {
                return log.error("test control: \(path, privacy: .public) is too long")
            }
            withUnsafeMutableBytes(of: &addr.sun_path) { $0.copyBytes(from: bytes) }
            unlink(path)
            let fd = socket(AF_UNIX, SOCK_STREAM, 0)
            let bound = withUnsafePointer(to: &addr) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
                }
            }
            guard fd >= 0, bound == 0, listen(fd, 4) == 0 else {
                return log.error("test control: can't listen on \(path, privacy: .public)")
            }
            log.info("test control on \(path, privacy: .public)")
            Thread.detachNewThread {
                while true {
                    let client = accept(fd, nil, nil)
                    if client >= 0 { Thread.detachNewThread { serve(client, app) } }
                }
            }
        }

        /// One client: a request per line, each answered in turn.
        private static func serve(_ fd: Int32, _ app: AppProcess) {
            let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
            var buffer = Data()
            while true {
                let data = handle.availableData
                if data.isEmpty { return }
                buffer.append(data)
                while let newline = buffer.firstIndex(of: UInt8(ascii: "\n")) {
                    let line = buffer[..<newline]
                    buffer.removeSubrange(...newline)
                    let request = (try? JSONSerialization.jsonObject(with: line)) as? [String: Any] ?? [:]
                    let done = DispatchSemaphore(value: 0)
                    var answer: [String: Any] = [:]
                    DispatchQueue.main.async {
                        perform(request, app) {
                            answer = $0
                            done.signal()
                        }
                    }
                    done.wait()
                    var out = (try? JSONSerialization.data(withJSONObject: answer)) ?? Data("{}".utf8)
                    out.append(UInt8(ascii: "\n"))
                    handle.write(out)
                }
            }
        }

        private static func perform(
            _ request: [String: Any], _ app: AppProcess, _ reply: @escaping ([String: Any]) -> Void
        ) {
            let fail = { (error: String) in reply(["ok": false, "error": error]) }
            let id = request["id"] as? String ?? ""
            // `window`: which, oldest first; the one in front without.
            let window = (request["window"] as? Int).flatMap { app.windows.indices.contains($0) ? app.windows[$0] : nil }
                ?? (request["window"] == nil ? app.front : nil)
            switch request["op"] as? String {
            case "find":
                let control = find(id) as? NSControl
                reply(["ok": true, "found": control != nil, "enabled": control?.isEnabled ?? false])
            case "click":
                guard let button = find(id) as? NSButton else { return fail("no button \(id)") }
                guard button.isEnabled else { return fail("disabled") }
                button.performClick(nil)
                reply(["ok": true])
            case "set":
                guard let field = find(id) as? NSTextField else { return fail("no text field \(id)") }
                field.stringValue = request["value"] as? String ?? ""
                reply(["ok": true])
            case "js":
                guard let webView = window?.webView else { return fail("no page") }
                var answered = false
                let once = { (answer: [String: Any]) in
                    if !answered { reply(answer) }
                    answered = true
                }
                DispatchQueue.main.asyncAfter(deadline: .now() + 10) {
                    once(["ok": false, "error": "timed out"])
                }
                webView.callAsyncJavaScript(
                    request["script"] as? String ?? "", arguments: [:], in: nil, in: .page
                ) { result in
                    let reply = once
                    let fail = { once(["ok": false, "error": $0]) }
                    switch result {
                    case .success(let value):
                        let json = JSONSerialization.isValidJSONObject([value]) ? value : String(describing: value)
                        reply(["ok": true, "value": json])
                    case .failure(let error):
                        fail(String(describing: error))
                    }
                }
            case "pick":
                pick = (request["paths"] as? [String] ?? []).map { URL(fileURLWithPath: $0) }
                reply(["ok": true])
            case "panel":
                reply(["ok": true, "open": app.windows.contains { $0.dialogs.openPanel != nil }])
            case "cancel-panel":
                guard let panel = app.windows.lazy.compactMap({ $0.dialogs.openPanel }).first else { return fail("no open panel") }
                panel.cancel(nil)
                reply(["ok": true])
            case "front":
                guard let window else { return fail("no window") }
                window.window.orderFrontRegardless()
                reply(["ok": true])
            case "windows":
                reply(["ok": true, "count": app.windows.count, "urls": app.windows.map { $0.webView.url?.absoluteString ?? "" }])
            case "close":
                guard let window else { return fail("no window") }
                window.window.performClose(nil)
                reply(["ok": true])
            default:
                fail("unknown op")
            }
        }

        /// The view with accessibility identifier `id`, in any window on
        /// screen (sheets are windows too).
        private static func find(_ id: String) -> NSView? {
            func search(_ view: NSView) -> NSView? {
                if view.accessibilityIdentifier() == id { return view }
                for sub in view.subviews {
                    if let found = search(sub) { return found }
                }
                return nil
            }
            for window in NSApp.windows where window.isVisible {
                if let root = window.contentView?.superview ?? window.contentView, let found = search(root) {
                    return found
                }
            }
            return nil
        }
    }
#endif
