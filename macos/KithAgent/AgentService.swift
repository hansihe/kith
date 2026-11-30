// The tunnel's host: one per user, started by launchd on the first XPC
// connection (Kith.app sets it up, see AgentRegistration), and kept running.
// Owns the app list (tunnel-ffi keeps it in its storage) and each app's
// generated bundle.

import Foundation
import Network
import TunnelFFI
import os

let log = Logger(subsystem: "com.bukholm.kith", category: "agent")

final class AgentService: NSObject, NSXPCListenerDelegate, AgentProtocol, AppListListener, PageViewListener,
    StateListener, SignedAppListener, @unchecked Sendable
{
    let tunnel: Tunnel
    let bundles: Bundles
    /// Kith.app windows that asked for the list, to tell about changes.
    private var clients: [NSXPCConnection] = []
    /// App windows, with their app's host, to tell about view changes.
    private var windows: [(connection: NSXPCConnection, host: String)] = []
    /// Every app's page view, by host, as last sent (JSON).
    private var views: [String: String] = [:]
    /// Each server's state, by host, as the tunnel last said.
    private var states: [String: ServerState] = [:]
    private var updates: NSBackgroundActivityScheduler?
    /// The tunnel's plans for what the add sheet asks about, by token.
    private var plans: [String: PlannedAdd] = [:]
    private let queue = DispatchQueue(label: "agent")
    /// The network as last seen (see `pathChanged`); nil before the first.
    private let paths = NWPathMonitor()
    private var network: String?

    init(storage: URL) throws {
        try FileManager.default.createDirectory(at: storage, withIntermediateDirectories: true)
        let master = try MasterSecret.load(storage.appendingPathComponent("master.key"))
        TunnelLog.start()
        tunnel = try Tunnel(master: master, storageDir: storage.appendingPathComponent("tunnel").path)
        bundles = Bundles(kith: Bundle.main)
        super.init()
        tunnel.setAppsListener(listener: self)
        views = Self.split(tunnel.pageViews())
        tunnel.setPageViewListener(listener: self)
        tunnel.setStateListener(listener: self)
        tunnel.setSignedListener(listener: self)
        scheduleUpdates()
        paths.pathUpdateHandler = { [weak self] path in self?.pathChanged(path) }
        paths.start(queue: queue)
        let tunnel = tunnel
        Task.detached {
            await tunnel.restored()
            log.info("apps restored")
        }
        onApps(apps: tunnel.apps())
    }

    /// The network changed (another Wi-Fi, a cable, back from sleep or
    /// airplane mode): the tunnel dials unreachable servers again at once
    /// and its endpoints look for new paths, rather than waiting for their
    /// backoff and silence timeouts, as on the phone. On the queue.
    private func pathChanged(_ path: NWPath) {
        let now =
            "\(path.status) via \(path.availableInterfaces.map(\.name).joined(separator: ",")) "
            + "gateways \(path.gateways.map { "\($0)" }.joined(separator: ","))"
        defer { network = now }
        // The first report is how things are, not a change.
        guard let before = network, before != now else { return }
        log.info("network changed: \(now, privacy: .public)")
        if path.status == .satisfied { tunnel.networkChanged() }
    }

    // MARK: AppListListener

    func onApps(apps: [SavedApp]) {
        queue.async {
            self.bundles.sync(apps)
            self.sendApps(apps)
            self.sendChrome(apps)
        }
    }

    /// Each window its app's chrome, as the list has it now. On the queue.
    private func sendChrome(_ apps: [SavedApp]) {
        for (connection, host) in windows {
            guard let app = apps.first(where: { $0.host == host }),
                let chrome = try? JSONEncoder().encode(Self.chrome(app))
            else { continue }
            (connection.remoteObjectProxy as? ClientProtocol)?.chromeChanged(chrome)
        }
    }

    static func chrome(_ app: SavedApp) -> WindowChrome {
        let display =
            switch app.display {
            case .fullscreen: "fullscreen"
            case .standalone: "standalone"
            case .minimalUi: "minimal-ui"
            case .browser: "browser"
            }
        return WindowChrome(
            label: app.label, display: display, barShown: app.barShown, themeColor: app.manifest?.themeColor,
            backgroundColor: app.manifest?.backgroundColor)
    }

    // MARK: StateListener

    func onState(host: String, state: ServerState) {
        queue.async {
            self.states[host] = state
            let apps = self.tunnel.apps()
            self.sendApps(apps)
            guard let app = apps.first(where: { $0.host == host }),
                let data = try? JSONEncoder().encode(self.windowState(app))
            else { return }
            for (connection, window) in self.windows where window == host {
                (connection.remoteObjectProxy as? ClientProtocol)?.stateChanged(data)
            }
        }
    }

    // MARK: SignedAppListener

    func onSignedApp(host _: String, info _: SignedAppInfo) {
        queue.async { self.sendApps(self.tunnel.apps()) }
    }

    /// The daily check of signed apps for updates, as Android's
    /// WorkManager job: when the system finds it a good time (on power,
    /// not busy), about once a day. Page loads check too, at most hourly.
    private func scheduleUpdates() {
        let scheduler = NSBackgroundActivityScheduler(identifier: "com.bukholm.kith.updates")
        scheduler.repeats = true
        scheduler.interval = 24 * 60 * 60
        scheduler.tolerance = 6 * 60 * 60
        scheduler.qualityOfService = .utility
        let tunnel = tunnel
        scheduler.schedule { done in
            Task.detached {
                let checked = await tunnel.checkAllUpdates()
                log.info("daily update check: \(checked) apps")
                done(.finished)
            }
        }
        updates = scheduler
    }

    /// The list to Kith.app's windows. On the queue.
    private func sendApps(_ apps: [SavedApp]) {
        let entries = entries(apps)
        for client in clients {
            (client.remoteObjectProxy as? ClientProtocol)?.appsChanged(entries)
        }
    }

    /// The list as Kith.app shows it. On the queue.
    private func entries(_ apps: [SavedApp]) -> Data {
        let list = apps.map { app in
            let state = app.signed ? nil : states[app.host] ?? tunnel.state(host: app.host)
            let signed = app.signed ? tunnel.signedApp(host: app.host) : nil
            return AppEntry(
                host: app.host, label: app.label, bundle: bundles.path(for: app.host),
                fingerprint: app.fingerprint, signed: app.signed, update: signed.map(Self.update),
                connection: app.signed ? nil : Self.connection(state?.connection),
                lastSeenMs: [app.lastSeenMs, state?.lastConnectedMs].compactMap { $0 }.max(),
                backends: app.backends.map { BackendEntry(label: $0.label, fingerprint: $0.fingerprint) })
        }
        return (try? JSONEncoder().encode(list)) ?? Data("[]".utf8)
    }

    private static func update(_ info: SignedAppInfo) -> UpdateEntry {
        let found: String? = info.lastCheck.map { check in
            switch check.result {
            case .upToDate: "up to date"
            case .staged(let version): "version \(version) downloaded"
            case .failed(let reason, _):
                switch reason {
                case .unreachable where info.shared: "the computer isn't sharing it now"
                case .unreachable: "no answer from the source"
                case .incomplete: "the source's new release isn't complete yet"
                case .invalid: "the source has files that aren't this app's"
                case .noSource: "no source to check"
                case .secretRefused: "the install secret changed: scan the new code"
                case .other: "something went wrong"
                }
            }
        }
        return UpdateEntry(
            version: info.version, ready: info.stagedVersion, source: info.source.flatMap { URL(string: $0)?.host },
            shared: info.shared, lastOkMs: info.lastOkMs,
            failingFromMs: info.failingFromMs, lastCheckMs: info.lastCheck?.atMs, lastCheck: found)
    }

    /// What `app`'s windows know of its server. A signed app has none: it
    /// is always there. On the queue.
    private func windowState(_ app: SavedApp, _ state: ServerState? = nil) -> WindowState {
        if app.signed { return WindowState(connection: .connected(relayed: false, rttMs: 0), lastSeenMs: nil) }
        let state = state ?? states[app.host] ?? tunnel.state(host: app.host)
        return WindowState(
            connection: Self.connection(state?.connection),
            lastSeenMs: [app.lastSeenMs, state?.lastConnectedMs].compactMap { $0 }.max())
    }

    private static func connection(_ state: ConnectionState?) -> Connection {
        switch state {
        case nil, .idle: .idle
        case .connecting: .connecting
        case .connected(let path, let rtt): .connected(relayed: path == .relay, rttMs: rtt)
        case .unreachable(let since, let error): .unreachable(sinceMs: since, error: error)
        case .notPaired: .notPaired
        }
    }

    // MARK: PageViewListener

    func onPageViews(views _: String) {
        queue.async { self.sendViews() }
    }

    /// The views as they are now to the windows whose app's view changed.
    /// Read here, on the queue, rather than taken from the listener: a
    /// later change may have come meanwhile, and the views sent never go
    /// back to an older one.
    private func sendViews() {
        let next = Self.split(tunnel.pageViews())
        for (connection, host) in windows where next[host] != views[host] {
            (connection.remoteObjectProxy as? ClientProtocol)?.viewChanged(next[host] ?? "null")
        }
        views = next
    }

    /// The views (`page_views`) as JSON per app, by host; keys sorted, so
    /// equal views are equal strings.
    private static func split(_ json: String) -> [String: String] {
        guard let all = try? JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any] else {
            return [:]
        }
        return all.compactMapValues { view in
            (try? JSONSerialization.data(withJSONObject: view, options: [.sortedKeys]))
                .map { String(decoding: $0, as: UTF8.self) }
        }
    }

    // MARK: AgentProtocol

    func windowConfig(host: String, reply: @escaping (Data?, String?) -> Void) {
        guard let app = tunnel.apps().first(where: { $0.host == host }) else {
            return reply(nil, "\(host) isn't on the list")
        }
        let proxy = tunnel.proxyConfig()
        let connection = NSXPCConnection.current()
        // Registered with the view it gets, so it misses no change.
        let view = queue.sync {
            if let connection, !windows.contains(where: { $0.connection === connection }) {
                windows.append((connection, host))
            }
            return views[host] ?? "null"
        }
        let state = queue.sync { windowState(app) }
        let config = WindowConfig(
            port: proxy.port, password: proxy.password, ca: proxy.caDer, startUrl: app.startUrl,
            chrome: Self.chrome(app), view: view, state: state)
        reply(try? JSONEncoder().encode(config), nil)
    }

    func apps(reply: @escaping (Data) -> Void) {
        if let connection = NSXPCConnection.current() {
            queue.sync { if !clients.contains(connection) { clients.append(connection) } }
        }
        let entries = queue.sync { self.entries(tunnel.apps()) }
        reply(entries)
    }

    func inspect(link: String, reply: @escaping (Data?, String?) -> Void) {
        let link = link.trimmingCharacters(in: .whitespacesAndNewlines)
        let file = link.hasPrefix("/")
        let inspected: Inspected
        do {
            switch try tunnel.planAdd(link: link) {
            case .confirm(let plan):
                let token = UUID().uuidString
                queue.sync {
                    // The last few: the sheet asks about one at a time.
                    if plans.count >= 8 { plans.removeAll() }
                    plans[token] = plan
                }
                inspected = .confirm(Self.prompt(plan, token: token))
            case .open(let app):
                inspected = .open(host: app.host)
            case .refused(.serverAppAsFile(let label)):
                inspected = .refused(
                    "This file has \(label), which is on your list as an app its server serves. "
                        + "Kith can't switch an app from its server to a file yet.")
            }
        } catch {
            log.warning("can't add \(file ? "a file" : String(link.prefix(40)), privacy: .public): \(String(describing: error), privacy: .public)")
            return reply(nil, Self.describe(error, file: file))
        }
        log.info("planned \(file ? "a file" : String(link.prefix(40)), privacy: .public): \(String(describing: inspected), privacy: .public)")
        reply(try? JSONEncoder().encode(inspected), nil)
    }

    private static func prompt(_ plan: PlannedAdd, token: String) -> AddPrompt {
        AddPrompt(
            token: token, link: plan.link, fingerprint: plan.info.fingerprint, name: plan.name,
            hasInvite: plan.info.hasInvite, signed: plan.info.signed, probe: plan.probe,
            sourceHost: plan.info.source.flatMap { URL(string: $0)?.host }, shared: plan.info.shared,
            saved: plan.saved != nil,
            newSource: plan.newSource,
            bundle: plan.bundle.map { BundleFacts(version: $0.version, files: $0.files, installed: $0.installed) })
    }

    func probe(link: String, reply: @escaping (Data) -> Void) {
        let tunnel = tunnel
        Task.detached {
            let answer: ProbeAnswer
            do {
                switch try await tunnel.probe(link: link) {
                case .reachable: answer = .reachable
                case .notPaired: answer = .notPaired
                case .unreachable(let reason): answer = .unreachable(reason: reason)
                }
            } catch {
                answer = .unreachable(reason: Self.describe(error, file: false))
            }
            log.info("probed: \(String(describing: answer), privacy: .public)")
            reply((try? JSONEncoder().encode(answer)) ?? Data())
        }
    }

    func add(token: String, name: String, reply: @escaping (String?, String?) -> Void) {
        guard let plan = queue.sync(execute: { plans[token] }) else {
            return reply(nil, "Something went wrong: Kith forgot what it asked about. Open the link again.")
        }
        let tunnel = tunnel
        Task.detached {
            do {
                let outcome = try await tunnel.addPlanned(plan: plan, name: name)
                // Kept until it worked: a failed one can be tried again.
                self.queue.sync { _ = self.plans.removeValue(forKey: token) }
                log.info("added \(outcome.app.host, privacy: .public) new=\(outcome.added) staged=\(outcome.staged)")
                reply(outcome.app.host, nil)
            } catch {
                log.error("adding failed: \(String(describing: error), privacy: .public)")
                reply(nil, Self.describe(error, file: plan.bundle != nil))
            }
        }
    }

    func retryUnreachable() {
        let tunnel = tunnel
        let hosts = queue.sync {
            states.compactMap { host, state in
                if case .unreachable = state.connection { host } else { nil }
            }
        }
        for host in hosts {
            Task.detached { _ = try? await tunnel.retry(host: host) }
        }
    }

    /// An error, for the user (as the Android app says it).
    static func describe(_ error: Error, file: Bool) -> String {
        guard let error = error as? TunnelError else {
            return "Something went wrong: \(error.localizedDescription)"
        }
        switch error {
        case .InvalidLink:
            return "That isn't a Kith link or ticket."
        case .PairingRefused(let reason):
            switch reason {
            case .unknownInvite: return "The server doesn't know this invite. It may have been revoked or mistyped."
            case .expired: return "This invite has expired. Ask for a new one."
            case .usedUp: return "This invite has been used already. Ask for a new one."
            case .denied: return "The server refused this Mac."
            }
        // A signed app's source (the tunnel says "fetching <url>: …").
        case .Unreachable(let detail):
            return detail.hasPrefix("fetching ")
                ? "Couldn't download the app. Check the connection, or try again later."
                : "Couldn't reach the server. It may be offline; try again later."
        case .InvalidApp:
            return file
                ? "This file isn't a Kith app, or it is damaged."
                : "The app's source doesn't have the app this link names: a signature or a file doesn't match."
        case .NoSource:
            return "This app was installed from a file, and its files aren't on this Mac. Open its .kith file to "
                + "install it again."
        case .OlderVersion:
            return "That source has an older version of this app than this Mac, so the app keeps getting updates "
                + "from where it does now."
        case .Other(let detail):
            return "Something went wrong: \(detail)"
        }
    }

    func addBackend(appHost: String, link: String, name: String, reply: @escaping (String?, String?) -> Void) {
        let tunnel = tunnel
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        Task.detached {
            do {
                let backend = try await tunnel.addAppBackend(
                    appHost: appHost, link: link, name: name.isEmpty ? nil : name)
                log.info("added backend \(backend.host, privacy: .public)")
                // The view with it (saved, named) before the answer, over the
                // same connection: the page finds it on kith.backends.
                self.queue.async {
                    self.sendViews()
                    reply(backend.host, nil)
                }
            } catch {
                log.error("adding a backend failed: \(String(describing: error), privacy: .public)")
                reply(nil, String(describing: error))
            }
        }
    }

    func retry(host: String, reply: @escaping (Data) -> Void) {
        let tunnel = tunnel
        Task.detached {
            guard let app = tunnel.apps().first(where: { $0.host == host }) else {
                let gone = WindowState(connection: .unreachable(sinceMs: 0, error: "not on the list"), lastSeenMs: nil)
                return reply((try? JSONEncoder().encode(gone)) ?? Data())
            }
            var state: ServerState?
            var failure: String?
            if !app.signed {
                do { state = try await tunnel.retry(host: host) } catch { failure = String(describing: error) }
            }
            let answer = self.queue.sync {
                var answer = self.windowState(app, state)
                if let failure { answer.connection = .unreachable(sinceMs: 0, error: failure) }
                return answer
            }
            reply((try? JSONEncoder().encode(answer)) ?? Data())
        }
    }

    func backendRequestRefusal(appHost: String, link: String, reply: @escaping (String?) -> Void) {
        reply(tunnel.backendRequestRefusal(appHost: appHost, link: link))
    }

    func checkUpdates(host: String, reply: @escaping (String?) -> Void) {
        let tunnel = tunnel
        Task.detached {
            if host.isEmpty {
                _ = await tunnel.checkAllUpdates()
                return reply(nil)
            }
            do {
                _ = try await tunnel.checkUpdate(host: host)
                reply(nil)
            } catch {
                // Kept as its last check too, which the list shows.
                reply(Self.describe(error, file: false))
            }
        }
    }

    func setShowBar(host: String, show: Bool, reply: @escaping (String?) -> Void) {
        do {
            _ = try tunnel.setShowBar(host: host, show: show)
            reply(nil)
        } catch {
            reply(String(describing: error))
        }
    }

    func removeApp(host: String, reply: @escaping (String?) -> Void) {
        do {
            _ = try tunnel.removeApp(host: host)
            reply(nil)
        } catch {
            reply(String(describing: error))
        }
    }

    // MARK: NSXPCListenerDelegate

    func listener(_ listener: NSXPCListener, shouldAcceptNewConnection connection: NSXPCConnection) -> Bool {
        connection.exportedInterface = AgentXPC.interface()
        connection.exportedObject = self
        connection.remoteObjectInterface = AgentXPC.clientInterface()
        connection.invalidationHandler = { [weak self, weak connection] in
            guard let self, let connection else { return }
            self.queue.async {
                self.clients.removeAll { $0 === connection }
                self.windows.removeAll { $0.connection === connection }
            }
        }
        connection.resume()
        return true
    }
}
