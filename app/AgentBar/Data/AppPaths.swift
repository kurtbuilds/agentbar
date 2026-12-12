import Foundation

/// Where AgentBar keeps its data.
///
/// Normally the database lives in `~/Library/Application Support/AgentBar/` (shared with the
/// CLI), next to iCloud sync's engine state. The debug launch argument `-AgentBarDataDir <path>`
/// relocates them under `<path>`, so a development run never touches the real database; such a
/// run doesn't sync with iCloud unless `-AgentBarCloudKit YES` is also given.
///
/// Source logs (`~/.claude`, `~/.codex`, `~/.gemini`) are still read from their real places,
/// read-only.
struct AppPaths: Sendable, Equatable {
    /// Folder holding the database.
    var dataDirectory: URL
    /// `true` when `-AgentBarDataDir` relocated everything (a development run).
    var isRelocated: Bool

    var database: URL { dataDirectory.appending(path: "agentbar.sqlite") }

    /// `~/Library/Caches/AgentBar` (`<path>/Caches` when relocated).
    var cachesDirectory: URL {
        isRelocated
            ? dataDirectory.appending(path: "Caches", directoryHint: .isDirectory)
            : FileManager.default.homeDirectoryForCurrentUser
                .appending(path: "Library/Caches/AgentBar", directoryHint: .isDirectory)
    }

    /// The last models.dev download.
    var modelsDevCache: URL { cachesDirectory.appending(path: "models-dev.json") }

    static let standard = AppPaths(
        dataDirectory: FileManager.default.homeDirectoryForCurrentUser
            .appending(path: "Library/Application Support/AgentBar", directoryHint: .isDirectory),
        isRelocated: false)

    /// Everything under `directory`.
    static func relocated(to directory: URL) -> AppPaths {
        AppPaths(dataDirectory: directory, isRelocated: true)
    }

    /// The paths for this process: `-AgentBarDataDir` if given, otherwise the standard ones.
    static let current: AppPaths = {
        guard let dir = UserDefaults.standard.string(forKey: "AgentBarDataDir"), !dir.isEmpty else {
            return .standard
        }
        let url = URL(fileURLWithPath: (dir as NSString).expandingTildeInPath, isDirectory: true)
        return .relocated(to: url)
    }()
}
