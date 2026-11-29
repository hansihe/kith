// KithAgent: started by launchd (Kith.app sets it up: AgentRegistration), on
// the first connection to its Mach service.

import Foundation

guard let label = Bundle.main.object(forInfoDictionaryKey: AgentXPC.Key.label) as? String else {
    log.fault("no \(AgentXPC.Key.label, privacy: .public) in Kith.app's Info.plist")
    exit(1)
}
let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
    .appendingPathComponent(Bundle.main.bundleIdentifier ?? "com.bukholm.kith")
let service: AgentService
do {
    service = try AgentService(storage: support)
} catch {
    log.fault("can't start: \(String(describing: error), privacy: .public)")
    exit(1)
}
let listener = NSXPCListener(machServiceName: label)
listener.delegate = service
listener.resume()
log.info("listening on \(label, privacy: .public)")
dispatchMain()
