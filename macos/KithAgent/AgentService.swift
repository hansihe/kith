// The tunnel's host: one per user, started by launchd on the first XPC
// connection (Kith.app sets it up, see AgentRegistration), and kept running.
// Owns the app list (tunnel-ffi keeps it in its storage) and each app's
// generated bundle.

import Foundation
import TunnelFFI
import os

let log = Logger(subsystem: "com.bukholm.kith", category: "agent")

final class AgentService: NSObject, NSXPCListenerDelegate, AgentProtocol, AppListListener, PageViewListener,
    StateListener, @unchecked Sendable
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
    private let queue = DispatchQueue(label: "agent")

    init(storage: URL) throws {
        try FileManager.default.createDirectory(at: storage, withIntermediateDirectories: true)
        let master = try MasterSecret.load(storage.appendingPathComponent("master.key"))
        tunnel = try Tunnel(master: master, storageDir: storage.appendingPathComponent("tunnel").path)
        bundles = Bundles(kith: Bundle.main)
        super.init()
        tunnel.setAppsListener(listener: self)
        views = Self.split(tunnel.pageViews())
        tunnel.setPageViewListener(listener: self)
        tunnel.setStateListener(listener: self)
        let tunnel = tunnel
        Task.detached {
            await tunnel.restored()
            log.info("apps restored")
        }
        onApps(apps: tunnel.apps())
    }

    // MARK: AppListListener

    func onApps(apps: [SavedApp]) {
        queue.async {
            self.bundles.sync(apps)
            self.sendApps(apps)
        }
    }

    // MARK: StateListener

    func onState(host: String, state: ServerState) {
        queue.async {
            self.states[host] = state
            self.sendApps(self.tunnel.apps())
        }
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
                fingerprint: app.fingerprint, signed: app.signed, version: signed?.version,
                source: signed?.source.flatMap { URL(string: $0)?.host },
                connection: app.signed ? nil : Self.connection(state?.connection),
                lastSeenMs: [app.lastSeenMs, state?.lastConnectedMs].compactMap { $0 }.max(),
                backends: app.backends.map { BackendEntry(label: $0.label, fingerprint: $0.fingerprint) })
        }
        return (try? JSONEncoder().encode(list)) ?? Data("[]".utf8)
    }

    private static func connection(_ state: ConnectionState?) -> Connection {
        switch state {
        case nil, .idle: .idle
        case .connecting: .connecting
        case .connected(let path, let rtt): .connected(relayed: path == .relay, rttMs: rtt)
        case .unreachable(let since, _): .unreachable(sinceMs: since)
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
        let config = WindowConfig(
            port: proxy.port, password: proxy.password, ca: proxy.caDer, label: app.label,
            startUrl: app.startUrl, view: view)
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
        do {
            let inspected = link.hasPrefix("/") ? try inspectBundle(link) : try inspectLink(link)
            log.info("inspected \(link.prefix(40), privacy: .public): \(String(describing: inspected), privacy: .public)")
            reply(try JSONEncoder().encode(inspected), nil)
        } catch {
            log.warning("can't add \(link.prefix(40), privacy: .public): \(String(describing: error), privacy: .public)")
            reply(nil, Self.describe(error, file: link.hasPrefix("/")))
        }
    }

    /// A link: confirm it, or open the app if it's on the list and the
    /// link adds nothing (no invite, no other source).
    private func inspectLink(_ link: String) throws -> Inspected {
        let info = try TunnelFFI.inspectLink(link: link)
        let saved = tunnel.apps().first { $0.host == info.host }
        var plan = AddPlan(
            link: link, host: info.host, fingerprint: info.fingerprint, defaultName: info.defaultName,
            hasInvite: info.hasInvite, signed: info.signed, sourceHost: info.source.flatMap { URL(string: $0)?.host },
            savedLabel: saved?.label, newSource: false)
        if let saved {
            // A signed app's link with another source than the app has:
            // the way out when a source stops working.
            if saved.signed, let source = info.source, source != signedSource(saved) {
                plan.newSource = true
                return .confirm(plan)
            }
            if !info.hasInvite { return .open(host: saved.host) }
        }
        return .confirm(plan)
    }

    private func signedSource(_ app: SavedApp) -> String? {
        tunnel.signedApp(host: app.host)?.source ?? (try? TunnelFFI.inspectLink(link: app.link))?.source
    }

    /// A `.kith` file: confirm it, or open the app if this Mac has this
    /// version already.
    private func inspectBundle(_ path: String) throws -> Inspected {
        let bundle = try TunnelFFI.inspectBundle(path: path)
        let info = bundle.app
        let saved = tunnel.apps().first { $0.host == info.host }
        if let saved, !saved.signed {
            return .refused(
                "This file has \(saved.label), which is on your list as an app its server serves. "
                    + "Kith can't switch an app from its server to a file yet.")
        }
        let installed = saved.flatMap { tunnel.signedApp(host: $0.host)?.version }
        if let saved, let installed, bundle.version <= installed { return .open(host: saved.host) }
        return .confirm(
            AddPlan(
                link: path, host: info.host, fingerprint: info.fingerprint, defaultName: info.defaultName,
                hasInvite: false, signed: true, sourceHost: nil, savedLabel: saved?.label, newSource: false,
                bundle: BundleFacts(version: bundle.version, files: bundle.files, installed: installed)))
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

    func add(plan data: Data, name: String, reply: @escaping (String?, String?) -> Void) {
        guard let plan = try? JSONDecoder().decode(AddPlan.self, from: data) else {
            return reply(nil, "Something went wrong: an unreadable request")
        }
        // Named only if the user typed a name of their own: otherwise the
        // manifest's name shows once known.
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let typed = name.isEmpty || name == plan.defaultName ? nil : name
        let tunnel = tunnel
        Task.detached {
            do {
                if plan.newSource {
                    _ = try await tunnel.updateFrom(host: plan.host, link: plan.link)
                } else if plan.bundle != nil {
                    _ = try await tunnel.addAppBundle(path: plan.link, name: typed)
                } else {
                    _ = try await tunnel.addApp(link: plan.link, name: typed)
                }
                log.info("added \(plan.host, privacy: .public)")
                reply(plan.host, nil)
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

    func backendRequestRefusal(appHost: String, link: String, reply: @escaping (String?) -> Void) {
        reply(tunnel.backendRequestRefusal(appHost: appHost, link: link))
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
