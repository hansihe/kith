// Kith.app: the app list, adding apps, `kith://` links. The tunnel runs in
// the agent (KithAgent), which this sets up with launchd on start (see
// AgentRegistration); the
// list and its changes come from the agent over XPC.

import SwiftUI

@main
struct KithApp: App {
    @StateObject private var list = AppList()

    var body: some Scene {
        Window("Kith", id: "main") {
            AppListView(list: list)
                .onOpenURL { list.add($0.isFileURL ? $0.path : $0.absoluteString) }
                .frame(minWidth: 460, minHeight: 320)
        }
    }
}
