// The tunnel's host: one per user, started by launchd on the first XPC
// connection (Kith.app sets it up, see AgentRegistration), and kept running.
// Owns the app list (tunnel-ffi keeps it in its storage) and each app's
// generated bundle.

import Foundation
import TunnelFFI
import os

let log = Logger(subsystem: "com.bukholm.kith", category: "agent")

final class AgentService: NSObject, NSXPCListenerDelegate, AgentProtocol, AppListListener, @unchecked Sendable {
    let tunnel: Tunnel
    let bundles: Bundles
    /// Kith.app windows that asked for the list, to tell about changes.
    private var clients: [NSXPCConnection] = []
    private let queue = DispatchQueue(label: "agent")

    init(storage: URL) throws {
        try FileManager.default.createDirectory(at: storage, withIntermediateDirectories: true)
        let master = try MasterSecret.load(storage.appendingPathComponent("master.key"))
        tunnel = try Tunnel(master: master, storageDir: storage.appendingPathComponent("tunnel").path)
        bundles = Bundles(kith: Bundle.main)
        super.init()
        tunnel.setAppsListener(listener: self)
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
            let entries = self.entries(apps)
            for client in self.clients {
                (client.remoteObjectProxy as? ClientProtocol)?.appsChanged(entries)
            }
        }
    }

    private func entries(_ apps: [SavedApp]) -> Data {
        let list = apps.map { AppEntry(host: $0.host, label: $0.label, bundle: bundles.path(for: $0.host)) }
        return (try? JSONEncoder().encode(list)) ?? Data("[]".utf8)
    }

    // MARK: AgentProtocol

    func windowConfig(host: String, reply: @escaping (Data?, String?) -> Void) {
        guard let app = tunnel.apps().first(where: { $0.host == host }) else {
            return reply(nil, "\(host) isn't on the list")
        }
        let proxy = tunnel.proxyConfig()
        let config = WindowConfig(
            port: proxy.port, password: proxy.password, ca: proxy.caDer, label: app.label,
            startUrl: app.startUrl)
        reply(try? JSONEncoder().encode(config), nil)
    }

    func apps(reply: @escaping (Data) -> Void) {
        if let connection = NSXPCConnection.current() {
            queue.sync { if !clients.contains(connection) { clients.append(connection) } }
        }
        let entries = queue.sync { self.entries(tunnel.apps()) }
        reply(entries)
    }

    func addApp(link: String, reply: @escaping (String?, String?) -> Void) {
        let tunnel = tunnel
        Task.detached {
            do {
                let added =
                    link.hasPrefix("/")
                    ? try await tunnel.addAppBundle(path: link, name: nil)
                    : try await tunnel.addApp(link: link, name: nil)
                log.info("added \(added.app.host, privacy: .public)")
                reply(added.app.host, nil)
            } catch {
                log.error("adding failed: \(String(describing: error), privacy: .public)")
                reply(nil, String(describing: error))
            }
        }
    }

    func addBackend(appHost: String, link: String, reply: @escaping (String?, String?) -> Void) {
        let tunnel = tunnel
        Task.detached {
            do {
                let backend = try await tunnel.addAppBackend(appHost: appHost, link: link, name: nil)
                log.info("added backend \(backend.host, privacy: .public)")
                reply(backend.host, nil)
            } catch {
                log.error("adding a backend failed: \(String(describing: error), privacy: .public)")
                reply(nil, String(describing: error))
            }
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
            self.queue.async { self.clients.removeAll { $0 === connection } }
        }
        connection.resume()
        return true
    }
}
