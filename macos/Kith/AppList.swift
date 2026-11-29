import AppKit
import SwiftUI
import os

let log = Logger(subsystem: "com.bukholm.kith", category: "app")

/// The agent's app list, kept current over XPC.
@MainActor
final class AppList: NSObject, ObservableObject, ClientProtocol {
    @Published var apps: [AppEntry] = []
    @Published var problem: String?
    @Published var adding = false
    private var connection: NSXPCConnection?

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

    private func show(_ data: Data) {
        if let apps = try? JSONDecoder().decode([AppEntry].self, from: data) { self.apps = apps }
    }

    func add(_ link: String) {
        let link = link.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !link.isEmpty else { return }
        log.info("adding \(link, privacy: .public)")
        #if DEBUG
            // For the end-to-end checks (e2e/test_macos.py), as the Android
            // debug build's test browser takes backends: debug builds only.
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
        adding = true
        agent?.addApp(link: link) { host, error in
            Task { @MainActor in
                self.adding = false
                self.problem = error.map { "Couldn't add it: \($0)" }
            }
        }
    }

    func remove(_ app: AppEntry) {
        agent?.removeApp(host: app.host) { error in
            Task { @MainActor in self.problem = error }
        }
    }

    func open(_ app: AppEntry) {
        guard let bundle = app.bundle else { return }
        NSWorkspace.shared.openApplication(at: URL(fileURLWithPath: bundle), configuration: NSWorkspace.OpenConfiguration())
    }
}

struct AppListView: View {
    @ObservedObject var list: AppList
    @State private var link = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                TextField("Paste a kith:// link", text: $link)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit(add)
                Button("Add", action: add).disabled(link.isEmpty || list.adding)
            }
            if let problem = list.problem {
                Text(problem).foregroundStyle(.red).textSelection(.enabled)
            }
            List(list.apps) { app in
                HStack {
                    if let bundle = app.bundle {
                        Image(nsImage: NSWorkspace.shared.icon(forFile: bundle))
                            .resizable().frame(width: 32, height: 32)
                    }
                    VStack(alignment: .leading) {
                        Text(app.label)
                        Text(app.host).font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                    }
                    Spacer()
                    Button("Open") { list.open(app) }.disabled(app.bundle == nil)
                    Button("Remove") { list.remove(app) }
                }
            }
            .overlay {
                if list.apps.isEmpty { Text("No apps yet").foregroundStyle(.secondary) }
            }
        }
        .padding()
    }

    private func add() {
        list.add(link)
        link = ""
    }
}
