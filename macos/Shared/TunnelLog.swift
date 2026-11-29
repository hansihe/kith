// The tunnel library's log lines (Rust's `tracing`), in the unified log
// with the process's own: subsystem com.bukholm.kith, category "tunnel".
// The agent's and the windows' stderr goes nowhere. For the processes
// that link the library (the agent, app windows).
//
//   log show --last 10m --info --predicate 'subsystem == "com.bukholm.kith"'
//
// Levels are one up from Rust's, since the unified log keeps only notice
// and above unless asked: Rust's info (connection states, adds) is kept,
// its debug (every stream) is info, shown with `--info` while in memory.

#if canImport(TunnelFFI)

import TunnelFFI
import os

final class TunnelLog: LogSink {
    private let logger = Logger(subsystem: "com.bukholm.kith", category: "tunnel")

    #if DEBUG
        private static let filter = "info,tunnel_core=debug"
    #else
        private static let filter = "info"
    #endif

    /// Before the library's first use, which would log to stderr otherwise.
    static func start() {
        initLoggingTo(filter: filter, sink: TunnelLog())
    }

    func log(level: LogLevel, line: String) {
        switch level {
        case .error: logger.error("\(line, privacy: .public)")
        case .warn: logger.warning("\(line, privacy: .public)")
        case .info: logger.notice("\(line, privacy: .public)")
        case .debug: logger.info("\(line, privacy: .public)")
        }
    }
}

#endif
