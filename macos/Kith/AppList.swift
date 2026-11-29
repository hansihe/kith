import AppKit
import SwiftUI
import UniformTypeIdentifiers
import os

let log = Logger(subsystem: "com.bukholm.kith", category: "app")

/// The agent's app list, kept current over XPC, and the add flow: a link
/// or `.kith` file is inspected by the agent, confirmed in the add sheet,
/// then added (and the app opened).
@MainActor
final class AppList: NSObject, ObservableObject, ClientProtocol {
    /// Nil until the agent has answered.
    @Published var apps: [AppEntry]?
    @Published var problem: String?
    /// The add sheet's step; nil when it's closed.
    @Published var step: AddStep?
    /// The selected app's host (or `AppList.addTile`), as in the Finder:
    /// a click selects, a double click opens.
    @Published var selected: String?
    /// The add tile's `selected`: no host is "+".
    static let addTile = "+"
    /// The app whose Get Info sheet is up.
    @Published var info: String?
    /// The app the remove alert asks about.
    @Published var removing: AppEntry?
    /// Signed apps being checked for updates ("" for all of them), and the
    /// last check's error per app, for Get Info.
    @Published var checking: Set<String> = []
    @Published var checkErrors: [String: String] = [:]
    private var connection: NSXPCConnection?
    /// Links and files that came while the sheet was busy with another.
    private var waiting: [String] = []
    /// An app just added: opened once its bundle is there.
    private var toOpen: String?
    /// Counts links inspected, to tell an answer for one gone.
    private var attempt = 0

    #if DEBUG
        /// For the end-to-end checks (e2e/test_macos.py): confirm each
        /// link as it comes, and open nothing (the checks open apps
        /// themselves).
        private let autoAdd = ProcessInfo.processInfo.environment["KITH_TEST_AUTO_ADD"] != nil
    #else
        private let autoAdd = false
    #endif

    override init() {
        super.init()
        Task {
            problem = await AgentRegistration.ensure()
            connect()
        }
    }

    private func connect() {
        connection = AgentXPC.connect(exporting: self)
        connection?.interruptionHandler = { [weak self] in
            // The agent restarted: ask again, to hear about changes.
            Task { @MainActor in self?.load() }
        }
        load()
    }

    private var agent: AgentProtocol? {
        connection?.remoteObjectProxyWithErrorHandler { [weak self] error in
            Task { @MainActor in self?.problem = "Can't reach Kith's agent: \(error.localizedDescription)" }
        } as? AgentProtocol
    }

    func load() {
        agent?.apps { data in
            Task { @MainActor in self.show(data) }
        }
    }

    nonisolated func appsChanged(_ data: Data) {
        Task { @MainActor in self.show(data) }
    }

    nonisolated func viewChanged(_ view: String) {}

    nonisolated func chromeChanged(_ chrome: Data) {}

    nonisolated func stateChanged(_ state: Data) {}

    private func show(_ data: Data) {
        guard let apps = try? JSONDecoder().decode([AppEntry].self, from: data) else { return }
        if self.apps != apps { self.apps = apps }
        if let selected, selected != Self.addTile, !apps.contains(where: { $0.host == selected }) {
            self.selected = nil
        }
        openAdded()
    }

    var selectedApp: AppEntry? {
        selected.flatMap { host in apps?.first { $0.host == host } }
    }

    /// The app just added, once its bundle is there.
    private func openAdded() {
        guard let host = toOpen, let app = apps?.first(where: { $0.host == host }), app.bundle != nil else { return }
        toOpen = nil
        selected = host
        open(app)
    }

    /// The list is showing: servers that didn't answer are asked again,
    /// rather than showing old news.
    func refresh() {
        agent?.retryUnreachable()
    }

    func remove(_ app: AppEntry) {
        agent?.removeApp(host: app.host) { error in
            Task { @MainActor in self.problem = error }
        }
    }

    /// Checks `app` for updates, or every signed app with a source.
    func checkUpdates(_ app: AppEntry?) {
        let host = app?.host ?? ""
        guard !checking.contains(host) else { return }
        checking.insert(host)
        checkErrors[host] = nil
        agent?.checkUpdates(host: host) { error in
            Task { @MainActor in
                self.checking.remove(host)
                self.checkErrors[host] = error
            }
        }
    }

    /// Opens the selected app, or the add sheet for the add tile.
    func openSelected() {
        if selected == Self.addTile { startPaste() } else { selectedApp.map(open) }
    }

    /// Whether Open has something to open.
    var canOpenSelected: Bool { selected == Self.addTile || selectedApp?.bundle != nil }

    func open(_ app: AppEntry) {
        guard let bundle = app.bundle else { return }
        NSWorkspace.shared.openApplication(at: URL(fileURLWithPath: bundle), configuration: NSWorkspace.OpenConfiguration())
    }

    func showInFinder(_ app: AppEntry) {
        guard let bundle = app.bundle else { return }
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: bundle)])
    }

    // MARK: Adding

    /// The add sheet's paste field, with a `kith://` link from the
    /// clipboard in it if there is one.
    func startPaste() {
        guard step == nil else { return }
        let clip = NSPasteboard.general.string(forType: .string)?.trimmingCharacters(in: .whitespacesAndNewlines)
        step = .paste(text: clip?.hasPrefix("kith://") == true ? clip! : "", error: nil)
    }

    /// A link (`kith://`, ticket) or a `.kith` file's path, from outside
    /// (a browser, the Finder, a drop) or the paste field. Waits its turn
    /// while the sheet asks about another.
    func handle(_ link: String) {
        let link = link.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !link.isEmpty else { return }
        #if DEBUG
            // For the end-to-end checks, as the Android debug build's test
            // browser takes backends: debug builds only.
            if let url = URLComponents(string: link), url.scheme == "kith", url.host == "debug-backend",
                let app = url.queryItems?.first(where: { $0.name == "app" })?.value,
                let backend = url.queryItems?.first(where: { $0.name == "link" })?.value
            {
                agent?.addBackend(appHost: app, link: backend, name: "") { _, error in
                    Task { @MainActor in self.problem = error.map { "Couldn't add the backend: \($0)" } }
                }
                return
            }
        #endif
        switch step {
        case nil, .paste: submit(link)
        default: waiting.append(link)
        }
    }

    /// The `.kith` file the user picks.
    func pickFile() {
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [UTType("com.bukholm.kith.bundle") ?? UTType(filenameExtension: "kith") ?? .data]
        panel.allowsMultipleSelection = false
        panel.message = "Choose an app's .kith file"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        // Picked: it replaces what the sheet shows, unless that's being added.
        if case .confirm(let confirm) = step, confirm.adding { return waiting.append(url.path) }
        step = nil
        handle(url.path)
    }

    private func submit(_ link: String) {
        let file = link.hasPrefix("/")
        log.info("adding \(file ? "a file" : String(link.prefix(40)), privacy: .public)")
        step = .checking(file: file)
        attempt += 1
        let attempt = attempt
        agent?.inspect(link: link) { data, error in
            Task { @MainActor in
                // Not if cancelled meanwhile (and maybe another begun).
                guard case .checking = self.step, attempt == self.attempt else { return }
                let inspected = data.flatMap { try? JSONDecoder().decode(Inspected.self, from: $0) }
                switch inspected {
                case .confirm(let plan):
                    self.confirmStep(plan)
                case .open(let host):
                    self.finish(opening: host)
                case .refused(let why):
                    self.step = .failed(why)
                case nil:
                    let error = error ?? "Something went wrong."
                    self.step = file ? .failed(error) : .paste(text: link, error: error)
                }
            }
        }
    }

    private func confirmStep(_ plan: AddPrompt) {
        // Without an invite, the server is asked whether it knows this Mac
        // (a signed app has no server: adding fetches and checks it).
        step = .confirm(AddConfirm(plan: plan, name: plan.name, probing: plan.probe))
        if autoAdd { return confirm() }
        guard plan.probe else { return }
        agent?.probe(link: plan.link) { data in
            let answer = (try? JSONDecoder().decode(ProbeAnswer.self, from: data)) ?? .unreachable(reason: "no answer")
            Task { @MainActor in
                guard case .confirm(var confirm) = self.step, confirm.plan == plan else { return }
                confirm.probe = answer
                confirm.probing = false
                self.step = .confirm(confirm)
            }
        }
    }

    func rename(_ name: String) {
        guard case .confirm(var confirm) = step, !confirm.adding else { return }
        confirm.name = name
        step = .confirm(confirm)
    }

    func editPaste(_ text: String) {
        if case .paste = step { step = .paste(text: text, error: nil) }
    }

    func confirm() {
        guard case .confirm(var confirm) = step, !confirm.adding else { return }
        confirm.adding = true
        confirm.error = nil
        step = .confirm(confirm)
        agent?.add(token: confirm.plan.token, name: confirm.name) { host, error in
            Task { @MainActor in
                if let host { return self.finish(opening: host) }
                let error = error ?? "Something went wrong."
                // A file can't be tried again as it is.
                if confirm.plan.bundle != nil {
                    self.step = .failed(error)
                } else {
                    confirm.adding = false
                    confirm.error = error
                    self.step = .confirm(confirm)
                }
            }
        }
    }

    /// Closes the sheet (not while adding), and goes on to the next link.
    func dismiss() {
        if case .confirm(let confirm) = step, confirm.adding { return }
        step = nil
        next()
    }

    private func finish(opening host: String) {
        step = nil
        if !autoAdd {
            toOpen = host
            openAdded()
        }
        next()
    }

    private func next() {
        guard step == nil, !waiting.isEmpty else { return }
        submit(waiting.removeFirst())
    }
}

/// Where the add sheet is.
enum AddStep: Equatable {
    /// The paste field, with the last attempt's error.
    case paste(text: String, error: String?)
    /// The agent is reading the link or file.
    case checking(file: Bool)
    /// Can't be added, and why.
    case failed(String)
    case confirm(AddConfirm)
}

/// What's about to be added, and how that's going.
struct AddConfirm: Equatable {
    var plan: AddPrompt
    var name: String
    /// The server's answer, without an invite; nil while `probing`.
    var probe: ProbeAnswer?
    var probing = false
    var adding = false
    var error: String?
}
