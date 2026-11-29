// Kith.app: the app grid, adding apps, `kith://` links and `.kith` files.
// The tunnel runs in the agent (KithAgent), which this sets up with launchd
// on start (see AgentRegistration); the list and its changes come from the
// agent over XPC.

import SwiftUI

@main
struct KithApp: App {
    @StateObject private var list = AppList()

    var body: some Scene {
        Window("Kith", id: "main") {
            AppListView(list: list)
                .onOpenURL { list.handle($0.isFileURL ? $0.path : $0.absoluteString) }
                .frame(minWidth: 420, idealWidth: 560, minHeight: 320, idealHeight: 420)
        }
        .commands {
            CommandGroup(replacing: .newItem) {
                Button("Add App…", action: list.startPaste).keyboardShortcut("n")
                Button("Add from .kith File…", action: list.pickFile).keyboardShortcut("o", modifiers: [.command, .shift])
                Divider()
                // On the selected app, as the Finder's File menu.
                Button("Open") { list.selectedApp.map(list.open) }
                    .keyboardShortcut("o")
                    .disabled(list.selectedApp?.bundle == nil)
                Button("Get Info") { list.info = list.selected }
                    .keyboardShortcut("i")
                    .disabled(list.selectedApp == nil)
                Button("Show in Finder") { list.selectedApp.map(list.showInFinder) }
                    .disabled(list.selectedApp?.bundle == nil)
                Divider()
                Button("Remove…") { list.removing = list.selectedApp }
                    .keyboardShortcut(.delete)
                    .disabled(list.selectedApp == nil)
                Divider()
                Button("Check Apps for Updates") { list.checkUpdates(nil) }
                    .disabled(!(list.apps ?? []).contains { $0.update?.source != nil } || list.checking.contains(""))
            }
        }
    }
}
