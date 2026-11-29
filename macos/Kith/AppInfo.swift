import SwiftUI

/// An app's details (Get Info): its fingerprint, its connection or a
/// signed app's version, its backends; and removing it.
struct AppInfoView: View {
    let app: AppEntry
    let remove: () -> Void
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack(spacing: 12) {
                AppIconView(app: app, size: 56)
                VStack(alignment: .leading, spacing: 2) {
                    Text(app.label).font(.title3.weight(.semibold))
                    Text(app.signed ? "Signed app" : "App on a server").foregroundStyle(.secondary)
                }
            }
            TimelineView(.periodic(from: .now, by: 30)) { timeline in
                Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 6) {
                    row("Fingerprint") { Text(app.fingerprint).font(.body.monospaced()).textSelection(.enabled) }
                    if app.signed {
                        if let version = app.version { row("Version") { Text("\(version)") } }
                        row("Updates from") { Text(app.source ?? "Its file: open a newer one to update") }
                    } else {
                        row("Connection") { Text(app.stateText) }
                        row("Last seen") { Text(app.lastSeenText(now: timeline.date)) }
                    }
                }
            }
            if !app.backends.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Servers").font(.headline)
                    Text("Other servers its pages use, each knowing this Mac by an identity of its own.")
                        .font(.caption).foregroundStyle(.secondary)
                    ForEach(app.backends, id: \.fingerprint) { backend in
                        HStack {
                            Text(backend.label)
                            Spacer()
                            Text(backend.fingerprint).font(.body.monospaced()).foregroundStyle(.secondary)
                        }
                    }
                }
            }
            HStack {
                Button("Remove…", role: .destructive, action: remove)
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.defaultAction)
            }
        }
        .padding(20)
        .frame(width: 400)
    }

    private func row(_ label: String, @ViewBuilder _ value: () -> some View) -> some View {
        GridRow {
            Text(label).foregroundStyle(.secondary).gridColumnAlignment(.trailing)
            value()
        }
    }
}
