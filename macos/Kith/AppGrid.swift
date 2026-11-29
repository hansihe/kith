import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// Kith.app's window: the apps as a grid of icons, as the Finder shows
/// files: a click selects, a double click (or Return, Cmd-O, Cmd-Down)
/// opens, the arrow keys move the selection, Cmd-I shows its info and
/// Cmd-Delete removes it. Hosts are never shown: an app is its name, icon
/// and fingerprint.
struct AppListView: View {
    @ObservedObject var list: AppList
    @FocusState private var focused: Bool
    /// The grid's width, for how many tiles a row has (the arrow keys).
    @State private var width: CGFloat = 0

    private static let tile = CGSize(width: 112, height: 124)
    private static let spacing: CGFloat = 8
    private static let padding: CGFloat = 20

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if let problem = list.problem {
                    Label(problem, systemImage: "exclamationmark.triangle.fill")
                        .foregroundStyle(.red)
                        .textSelection(.enabled)
                }
                if let apps = list.apps {
                    // Ticks for the "last seen" times.
                    TimelineView(.periodic(from: .now, by: 30)) { timeline in
                        LazyVGrid(
                            columns: [GridItem(.adaptive(minimum: Self.tile.width, maximum: Self.tile.width), spacing: Self.spacing)],
                            alignment: .leading, spacing: 12
                        ) {
                            ForEach(apps) { app in
                                AppTile(
                                    app: app, now: timeline.date, selected: list.selected == app.host,
                                    select: { list.selected = app.host; focused = true },
                                    open: { list.open(app) }, info: { list.info = app.host },
                                    showInFinder: { list.showInFinder(app) }, remove: { list.removing = app })
                            }
                            AddTile(action: list.startPaste)
                        }
                    }
                    if apps.isEmpty { EmptyHint() }
                } else {
                    ProgressView().frame(maxWidth: .infinity)
                }
            }
            .padding(Self.padding)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(GeometryReader { geometry in
                Color.clear.onAppear { width = geometry.size.width }.onChange(of: geometry.size.width) { width = $1 }
            })
        }
        // A click on no app clears the selection.
        .background(Color.clear.contentShape(Rectangle()).onTapGesture { list.selected = nil })
        .focusable()
        .focusEffectDisabled()
        .focused($focused)
        .onAppear { focused = true }
        .onKeyPress(keys: [.leftArrow, .rightArrow, .upArrow, .downArrow]) { press in
            move(press.key, open: press.key == .downArrow && press.modifiers.contains(.command))
        }
        .onKeyPress(.return) {
            list.selectedApp.map(list.open)
            return list.selectedApp == nil ? .ignored : .handled
        }
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button(action: list.startPaste) { Label("Add App", systemImage: "plus") }
                    .help("Add an app from its link or .kith file")
            }
        }
        .sheet(isPresented: Binding(get: { list.step != nil }, set: { if !$0 { list.dismiss() } })) {
            AddSheet(list: list)
        }
        .sheet(item: Binding(get: { list.info.flatMap { host in list.apps?.first { $0.host == host } } }, set: { list.info = $0?.host })) {
            app in
            AppInfoView(app: app, list: list, remove: { list.info = nil; list.removing = app })
        }
        .alert(
            "Remove \(list.removing?.label ?? "")?",
            isPresented: Binding(get: { list.removing != nil }, set: { if !$0 { list.removing = nil } }),
            presenting: list.removing
        ) { app in
            Button("Remove", role: .destructive) { list.remove(app) }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Its data on this Mac (storage, cookies, cache) is deleted.")
        }
        .onDrop(of: [.fileURL, .url, .plainText], isTargeted: nil, perform: drop)
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            list.refresh()
        }
    }

    /// The arrow keys: the selection moves through the grid (the first app
    /// if none is selected); Cmd-Down opens it.
    private func move(_ key: KeyEquivalent, open: Bool) -> KeyPress.Result {
        guard let apps = list.apps, !apps.isEmpty else { return .ignored }
        if open {
            list.selectedApp.map(list.open)
            return .handled
        }
        let columns = max(1, Int((width - 2 * Self.padding + Self.spacing) / (Self.tile.width + Self.spacing)))
        guard let current = apps.firstIndex(where: { $0.host == list.selected }) else {
            list.selected = apps[0].host
            return .handled
        }
        let next =
            switch key {
            case .leftArrow: current - 1
            case .rightArrow: current + 1
            case .upArrow: current - columns
            default: current + columns
            }
        if apps.indices.contains(next) { list.selected = apps[next].host }
        return .handled
    }

    /// `.kith` files from the Finder, `kith://` links from a browser.
    private func drop(_ providers: [NSItemProvider]) -> Bool {
        for provider in providers {
            if provider.canLoadObject(ofClass: URL.self) {
                _ = provider.loadObject(ofClass: URL.self) { url, _ in
                    guard let url else { return }
                    Task { @MainActor in list.handle(url.isFileURL ? url.path : url.absoluteString) }
                }
            } else if provider.canLoadObject(ofClass: String.self) {
                _ = provider.loadObject(ofClass: String.self) { text, _ in
                    guard let text else { return }
                    Task { @MainActor in list.handle(text) }
                }
            }
        }
        return !providers.isEmpty
    }
}

private struct EmptyHint: View {
    var body: some View {
        Text(
            "To add an app, open its link (whoever runs the app can make one for you: kith serve invite), "
                + "or click + and paste it. An app's .kith file adds it too: open it, or drop it here."
        )
        .foregroundStyle(.secondary)
        .frame(maxWidth: 420, alignment: .leading)
    }
}

/// An app: its icon, name and, when there's something to say, its
/// connection. Selected as in the Finder: a grey plate behind the icon,
/// the name on the accent colour (grey while the window isn't key).
private struct AppTile: View {
    let app: AppEntry
    let now: Date
    let selected: Bool
    let select: () -> Void
    let open: () -> Void
    let info: () -> Void
    let showInFinder: () -> Void
    let remove: () -> Void
    @Environment(\.controlActiveState) private var active

    var body: some View {
        VStack(spacing: 4) {
            AppIconView(app: app, size: 64)
                .overlay(alignment: .bottomTrailing) {
                    if let colour = app.problemColour {
                        Circle().fill(colour).frame(width: 14, height: 14)
                            .overlay(Circle().stroke(Color(nsColor: .windowBackgroundColor), lineWidth: 2))
                            .offset(x: 2, y: 2)
                    }
                }
                .padding(4)
                .background(RoundedRectangle(cornerRadius: 8).fill(selected ? Color.primary.opacity(0.1) : .clear))
            Text(app.label)
                .font(.callout)
                .lineLimit(2)
                .multilineTextAlignment(.center)
                .foregroundStyle(selected && active == .key ? Color.white : Color.primary)
                .padding(.horizontal, 5)
                .padding(.vertical, 1)
                .background(
                    RoundedRectangle(cornerRadius: 4)
                        .fill(selected ? (active == .key ? Color.accentColor : Color.primary.opacity(0.15)) : .clear))
            Text(app.listText(now: now) ?? " ")
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .frame(width: 112, height: 124, alignment: .top)
        .contentShape(Rectangle())
        // Selects at once; the second click of a double click opens.
        .gesture(TapGesture(count: 2).onEnded(open))
        .simultaneousGesture(TapGesture().onEnded(select))
        .help(app.label)
        .contextMenu {
            Button("Open", action: open).disabled(app.bundle == nil)
            Button("Get Info", action: info)
            Button("Show in Finder", action: showInFinder).disabled(app.bundle == nil)
            Divider()
            Button("Remove…", role: .destructive, action: remove)
        }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(selected ? [.isButton, .isSelected] : .isButton)
        .accessibilityAction(.default, open)
        .accessibilityAction(named: "Get Info", info)
    }
}

/// The tile at the end of the grid: adds an app.
private struct AddTile: View {
    let action: () -> Void
    @State private var hovering = false

    var body: some View {
        Button(action: action) {
            VStack(spacing: 4) {
                RoundedRectangle(cornerRadius: 14)
                    .strokeBorder(style: StrokeStyle(lineWidth: 1.5, dash: [5, 4]))
                    .foregroundStyle(.secondary)
                    .overlay(Image(systemName: "plus").font(.system(size: 24, weight: .light)).foregroundStyle(.secondary))
                    // An app icon's art fills about 52 of its 64 points;
                    // with its plate's padding, 72 in all.
                    .frame(width: 52, height: 52)
                    .padding(10)
                Text("Add App").font(.callout).foregroundStyle(.secondary).padding(.vertical, 1)
            }
            .frame(width: 112, height: 124, alignment: .top)
            .background(RoundedRectangle(cornerRadius: 10).fill(hovering ? Color.primary.opacity(0.07) : .clear))
            .contentShape(RoundedRectangle(cornerRadius: 10))
        }
        .buttonStyle(.plain)
        .onHover { hovering = $0 }
        .help("Add an app from its link or .kith file")
    }
}

/// The app's icon, as its bundle has it (the Dock shows the same); a
/// placeholder until the bundle is there.
struct AppIconView: View {
    let app: AppEntry
    let size: CGFloat

    var body: some View {
        if let bundle = app.bundle {
            Image(nsImage: NSWorkspace.shared.icon(forFile: bundle))
                .resizable()
                .interpolation(.high)
                .frame(width: size, height: size)
        } else {
            RoundedRectangle(cornerRadius: size * 0.22)
                .fill(.quaternary)
                .padding(size * 0.1)
                .overlay(Text(app.label.prefix(1).uppercased()).font(.system(size: size * 0.35)).foregroundStyle(.secondary))
                .frame(width: size, height: size)
        }
    }
}

extension AppEntry {
    /// The tile's status line, or nil for nothing to say: connected (and
    /// how), offline, not paired, or for an idle app last seen over an
    /// hour ago, when that was (as on Android).
    func listText(now: Date) -> String? {
        if let update {
            if update.ready != nil { return "Update ready" }
            if let from = update.failingFromMs, now.timeIntervalSince1970 * 1000 >= Double(from) {
                return "Updates failing"
            }
            return nil
        }
        switch connection {
        case .connected(let relayed, _): return relayed ? "Connected · relayed" : "Connected"
        case .unreachable: return "Offline" + (lastSeenMs.map { " · seen \(ago($0, now: now))" } ?? "")
        case .notPaired: return "Not paired"
        case .connecting, .idle, nil:
            guard let seen = lastSeenMs, now.timeIntervalSince1970 * 1000 - Double(seen) >= 3_600_000 else { return nil }
            return "Seen \(ago(seen, now: now))"
        }
    }

    /// In a word or two: "Direct · 12 ms", "Offline", "Not connected", …
    var stateText: String {
        switch connection {
        case .connected(let relayed, let rtt): "\(relayed ? "Relayed" : "Direct") · \(rtt) ms"
        case .connecting: "Connecting…"
        case .unreachable: "Offline"
        case .notPaired: "Not paired"
        case .idle, nil: "Not connected"
        }
    }

    /// "Now" while connected, "5 min ago", or "Not yet" if never.
    func lastSeenText(now: Date) -> String {
        if case .connected = connection { return "Now" }
        guard let seen = lastSeenMs else { return "Not yet" }
        let text = ago(seen, now: now)
        return text.prefix(1).uppercased() + text.dropFirst()
    }

    /// The icon's dot: amber while the tunnel keeps trying, red when the
    /// server doesn't know this Mac.
    var problemColour: Color? {
        switch connection {
        case .unreachable: .orange
        case .notPaired: .red
        default: nil
        }
    }
}

/// "just now", "5 min ago", "3 h ago", "yesterday", "4 days ago", "on 2 Nov 2026".
func ago(_ ms: Int64, now: Date) -> String {
    let minutes = max(0, Int64(now.timeIntervalSince1970 * 1000) - ms) / 60_000
    switch minutes {
    case ..<1: return "just now"
    case ..<60: return "\(minutes) min ago"
    case ..<(24 * 60): return "\(minutes / 60) h ago"
    case ..<(48 * 60): return "yesterday"
    case ..<(7 * 24 * 60): return "\(minutes / (24 * 60)) days ago"
    default:
        return "on " + Date(timeIntervalSince1970: Double(ms) / 1000).formatted(date: .abbreviated, time: .omitted)
    }
}
