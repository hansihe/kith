import Foundation
import Security

/// This Mac's 32-byte master secret: every per-server identity derives
/// from it, so losing it loses every pairing.
///
/// Kept in the login Keychain, as a generic password only the agent may
/// read without asking: the item's access list names the agent's
/// designated requirement, which for a release is its identifier and the
/// signing certificate (docs/releasing.md), the same from version to
/// version. A build signed with another certificate makes the Keychain ask
/// the user (a dialog, which `kSecUseAuthenticationUI` doesn't prevent for
/// this keychain); until they answer, the agent waits, and if they deny it,
/// it doesn't start.
///
/// Builds signed ad-hoc (Debug, or Release built without the identity)
/// keep it in a file only this user can read, in the agent's storage, as
/// every version did before: their requirement is their code's hash, so
/// the Keychain would ask after each rebuild. A signed build moves that
/// file into the Keychain on its first start.
///
/// A new secret is made only when there is certainly none: no file, and
/// the Keychain says it has no such item. Any other answer (locked,
/// denied) is an error, so the agent stops rather than start over with
/// new identities.
enum MasterSecret {
    static func load(_ file: URL) throws -> Data {
        let item = Item()
        return try signedWithCertificate() ? keychain(item, file: file) : fromFile(file, item: item)
    }

    /// The secret from the Keychain, moving the file's there first.
    private static func keychain(_ item: Item, file: URL) throws -> Data {
        let old = try read(file)
        if let stored = try item.read() {
            if let old {
                if old == stored {
                    try? FileManager.default.removeItem(at: file)
                } else {
                    // Not deleted: a secret is never thrown away unread by a person.
                    log.error("\(file.path, privacy: .public) differs from the Keychain's master secret: using the Keychain's")
                }
            }
            return stored
        }
        let secret = try old ?? random()
        do {
            try item.add(secret)
        } catch Item.Failure.status(errSecDuplicateItem) {
            // Added meanwhile (another copy of the agent): use that one.
            if let stored = try item.read() { return stored }
            throw Item.Failure.status(errSecItemNotFound)
        }
        guard try item.read() == secret else { throw Item.Failure.readBack }
        if old != nil {
            try FileManager.default.removeItem(at: file)
            log.info("moved the master secret into the Keychain")
        } else {
            log.info("made a new master secret, in the Keychain")
        }
        return secret
    }

    /// The secret from the file (an ad-hoc signed build).
    private static func fromFile(_ file: URL, item: Item) throws -> Data {
        if let secret = try read(file) { return secret }
        // A signed build moved it to the Keychain, where this build can't
        // read it without asking each time.
        if try item.exists() { throw Item.Failure.inKeychain(item.service) }
        let secret = try random()
        FileManager.default.createFile(atPath: file.path, contents: nil, attributes: [.posixPermissions: 0o600])
        try secret.write(to: file, options: .atomic)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: file.path)
        log.info("made a new master secret, in \(file.path, privacy: .public)")
        return secret
    }

    /// The file's secret, nil if there's no file.
    private static func read(_ file: URL) throws -> Data? {
        guard FileManager.default.fileExists(atPath: file.path) else { return nil }
        let data = try Data(contentsOf: file)
        guard data.count == 32 else { throw Item.Failure.badSecret(file.path) }
        return data
    }

    private static func random() throws -> Data {
        var bytes = Data(count: 32)
        let status = bytes.withUnsafeMutableBytes { SecRandomCopyBytes(kSecRandomDefault, 32, $0.baseAddress!) }
        guard status == errSecSuccess else { throw Item.Failure.status(status) }
        return bytes
    }

    /// Whether this process is signed with a certificate (not ad-hoc).
    private static func signedWithCertificate() -> Bool {
        var code: SecCode?
        var staticCode: SecStaticCode?
        var info: CFDictionary?
        guard SecCodeCopySelf([], &code) == errSecSuccess, let code,
            SecCodeCopyStaticCode(code, [], &staticCode) == errSecSuccess, let staticCode,
            SecCodeCopySigningInformation(staticCode, SecCSFlags(rawValue: kSecCSSigningInformation), &info)
                == errSecSuccess,
            let info = info as? [String: Any]
        else { return false }
        let certificates = info[kSecCodeInfoCertificates as String] as? [Any] ?? []
        return !certificates.isEmpty
    }

    /// The Keychain item: a generic password, its service the agent's
    /// launchd label (so Debug builds, `….debug.agent`, have their own).
    struct Item {
        let service: String
        let account = "master-secret"

        init() {
            service = Bundle.main.object(forInfoDictionaryKey: AgentXPC.Key.label) as? String ?? "com.bukholm.kith.agent"
        }

        enum Failure: Error, CustomStringConvertible {
            case status(OSStatus)
            case readBack
            case inKeychain(String)
            case badSecret(String)

            var description: String {
                switch self {
                case .status(let status):
                    let message = SecCopyErrorMessageString(status, nil) as String? ?? ""
                    return "Keychain: \(message) (\(status))"
                case .readBack: return "Keychain: the master secret read back differs from the one added"
                case .inKeychain(let service):
                    return "the master secret is in the Keychain (\(service)), for builds signed with the "
                        + "release identity; an ad-hoc signed build doesn't read it"
                case .badSecret(let path): return "\(path) isn't a master secret (not 32 bytes)"
                }
            }
        }

        private var query: [String: Any] {
            [
                kSecClass as String: kSecClassGenericPassword,
                kSecAttrService as String: service,
                kSecAttrAccount as String: account,
            ]
        }

        /// The secret, or nil if the Keychain has no such item.
        func read() throws -> Data? {
            var query = query
            query[kSecReturnData as String] = true
            query[kSecMatchLimit as String] = kSecMatchLimitOne
            var result: CFTypeRef?
            let status = SecItemCopyMatching(query as CFDictionary, &result)
            if status == errSecItemNotFound { return nil }
            guard status == errSecSuccess, let data = result as? Data else { throw Failure.status(status) }
            guard data.count == 32 else { throw Failure.badSecret("the Keychain's \(service)") }
            return data
        }

        /// Whether the item is there, without reading it (which needs no
        /// permission, so never asks).
        func exists() throws -> Bool {
            var query = query
            query[kSecReturnAttributes as String] = true
            let status = SecItemCopyMatching(query as CFDictionary, nil)
            if status == errSecItemNotFound { return false }
            guard status == errSecSuccess else { throw Failure.status(status) }
            return true
        }

        func add(_ secret: Data) throws {
            var query = query
            query[kSecValueData as String] = secret
            query[kSecAttrLabel as String] = "Kith master secret"
            query[kSecAttrDescription as String] = "Kith's identity: losing it loses every pairing"
            let status = SecItemAdd(query as CFDictionary, nil)
            guard status == errSecSuccess else { throw Failure.status(status) }
        }
    }
}
