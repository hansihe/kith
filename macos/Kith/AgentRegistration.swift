import Foundation
import ServiceManagement

/// The agent as a launchd agent of this user: a plist in
/// ~/Library/LaunchAgents naming the KithAgent inside this Kith.app,
/// started on demand by the first connection to its Mach service. Written
/// and loaded again when it doesn't match this Kith.app: another build of
/// the agent (an update; that also stops the one running), or Kith.app
/// moved.
///
/// Not SMAppService: it registers an agent without a Team ID (ad-hoc
/// signed, as development builds are) by its binary's checksum, and
/// launchd then kills a rebuilt agent ("Launch Constraint Violation"),
/// even after registering it again. Worth another look once builds are
/// signed with a Developer ID.
enum AgentRegistration {
    private static let loadedBuild = "loadedAgentBuild"

    /// What to tell the user, if anything.
    static func ensure() async -> String? {
        // A downloaded Kith.app not yet moved runs from a read-only copy
        // at a random path (App Translocation), which the agent's plist
        // and every app bundle would then name.
        if Bundle.main.bundlePath.contains("/AppTranslocation/") {
            return "Move Kith to your Applications folder with the Finder, then open it from there."
        }
        guard let label = Bundle.main.object(forInfoDictionaryKey: AgentXPC.Key.label) as? String,
            let binary = AgentXPC.agentBinary
        else { return "Kith.app names no agent." }
        #if DEBUG
            // Development builds before this registered with SMAppService.
            let old = SMAppService.agent(plistName: "\(label).plist")
            if old.status == .enabled { try? await old.unregister() }
        #endif

        let plist: [String: Any] = [
            "Label": label,
            "Program": binary.path,
            "MachServices": [label: true],
            "ProcessType": "Interactive",
            "AssociatedBundleIdentifiers": [Bundle.main.bundleIdentifier ?? ""],
        ]
        let file = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/LaunchAgents/\(label).plist")
        let data: Data
        do {
            data = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
        } catch {
            return "Kith's agent: \(error.localizedDescription)"
        }
        let build = AgentXPC.build(of: binary)
        let domain = "gui/\(getuid())"
        let loaded = launchctl("print", "\(domain)/\(label)") == 0
        if loaded, (try? Data(contentsOf: file)) == data, UserDefaults.standard.string(forKey: loadedBuild) == build {
            return nil
        }

        log.info("loading the agent: \(binary.path, privacy: .public)")
        if loaded { launchctl("bootout", "\(domain)/\(label)") }
        do {
            try FileManager.default.createDirectory(
                at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
            try data.write(to: file, options: .atomic)
        } catch {
            return "Kith's agent couldn't be set up: \(error.localizedDescription)"
        }
        guard launchctl("bootstrap", domain, file.path) == 0 else {
            return "Kith's agent couldn't be loaded (launchctl bootstrap)."
        }
        UserDefaults.standard.set(build, forKey: loadedBuild)
        return nil
    }

    @discardableResult
    private static func launchctl(_ args: String...) -> Int32 {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/launchctl")
        process.arguments = args
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        do { try process.run() } catch { return -1 }
        process.waitUntilExit()
        return process.terminationStatus
    }
}
