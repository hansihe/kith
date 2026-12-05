// Each app on the list as its own small app bundle, in ~/Applications/
// <KithAppsFolder>/<label>.app, so it has its own name, icon, Dock tile,
// Cmd-Tab entry, notifications and (WebKit's default data store being per
// bundle id) its own storage.
//
// A bundle is an Info.plist, an icon and a copy of KithStub, which loads
// KithWindow.framework from Kith.app: Kith updates don't touch bundles.
// Signed ad-hoc; made here, so never quarantined. Rewritten when what it
// should hold changes (`KithSpec` in its Info.plist), moved when the app's
// label does, removed with its data when the app is.

import AppKit
import CoreServices
import CryptoKit
import TunnelFFI
import UniformTypeIdentifiers

final class Bundles {
    let kith: Bundle
    let folder: URL
    /// Bundle ids are `<this><app id>`.
    let idPrefix: String
    /// Bundles by app host, as last synced.
    private var paths: [String: URL] = [:]
    private let lock = NSLock()

    init(kith: Bundle) {
        self.kith = kith
        let name = kith.object(forInfoDictionaryKey: "KithAppsFolder") as? String ?? "Kith Apps"
        folder = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Applications").appendingPathComponent(name)
        idPrefix = (kith.bundleIdentifier ?? "com.bukholm.kith") + ".app."
    }

    func path(for host: String) -> String? {
        lock.withLock { paths[host]?.path }
    }

    func bundleId(for host: String) -> String {
        idPrefix + host.dropLast(".alt".count)
    }

    /// Makes the bundles match `apps`.
    func sync(_ apps: [SavedApp]) {
        let fm = FileManager.default
        try? fm.createDirectory(at: folder, withIntermediateDirectories: true)
        var existing: [String: URL] = [:]
        for url in (try? fm.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? []
        where url.pathExtension == "app" {
            if let host = NSDictionary(contentsOf: url.appendingPathComponent("Contents/Info.plist"))?[
                AgentXPC.Key.host] as? String
            {
                existing[host] = url
            }
        }
        var taken = Set<String>()
        var now: [String: URL] = [:]
        for app in apps {
            let name = uniqueName(app, taken: &taken)
            let url = folder.appendingPathComponent(name + ".app")
            do {
                if let old = existing[app.host], old.standardizedFileURL != url.standardizedFileURL {
                    try fm.moveItem(at: old, to: url)
                }
                try make(app, name: name, at: url)
                now[app.host] = url
            } catch {
                log.error("bundle for \(app.host, privacy: .public): \(String(describing: error), privacy: .public)")
            }
        }
        for (host, url) in existing where now[host] == nil {
            remove(url, bundleId: bundleId(for: host))
        }
        lock.withLock { paths = now }
    }

    /// The label as a file name, unique among the apps.
    private func uniqueName(_ app: SavedApp, taken: inout Set<String>) -> String {
        var name = app.label
            .replacingOccurrences(of: "/", with: "-").replacingOccurrences(of: ":", with: "-")
            .trimmingCharacters(in: .whitespacesAndNewlines.union(CharacterSet(charactersIn: ".")))
        if name.isEmpty { name = String(app.host.prefix(8)) }
        name = String(name.prefix(60))
        if taken.contains(name.lowercased()) { name += " (\(app.host.prefix(8)))" }
        taken.insert(name.lowercased())
        return name
    }

    private func make(_ app: SavedApp, name: String, at url: URL) throws {
        let fm = FileManager.default
        let stub = kith.bundleURL.appendingPathComponent("Contents/MacOS/KithStub")
        let window = kith.privateFrameworksURL!.appendingPathComponent("KithWindow.framework/KithWindow")
        let icon = app.iconPath.flatMap { try? Data(contentsOf: URL(fileURLWithPath: $0)) }
        var plist: [String: Any] = [
            "CFBundleIdentifier": bundleId(for: app.host),
            "CFBundleName": name,
            "CFBundleDisplayName": app.label,
            "CFBundleExecutable": name,
            "CFBundleIconFile": "AppIcon",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": "1.0",
            "CFBundleVersion": "1",
            "LSMinimumSystemVersion": "14.0",
            "NSHighResolutionCapable": true,
            // Without it, App Transport Security has WebKit check `.alt`
            // certificates against the system's roots again, after the
            // window trusted the tunnel's CA (which the system doesn't).
            // Default handling still refuses them: the window is the only
            // way in.
            "NSAppTransportSecurity": [
                "NSExceptionDomains": [
                    "alt": ["NSIncludesSubdomains": true, "NSExceptionAllowsInsecureHTTPLoads": true]
                ]
            ],
            AgentXPC.Key.host: app.host,
            AgentXPC.Key.window: window.path,
            AgentXPC.Key.label: kith.object(forInfoDictionaryKey: AgentXPC.Key.label) as? String ?? "",
        ]
        var spec = SHA256()
        spec.update(data: try JSONSerialization.data(withJSONObject: plist, options: .sortedKeys))
        spec.update(data: icon ?? Data())
        let generated = app.generatedIcon
        spec.update(data: Data("\(generated.text) \(generated.background) \(generated.foreground)".utf8))
        spec.update(data: try Data(contentsOf: stub))
        let digest = spec.finalize().map { String(format: "%02x", $0) }.joined()
        plist["KithSpec"] = digest
        let info = url.appendingPathComponent("Contents/Info.plist")
        if NSDictionary(contentsOf: info)?["KithSpec"] as? String == digest { return }

        log.info("writing \(url.path, privacy: .public)")
        let contents = url.appendingPathComponent("Contents")
        if fm.fileExists(atPath: contents.path) { try fm.removeItem(at: contents) }
        try fm.createDirectory(at: contents.appendingPathComponent("MacOS"), withIntermediateDirectories: true)
        try fm.createDirectory(at: contents.appendingPathComponent("Resources"), withIntermediateDirectories: true)
        try fm.copyItem(at: stub, to: contents.appendingPathComponent("MacOS/\(name)"))
        try Icons.icns(png: icon, generated: app.generatedIcon)
            .write(to: contents.appendingPathComponent("Resources/AppIcon.icns"))
        try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0).write(to: info)
        try run("/usr/bin/codesign", "--force", "--sign", "-", url.path)
        // Touched, so Finder and the Dock look at the icon again.
        try? fm.setAttributes([.modificationDate: Date()], ofItemAtPath: url.path)
        LSRegisterURL(url as CFURL, true)
    }

    /// Removes a bundle and what WebKit and AppKit kept for it.
    private func remove(_ url: URL, bundleId: String) {
        log.info("removing \(url.path, privacy: .public)")
        for running in NSRunningApplication.runningApplications(withBundleIdentifier: bundleId) {
            running.forceTerminate()
        }
        _ = try? run(
            "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
            "-u", url.path)
        let fm = FileManager.default
        try? fm.removeItem(at: url)
        let library = fm.homeDirectoryForCurrentUser.appendingPathComponent("Library")
        for place in [
            "WebKit/\(bundleId)", "Caches/\(bundleId)", "HTTPStorages/\(bundleId)",
            "HTTPStorages/\(bundleId).binarycookies", "Saved Application State/\(bundleId).savedState",
            "Preferences/\(bundleId).plist",
        ] {
            try? fm.removeItem(at: library.appendingPathComponent(place))
        }
    }
}

@discardableResult
func run(_ tool: String, _ args: String...) throws -> String {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: tool)
    process.arguments = args
    let out = Pipe()
    process.standardOutput = out
    process.standardError = out
    try process.run()
    let text = String(data: out.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
    process.waitUntilExit()
    guard process.terminationStatus == 0 else {
        throw NSError(domain: "run", code: Int(process.terminationStatus), userInfo: [
            NSLocalizedDescriptionKey: "\(tool) failed: \(text)"
        ])
    }
    return text
}

/// App icons on the macOS grid: an 824 px rounded square in 1024, with the
/// app's icon in it, or its generated icon (a letter or emoji on a colour).
enum Icons {
    static func icns(png: Data?, generated: GeneratedIcon) throws -> Data {
        let master = render(png: png, generated: generated)
        let out = NSMutableData()
        let sizes = [16, 32, 64, 128, 256, 512, 1024]
        guard
            let dest = CGImageDestinationCreateWithData(
                out, UTType.icns.identifier as CFString, sizes.count, nil)
        else { throw CocoaError(.fileWriteUnknown) }
        for size in sizes {
            CGImageDestinationAddImage(dest, scaled(master, to: size), nil)
        }
        guard CGImageDestinationFinalize(dest) else { throw CocoaError(.fileWriteUnknown) }
        return out as Data
    }

    static func render(png: Data?, generated: GeneratedIcon) -> CGImage {
        let size = 1024
        let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: size, pixelsHigh: size, bitsPerSample: 8,
            samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
            bytesPerRow: 0, bitsPerPixel: 0)!
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        let tile = NSRect(x: 100, y: 100, width: 824, height: 824)
        let shape = NSBezierPath(roundedRect: tile, xRadius: 185, yRadius: 185)
        if let png, let image = NSImage(data: png) {
            NSColor.white.setFill()
            shape.fill()
            shape.addClip()
            image.draw(in: tile, from: .zero, operation: .sourceOver, fraction: 1)
        } else {
            color(generated.background).setFill()
            shape.fill()
            let letter = NSAttributedString(
                string: generated.text,
                attributes: [
                    .font: NSFont.systemFont(ofSize: 480, weight: .semibold),
                    .foregroundColor: color(generated.foreground),
                ])
            let box = letter.size()
            letter.draw(at: NSPoint(x: tile.midX - box.width / 2, y: tile.midY - box.height / 2))
        }
        NSGraphicsContext.restoreGraphicsState()
        return rep.cgImage!
    }

    /// An opaque ARGB colour (`0xffrrggbb`).
    static func color(_ argb: UInt32) -> NSColor {
        let channel = { (shift: UInt32) in CGFloat((argb >> shift) & 0xff) / 255 }
        return NSColor(srgbRed: channel(16), green: channel(8), blue: channel(0), alpha: 1)
    }

    static func scaled(_ image: CGImage, to size: Int) -> CGImage {
        let context = CGContext(
            data: nil, width: size, height: size, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
        context.interpolationQuality = .high
        context.draw(image, in: CGRect(x: 0, y: 0, width: size, height: size))
        return context.makeImage()!
    }
}
