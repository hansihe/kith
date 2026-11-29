import Foundation
import Security

/// This Mac's 32-byte master secret: every per-server identity derives
/// from it, so losing it loses every pairing.
///
/// For now a file only this user can read, in the agent's storage. It
/// belongs in the Keychain once builds are signed with a stable identity:
/// an ad-hoc signed agent is another app to the Keychain after each
/// rebuild, and would be asked for access every time.
enum MasterSecret {
    static func load(_ file: URL) throws -> Data {
        if let data = try? Data(contentsOf: file), data.count == 32 {
            return data
        }
        var bytes = Data(count: 32)
        let status = bytes.withUnsafeMutableBytes { SecRandomCopyBytes(kSecRandomDefault, 32, $0.baseAddress!) }
        guard status == errSecSuccess else { throw CocoaError(.fileWriteUnknown) }
        FileManager.default.createFile(atPath: file.path, contents: nil, attributes: [.posixPermissions: 0o600])
        try bytes.write(to: file, options: .atomic)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: file.path)
        return bytes
    }
}
