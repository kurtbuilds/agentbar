import Foundation

/// Where AgentBar keeps its data.
///
/// Normally the database lives in `~/Library/Application Support/AgentBar/` (shared with the
/// CLI) and the default archive in iCloud Drive. The debug launch argument
/// `-AgentBarDataDir <path>` relocates **both** under `<path>`, so a development run never
/// touches the real database or the real iCloud Drive:
///
/// ```
/// <path>/agentbar.sqlite
/// <path>/iCloud Drive/AgentBar/      the "iCloud Drive" destination
/// ```
///
/// Source logs (`~/.claude`, `~/.codex`, `~/.gemini`) are still read from their real places,
/// read-only.
struct AppPaths: Sendable, Equatable {
    /// Folder holding the database.
    var dataDirectory: URL
    /// Stand-in for `~/Library/Mobile Documents/com~apple~CloudDocs`.
    var iCloudDriveRoot: URL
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

    /// The last models.dev download (SPEC §5).
    var modelsDevCache: URL { cachesDirectory.appending(path: "models-dev.json") }

    static let realICloudDriveRoot = FileManager.default.homeDirectoryForCurrentUser
        .appending(path: "Library/Mobile Documents/com~apple~CloudDocs", directoryHint: .isDirectory)

    static let standard = AppPaths(
        dataDirectory: FileManager.default.homeDirectoryForCurrentUser
            .appending(path: "Library/Application Support/AgentBar", directoryHint: .isDirectory),
        iCloudDriveRoot: realICloudDriveRoot,
        isRelocated: false)

    /// Everything under `directory`. The stand-in iCloud Drive folder is created so the default
    /// destination is reachable, like a Mac with iCloud Drive on.
    static func relocated(to directory: URL) -> AppPaths {
        let paths = AppPaths(
            dataDirectory: directory,
            iCloudDriveRoot: directory.appending(path: "iCloud Drive", directoryHint: .isDirectory),
            isRelocated: true)
        try? FileManager.default.createDirectory(at: paths.iCloudDriveRoot, withIntermediateDirectories: true)
        return paths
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
