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
    /// What adding `link` (a `kith://add` link, ticket or `.kith` file
    /// path) would do, as the tunnel plans it: an `Inspected`, or an error
    /// to show.
    func inspect(link: String, reply: @escaping (Data?, String?) -> Void)
    /// Whether the server behind `link` answers and knows this Mac: a
    /// `ProbeAnswer`.
    func probe(link: String, reply: @escaping (Data) -> Void)
    /// Does what the plan behind `token` (an `AddPrompt`'s, from
    /// `inspect`) says, with `name` from the name field: the app's host,
    /// or an error to show.
    func add(token: String, name: String, reply: @escaping (String?, String?) -> Void)
    /// Dials the apps whose servers didn't answer last time now, rather
    /// than at the next background attempt: the list shows their state.
    func retryUnreachable()
    /// Dials `host`'s server now (an app window's offline screen) and
    /// answers its `WindowState` once the attempt is over (at most 15 s).
    func retry(host: String, reply: @escaping (Data) -> Void)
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
    /// Checks the signed app at `host` for updates, or every signed app
    /// with a source if `host` is empty. An error to show, or nil; the
    /// result shows in the list (`AppEntry.update`).
    func checkUpdates(host: String, reply: @escaping (String?) -> Void)
    /// The user's "Show Navigation Bar" for `host`'s windows. An error, or
    /// nil; the windows hear of it as a `chromeChanged`.
    func setShowBar(host: String, show: Bool, reply: @escaping (String?) -> Void)
}

/// Kith.app's side and app windows', for updates.
@objc protocol ClientProtocol {
    /// `[AppEntry]`, after a change; to Kith.app.
    func appsChanged(_ apps: Data)
    /// The window's app's page view (JSON, see tunnel-ffi's
    /// `page_view.rs`), after a change; to app windows.
    func viewChanged(_ view: String)
    /// The window's app's `WindowChrome`, after the app list changed; to
    /// app windows.
    func chromeChanged(_ chrome: Data)
    /// The window's app's server's `WindowState`, after a change; to app
    /// windows.
    func stateChanged(_ state: Data)
}

/// One app on the list, as Kith.app shows it.
struct AppEntry: Codable, Equatable, Identifiable {
    /// The app's origin and its key on the list; never shown.
    var host: String
    var label: String
    /// Its generated bundle, once there.
    var bundle: String?
    /// To compare with what the server (or the publisher) shows.
    var fingerprint: String
    /// A signed app: files this Mac keeps, checked against the
    /// publisher's key, rather than a server.
    var signed: Bool
    /// A signed app's updates; nil for others.
    var update: UpdateEntry?
    /// The server's connection now (not for signed apps).
    var connection: Connection?
    /// When a connection to the server last worked (ms since the epoch).
    var lastSeenMs: Int64?
    var backends: [BackendEntry]
    var id: String { host }
}

/// A signed app's version and updates, as the tunnel says.
struct UpdateEntry: Codable, Equatable {
    /// The version served now.
    var version: UInt64
    /// A newer version, ready for the next page load.
    var ready: UInt64?
    /// Where updates come from (a host); nil for an app from a file, and
    /// for one shared from a computer (`shared`).
    var source: String?
    /// Updates come from the computer sharing the app (`kith share`),
    /// when it is on: no answer is normal there.
    var shared: Bool
    /// When a check last worked, or the app was installed (ms since the
    /// epoch): for a shared app, when the computer last answered.
    var lastOkMs: Int64?
    /// From when updates count as failing (ms since the epoch).
    var failingFromMs: Int64?
    /// The last check: when (ms since the epoch), and what it found, in
    /// words ("up to date", "version 3 downloaded", why it failed).
    var lastCheckMs: Int64?
    var lastCheck: String?

    /// Whether there is somewhere to check for updates.
    var checks: Bool { source != nil || shared }
}

struct BackendEntry: Codable, Equatable {
    var label: String
    var fingerprint: String
}

/// An app's connection to its server, as the tunnel last said.
enum Connection: Codable, Equatable {
    /// Not used lately, nothing failing.
    case idle
    case connecting
    case connected(relayed: Bool, rttMs: UInt32)
    /// Didn't answer; the tunnel keeps trying. `error` is small print.
    case unreachable(sinceMs: Int64, error: String)
    /// Answered, and doesn't know this Mac: needs a new invite.
    case notPaired
}

/// What to ask the user about adding a link or file: the tunnel's plan
/// (which the agent keeps, as `token`), as the add sheet shows it.
struct AddPrompt: Codable, Equatable {
    var token: String
    /// The link, or the `.kith` file's path, as given.
    var link: String
    var fingerprint: String
    /// What the name field starts with.
    var name: String
    /// Adding pairs with the server first.
    var hasInvite: Bool
    /// A signed app: no server to ask.
    var signed: Bool
    /// Ask the server whether it knows this Mac while asking the user.
    var probe: Bool
    /// Where a signed app's files come from (a host).
    var sourceHost: String?
    /// A signed app shared from a computer (`kith share`): its files come
    /// from there.
    var shared: Bool
    /// The app is on the list already.
    var saved: Bool
    /// The saved signed app is to get its updates from `sourceHost` from
    /// now on.
    var newSource: Bool
    /// From a `.kith` file: its version and number of files, and the
    /// version this Mac has, if any.
    var bundle: BundleFacts?
}

struct BundleFacts: Codable, Equatable {
    var version: UInt64
    var files: UInt32
    var installed: UInt64?
}

/// `AgentProtocol.inspect`'s answer.
enum Inspected: Codable {
    /// Ask the user.
    case confirm(AddPrompt)
    /// On the list already, and nothing to add: open it.
    case open(host: String)
    /// Can't be added; why.
    case refused(String)
}

enum ProbeAnswer: Codable, Equatable {
    case reachable
    case notPaired
    case unreachable(reason: String)
}

/// What an app's window needs from the agent.
struct WindowConfig: Codable {
    /// The tunnel's SOCKS5 proxy, on 127.0.0.1; the username is the app's
    /// host.
    var port: UInt16
    var password: String
    /// The tunnel's CA (DER), the only one trusted for `.alt`.
    var ca: Data
    var startUrl: String
    var chrome: WindowChrome
    /// The app's page view now (JSON, `window.kith`'s source; "null" if
    /// the tunnel has none).
    var view: String
    /// The server's state now; later changes come as `stateChanged`.
    var state: WindowState
}

/// An app's server, as its window's offline screen needs it.
struct WindowState: Codable, Equatable {
    var connection: Connection
    var lastSeenMs: Int64?
}

/// What an app's window shows around its pages, from the app list (the
/// manifest and the user's choices), as on Android: the tunnel decides,
/// the window draws.
struct WindowChrome: Codable, Equatable {
    var label: String
    /// The manifest's effective display mode: `fullscreen`, `standalone`,
    /// `minimal-ui` or `browser`.
    var display: String
    /// The navigation bar (back, forward, reload): the user's choice, else
    /// the display mode's.
    var barShown: Bool
    /// The manifest's colours (`0xffrrggbb`); a page's `theme-color` meta
    /// tag wins over `themeColor`.
    var themeColor: UInt32?
    var backgroundColor: UInt32?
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
