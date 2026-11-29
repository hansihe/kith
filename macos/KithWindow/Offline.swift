// What an app's window shows instead of its page, as on the phone:
//
// - Connecting: nothing has loaded 500 ms after the window opened. "Connecting
//   to X…", or what the tunnel knows already (unreachable, not paired).
// - Offline: the main document failed. Why, when the server was last seen,
//   Try Again, and what Kith does about it.
//
// Both are on the app's background colour with its icon. When to show
// which and when to load the page again is tunnel-ffi's `Recovery`
// (recovery.rs), as on Android: this feeds it the window's loads, the
// server's state (from the agent) and the clock, and does what it says.

import AppKit
import SwiftUI
import TunnelFFI

/// What the screens show; `Offline` keeps it current.
@MainActor
final class OfflineModel: ObservableObject {
    @Published var offline: OfflineView?
    /// Nothing loaded yet, a while after the window opened.
    @Published var connecting = false
    @Published var state: WindowState
    @Published var chrome: WindowChrome

    init(state: WindowState, chrome: WindowChrome) {
        self.state = state
        self.chrome = chrome
    }

    var showing: Bool { offline != nil || connecting }
}

/// Drives `Recovery` for one window and shows its screens over the page.
@MainActor
final class Offline {
    let model: OfflineModel
    /// Over the page; hidden while there's nothing to show, so clicks reach
    /// the page.
    let overlay: NSView
    private let recovery: Recovery
    private let load: (URL) -> Void
    private let retry: (@escaping (WindowState) -> Void) -> Void
    private var wake: DispatchWorkItem?
    /// Something of the app has loaded: no connecting screen any more.
    private var painted = false
    private static let connectingDelay: TimeInterval = 0.5

    init(
        host: String, state: WindowState, chrome: WindowChrome, load: @escaping (URL) -> Void,
        retry: @escaping (@escaping (WindowState) -> Void) -> Void, openKith: @escaping () -> Void
    ) {
        model = OfflineModel(state: state, chrome: chrome)
        recovery = Recovery(host: host, connection: state.connection.tunnel)
        self.load = load
        self.retry = retry
        let hosting = NSHostingView(rootView: OfflineScreens(model: model, retry: {}, openKith: openKith))
        hosting.isHidden = true
        overlay = hosting
        hosting.rootView = OfflineScreens(
            model: model, retry: { [weak self] in self?.retryNow("button") }, openKith: openKith)
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.connectingDelay) { [weak self] in
            guard let self, !painted else { return }
            model.connecting = true
            updateOverlay()
        }
    }

    // MARK: what happens

    /// The page's document came in: whatever it shows, it's the app's.
    func committed() {
        painted = true
        model.connecting = false
        updateOverlay()
    }

    /// The main document of `url` failed to load.
    func failed(_ url: URL, _ error: Error) {
        painted = true
        model.connecting = false
        apply(recovery.failed(uri: url.absoluteString, detail: error.localizedDescription, nowMs: Self.now()))
    }

    func loaded() {
        apply(recovery.loaded())
    }

    func stateChanged(_ state: WindowState) {
        model.state = state
        apply(recovery.connectionChanged(connection: state.connection.tunnel, nowMs: Self.now()))
    }

    func chromeChanged(_ chrome: WindowChrome) {
        model.chrome = chrome
    }

    /// Try Again, the window coming to the front, Reload: dial now. False
    /// if the screen isn't up (then a reload is just a reload).
    @discardableResult
    func retryNow(_ why: String) -> Bool {
        guard model.offline != nil else { return false }
        apply(recovery.retryNow(why: why, nowMs: Self.now()))
        return true
    }

    func setForeground(_ foreground: Bool) {
        recovery.setForeground(foreground: foreground)
    }

    // MARK: doing what it says

    private func apply(_ update: RecoveryUpdate) {
        if model.offline != update.offline { model.offline = update.offline }
        updateOverlay()
        wake?.cancel()
        wake = nil
        if let at = update.wakeAtMs {
            let work = DispatchWorkItem { [weak self] in self?.apply(self!.recovery.tick(nowMs: Self.now())) }
            wake = work
            DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(Int(max(0, at - Self.now()))), execute: work)
        }
        for action in update.actions {
            switch action {
            case .load(let uri):
                if let url = URL(string: uri) { load(url) }
            case .retry:
                retry { [weak self] state in
                    guard let self else { return }
                    model.state = state
                    apply(recovery.retried(connection: state.connection.tunnel, nowMs: Self.now()))
                }
            }
        }
    }

    private func updateOverlay() {
        overlay.isHidden = !model.showing
    }

    /// The clock `Recovery` counts on: monotonic, in milliseconds.
    static func now() -> Int64 {
        Int64(DispatchTime.now().uptimeNanoseconds / 1_000_000)
    }
}

extension Connection {
    /// As the tunnel says it.
    var tunnel: ConnectionState {
        switch self {
        case .idle: .idle
        case .connecting: .connecting
        case .connected(let relayed, let rtt): .connected(path: relayed ? .relay : .direct, rttMs: rtt)
        case .unreachable(let since, let error): .unreachable(sinceMs: since, error: error)
        case .notPaired: .notPaired(sinceMs: 0)
        }
    }
}

// MARK: the screens

struct OfflineScreens: View {
    @ObservedObject var model: OfflineModel
    let retry: () -> Void
    let openKith: () -> Void

    var body: some View {
        let background = model.chrome.backgroundColor.map(Chrome.colour) ?? .windowBackgroundColor
        ZStack {
            Color(nsColor: background)
            Group {
                if let offline = model.offline {
                    OfflineScreen(
                        offline: offline, label: model.chrome.label, state: model.state,
                        accent: model.chrome.themeColor.map(Chrome.colour), retry: retry, openKith: openKith)
                } else if model.connecting {
                    ConnectingScreen(label: model.chrome.label, connection: model.state.connection)
                }
            }
            .frame(maxWidth: 420)
            .padding(32)
        }
        // Text that reads on the background.
        .environment(\.colorScheme, Chrome.isDark(background) ? .dark : .light)
    }
}

private struct AppIcon: View {
    var body: some View {
        Image(nsImage: NSApp.applicationIconImage).resizable().frame(width: 72, height: 72)
    }
}

private struct ConnectingScreen: View {
    let label: String
    let connection: Connection

    var body: some View {
        VStack(spacing: 20) {
            AppIcon()
            Text(title).font(.title3).multilineTextAlignment(.center)
            ProgressView().controlSize(.small)
        }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("connecting_screen")
    }

    private var title: String {
        switch connection {
        case .unreachable: "Can't reach \(label)"
        case .notPaired: "This Mac isn't paired with \(label)"
        default: "Connecting to \(label)…"
        }
    }
}

private struct OfflineScreen: View {
    let offline: OfflineView
    let label: String
    let state: WindowState
    let accent: NSColor?
    let retry: () -> Void
    let openKith: () -> Void

    var body: some View {
        VStack(spacing: 14) {
            AppIcon()
            Text(title).font(.title2.weight(.semibold)).multilineTextAlignment(.center)
            Text(text).foregroundStyle(.secondary).multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
            if case .unreachable(let reason) = offline.status {
                Text(reason).font(.caption).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    .textSelection(.enabled)
            }
            HStack(spacing: 12) {
                Button("Try Again", action: retry)
                    .keyboardShortcut(.defaultAction)
                    .tint(accent.map { Color(nsColor: $0) })
                    .disabled(offline.checking)
                if offline.status == .notPaired {
                    Button("Open Kith", action: openKith)
                }
            }
            .padding(.top, 4)
            status.font(.caption).foregroundStyle(.secondary)
        }
        .accessibilityIdentifier("offline_screen")
    }

    private var title: String {
        switch offline.status {
        case .unknown: "Checking \(label)…"
        case .unreachable: "Can't reach \(label)"
        case .notPaired: "This Mac isn't paired with \(label)"
        case .loadFailed: "\(label) didn't load"
        }
    }

    private var text: String {
        switch offline.status {
        case .unknown: "The page didn't load. Checking the server."
        case .unreachable:
            "It may be offline or asleep, or this Mac has no path to it. Kith keeps trying."
        case .notPaired:
            "Whoever runs \(label) may have removed this Mac. Ask them for a new invite link, then add it in Kith."
        case .loadFailed(let detail): "The server answers, but the page failed to load (\(detail))."
        }
    }

    /// Checking, the next reload, or when the server was last seen.
    @ViewBuilder private var status: some View {
        if offline.checking || (offline.retryAtMs == nil && offline.status == .unknown) {
            HStack(spacing: 6) {
                ProgressView().controlSize(.mini)
                Text("Checking…")
            }
        } else if let at = offline.retryAtMs {
            TimelineView(.periodic(from: .now, by: 0.5)) { _ in
                Text("Trying again in \(max(0, (at - Offline.now() + 999) / 1000)) s")
            }
        } else if let seen = state.lastSeenMs {
            TimelineView(.periodic(from: .now, by: 30)) { _ in
                Text("Last seen \(Self.ago(seen))")
            }
        }
    }

    private static func ago(_ ms: Int64) -> String {
        let date = Date(timeIntervalSince1970: Double(ms) / 1000)
        if Date().timeIntervalSince(date) < 60 { return "just now" }
        return RelativeDateTimeFormatter().localizedString(for: date, relativeTo: Date())
    }
}
