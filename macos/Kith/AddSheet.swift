import SwiftUI

/// Adding an app: paste a link (or pick a `.kith` file), then confirm what
/// it is, as on Android: the fingerprint to compare with the server's,
/// what adding does, the server's answer, and a name.
struct AddSheet: View {
    @ObservedObject var list: AppList

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            switch list.step {
            case .paste(let text, let error): paste(text, error)
            case .checking(let file): checking(file)
            case .failed(let message): failed(message)
            case .confirm(let confirm): ConfirmView(list: list, confirm: confirm)
            case nil: EmptyView()
            }
        }
        .padding(20)
        .frame(width: 440)
    }

    private func paste(_ text: String, _ error: String?) -> some View {
        Group {
            Text("Add an App").font(.headline)
            Text("Paste the app's link or ticket. Whoever runs the app can make one for you (kith serve invite).")
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            TextField("kith://add?ticket=…", text: Binding(get: { text }, set: list.editPaste), axis: .vertical)
                .lineLimit(1...4)
                .textFieldStyle(.roundedBorder)
                .onSubmit { list.handle(text) }
            if let error {
                Text(error).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                Button("Open File…", action: list.pickFile)
                Spacer()
                Button("Cancel", role: .cancel, action: list.dismiss).keyboardShortcut(.cancelAction)
                Button("Next") { list.handle(text) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
    }

    private func checking(_ file: Bool) -> some View {
        Group {
            Text("Add an App").font(.headline)
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text(file ? "Reading the file…" : "Reading the link…")
            }
            HStack {
                Spacer()
                Button("Cancel", role: .cancel, action: list.dismiss).keyboardShortcut(.cancelAction)
            }
        }
    }

    private func failed(_ message: String) -> some View {
        Group {
            Text("Can't Add This").font(.headline)
            Text(message).fixedSize(horizontal: false, vertical: true)
            HStack {
                Spacer()
                Button("OK", action: list.dismiss).keyboardShortcut(.defaultAction)
            }
        }
    }
}

private struct ConfirmView: View {
    @ObservedObject var list: AppList
    let confirm: AddConfirm
    private var plan: AddPrompt { confirm.plan }
    private var saved: Bool { plan.saved }
    private var updating: Bool { saved && (plan.bundle != nil || plan.newSource) }

    var body: some View {
        Text(updating ? "Update \(confirm.name)?" : saved ? "Pair \(confirm.name) Again?" : "Add This App?")
            .font(.headline)
        LabeledContent("Fingerprint") {
            Text(plan.fingerprint).font(.system(.title3, design: .monospaced)).textSelection(.enabled)
        }
        Text(explanation).fixedSize(horizontal: false, vertical: true)
        if plan.probe { probe }
        TextField("Name", text: Binding(get: { confirm.name }, set: list.rename))
            .textFieldStyle(.roundedBorder)
            .disabled(confirm.adding || saved)
        if confirm.adding {
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text(plan.hasInvite ? "Pairing…" : plan.signed ? "Installing…" : "Adding…")
            }
        }
        if let error = confirm.error {
            Text(error).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
        }
        HStack {
            Spacer()
            Button("Cancel", role: .cancel, action: list.dismiss)
                .keyboardShortcut(.cancelAction)
                .disabled(confirm.adding)
            Button(confirm.error != nil ? "Try Again" : updating ? "Update" : "Add", action: list.confirm)
                .keyboardShortcut(.defaultAction)
                .disabled(confirm.adding)
        }
    }

    private var explanation: String {
        if plan.shared {
            if plan.newSource {
                return "Updates this app from the computer sharing it, which becomes where it gets updates. A newer "
                    + "version is used from the app's next page load."
            }
            return "A signed app, shared from a computer. Its files come from that computer and are checked against "
                + "the publisher's signature, then kept on this Mac. It gets updates when the computer shares a "
                + "newer version."
        }
        if plan.newSource, let source = plan.sourceHost {
            return "Gets this app from \(source) from now on, if it has the app signed by the same key, in this "
                + "version or newer. A newer version there is used from the app's next page load."
        }
        if let bundle = plan.bundle {
            if let installed = bundle.installed {
                return "Version \(bundle.version) of this app, from a file. This Mac has version \(installed); "
                    + "the new one is used from the app's next page load."
            }
            return "A signed app from a file: version \(bundle.version), \(bundle.files) \(bundle.files == 1 ? "file" : "files"). They are checked "
                + "against the publisher's signature, then kept on this Mac. It updates when you open a newer "
                + "file of it."
        }
        if let source = plan.sourceHost {
            return "A signed app. Its files come from \(source) and are checked against the publisher's "
                + "signature, then kept on this Mac."
        }
        if saved { return "Has an invite: this Mac will pair with the server again." }
        if plan.hasInvite { return "Has an invite: this Mac will pair with the server." }
        return "No invite: works if the server is open, or already knows this Mac."
    }

    private var probe: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            if confirm.probing { ProgressView().controlSize(.small) }
            switch confirm.probe {
            case nil:
                Text("Checking the server…").foregroundStyle(.secondary)
            case .reachable:
                Text("The server answered: this Mac can use it.").foregroundStyle(.green)
            case .notPaired:
                Text("The server answered, but doesn't know this Mac. Ask for an invite link to use it.")
                    .foregroundStyle(.red)
            case .unreachable(let reason):
                Text("No answer from the server (\(reason)). It may just be offline: you can add it anyway.")
                    .foregroundStyle(.orange)
            }
        }
        .fixedSize(horizontal: false, vertical: true)
    }
}
