// What Kith.app, the agent and app windows say to each other over XPC.
// Compiled into each of them.
//
// The agent (KithAgent, a launchd agent inside Kith.app) owns the tunnel
// and the app list; it serves `AgentProtocol` on its Mach service, and
// launchd starts it on the first connection. Payloads are JSON, as the
// Android app's extension messages are: the interface stays narrow.

import Foundation

/// The agent's side.
@objc protocol AgentProtocol {
    /// What `host`'s window needs: a `WindowConfig`, or an error. Later
    /// changes of the app's page view go to `ClientProtocol.viewChanged`
    /// of the window that called this.
    func windowConfig(host: String, reply: @escaping (Data?, String?) -> Void)
    /// The app list now (`[AppEntry]`); later changes go to
    /// `ClientProtocol.appsChanged` of a client that called this.
    func apps(reply: @escaping (Data) -> Void)
    /// Adds and saves the app behind `link` (a `kith://add` link, ticket
    /// or `.kith` file path): its host, or an error.
    func addApp(link: String, reply: @escaping (String?, String?) -> Void)
    /// Adds and saves the server behind `link` as a backend of the app at
    /// `appHost`, named `name` (if not empty): the backend's host, or an
    /// error.
    func addBackend(appHost: String, link: String, name: String, reply: @escaping (String?, String?) -> Void)
    /// Why a page of `appHost` can't ask the user to add `link` as a
    /// backend (`kith.addBackend`), or nil if it can.
    func backendRequestRefusal(appHost: String, link: String, reply: @escaping (String?) -> Void)
    /// Removes `host` from the list, with its bundle and its data. An
    /// error, or nil.
    func removeApp(host: String, reply: @escaping (String?) -> Void)
}

/// Kith.app's side and app windows', for updates.
@objc protocol ClientProtocol {
    /// `[AppEntry]`, after a change; to Kith.app.
    func appsChanged(_ apps: Data)
    /// The window's app's page view (JSON, see tunnel-ffi's
    /// `page_view.rs`), after a change; to app windows.
    func viewChanged(_ view: String)
}

/// One app on the list, as Kith.app shows it.
struct AppEntry: Codable, Equatable, Identifiable {
    var host: String
    var label: String
    /// Its generated bundle, once there.
    var bundle: String?
    var id: String { host }
}

/// What an app's window needs from the agent.
struct WindowConfig: Codable {
    /// The tunnel's SOCKS5 proxy, on 127.0.0.1; the username is the app's
    /// host.
    var port: UInt16
    var password: String
    /// The tunnel's CA (DER), the only one trusted for `.alt`.
    var ca: Data
    var label: String
    var startUrl: String
    /// The app's page view now (JSON, `window.kith`'s source; "null" if
    /// the tunnel has none).
    var view: String
}

enum AgentXPC {
    /// Keys of the Info.plist of Kith.app and of each generated bundle.
    enum Key {
        /// The agent's launchd label, which is also its Mach service.
        static let label = "KithAgentLabel"
        /// In a generated bundle: the app's host.
        static let host = "KithAppHost"
        /// In a generated bundle: KithWindow.framework's binary.
        static let window = "KithWindow"
    }

    /// What tells one build of the agent binary from another: its size and
    /// modification date. Kith.app registers the agent again when it
    /// changes.
    static func build(of binary: URL) -> String {
        let attributes = try? FileManager.default.attributesOfItem(atPath: binary.path)
        let size = attributes?[.size] as? Int ?? 0
        let date = (attributes?[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0
        return "\(size)-\(date)"
    }

    /// The agent binary in Kith.app (the agent's own, there).
    static var agentBinary: URL? { Bundle.main.url(forAuxiliaryExecutable: "KithAgent") }

    static func interface() -> NSXPCInterface {
        NSXPCInterface(with: AgentProtocol.self)
    }

    static func clientInterface() -> NSXPCInterface {
        NSXPCInterface(with: ClientProtocol.self)
    }

    /// A connection to the agent named in this bundle's Info.plist.
    static func connect(exporting client: ClientProtocol? = nil) -> NSXPCConnection? {
        guard let label = Bundle.main.object(forInfoDictionaryKey: Key.label) as? String else {
            return nil
        }
        let connection = NSXPCConnection(machServiceName: label, options: [])
        connection.remoteObjectInterface = interface()
        if let client {
            connection.exportedInterface = clientInterface()
            connection.exportedObject = client
        }
        connection.resume()
        return connection
    }
}
