// Downloads from an app's pages (`<a download>`, attachments, types WebKit
// can't show): into ~/Downloads, as browsers do, under a name no file has
// yet. The file shows its progress in the Finder and the Dock while it
// loads, is quarantined like any download, and bounces the Downloads
// stack when done. A failed one is removed, and the window says so.
//
// Logs `DOWNLOAD`, then `DOWNLOAD_DONE` or `DOWNLOAD_FAILED`. In the e2e
// checks (debug builds with KITH_TEST_CONTROL) they go to the control
// directory's `downloads/` instead.

import AppKit
import WebKit

final class Downloads: NSObject, WKDownloadDelegate {
    weak var window: NSWindow?
    private var active: [ObjectIdentifier: (file: URL, progress: Progress)] = [:]
    /// Names given to downloads not yet on disk.
    private var reserved: Set<URL> = []

    private static var directory: URL {
        #if DEBUG
            if let dir = ProcessInfo.processInfo.environment["KITH_TEST_CONTROL"] {
                let url = URL(fileURLWithPath: dir).appendingPathComponent("downloads")
                try? FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
                return url
            }
        #endif
        return FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask)[0]
    }

    /// `suggested`, made a plain file name, and numbered past the files
    /// there: "report.pdf", then "report 2.pdf".
    private func destination(_ suggested: String) -> URL {
        var name = suggested.replacingOccurrences(of: "/", with: "-").replacingOccurrences(of: ":", with: "-")
        name = String(name.drop { $0 == "." || $0.isWhitespace }).trimmingCharacters(in: .whitespacesAndNewlines)
        if name.isEmpty { name = "download" }
        let dir = Self.directory
        let base = (name as NSString).deletingPathExtension
        let ext = (name as NSString).pathExtension
        for n in 1... {
            let candidate = n == 1 ? name : ext.isEmpty ? "\(base) \(n)" : "\(base) \(n).\(ext)"
            let url = dir.appendingPathComponent(candidate)
            if !reserved.contains(url) && !FileManager.default.fileExists(atPath: url.path) { return url }
        }
        fatalError()
    }

    func download(
        _ download: WKDownload, decideDestinationUsing response: URLResponse, suggestedFilename: String,
        completionHandler: @escaping (URL?) -> Void
    ) {
        let file = destination(suggestedFilename)
        reserved.insert(file)
        let progress = download.progress
        progress.kind = .file
        progress.fileOperationKind = .downloading
        progress.fileURL = file
        progress.publish()
        active[ObjectIdentifier(download)] = (file, progress)
        log.info("DOWNLOAD \(file.lastPathComponent, privacy: .private)")
        completionHandler(file)
    }

    private func finish(_ download: WKDownload) -> URL? {
        guard let (file, progress) = active.removeValue(forKey: ObjectIdentifier(download)) else { return nil }
        progress.unpublish()
        reserved.remove(file)
        return file
    }

    func downloadDidFinish(_ download: WKDownload) {
        guard var file = finish(download) else { return }
        if (try? file.resourceValues(forKeys: [.quarantinePropertiesKey]))?.quarantineProperties == nil {
            var values = URLResourceValues()
            var quarantine: [String: Any] = [
                kLSQuarantineAgentNameKey as String: Bundle.main.object(forInfoDictionaryKey: "CFBundleName") ?? "Kith",
                kLSQuarantineTypeKey as String: kLSQuarantineTypeWebDownload as String,
            ]
            if let url = download.originalRequest?.url { quarantine[kLSQuarantineDataURLKey as String] = url }
            values.quarantineProperties = quarantine
            try? file.setResourceValues(values)
        }
        DistributedNotificationCenter.default().post(
            name: .init("com.apple.DownloadFileFinished"), object: file.resolvingSymlinksInPath().path)
        log.info("DOWNLOAD_DONE \(file.lastPathComponent, privacy: .private)")
    }

    func download(_ download: WKDownload, didFailWithError error: Error, resumeData: Data?) {
        let file = finish(download)
        if let file { try? FileManager.default.removeItem(at: file) }
        log.error("DOWNLOAD_FAILED \(error.localizedDescription, privacy: .public)")
        guard let window, (error as? URLError)?.code != .cancelled else { return }
        let alert = NSAlert()
        alert.messageText = "Couldn't download \(file?.lastPathComponent ?? "a file")"
        alert.informativeText = error.localizedDescription
        alert.beginSheetModal(for: window)
    }
}
