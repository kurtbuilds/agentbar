import Foundation

// App-native mirrors of the core's archive types (SPEC §4.1, §9.6). The Rust side (S2/S3) keeps
// these in `setting` (`archive.*`) and the archive folder itself; I9 maps the FFI records onto
// these structs.

/// Where the durable history lives. One destination is active at a time.
enum ArchiveDestination: Hashable, Sendable {
    /// `~/Library/Mobile Documents/com~apple~CloudDocs/AgentBar/`. The default.
    case iCloudDrive
    /// A folder the user picked (external disk, NAS, Dropbox, …). Absolute path.
    case folder(path: String)
    /// HTTPS object store with client-side encryption. Not in v1: shown, never selectable.
    case webService
    /// No archive: history is lost with the Mac.
    case thisMacOnly

    var title: String {
        switch self {
        case .iCloudDrive: "iCloud Drive"
        case .folder(let path): (path as NSString).lastPathComponent
        case .webService: "Web service"
        case .thisMacOnly: "Only on this Mac"
        }
    }

    /// Whether the user can pick this destination in this version.
    var isSupported: Bool { self != .webService }

    /// The folder AgentBar writes to, if any. For `.folder` this is the picked folder itself
    /// (the core writes its `AgentBar/` layout inside it).
    var directory: URL? {
        switch self {
        case .iCloudDrive: ICloudDriveCheck.archiveDirectory
        case .folder(let path): URL(fileURLWithPath: path, isDirectory: true)
        case .webService, .thisMacOnly: nil
        }
    }

    /// Identifies the destination in notice-dismissal keys.
    var key: String {
        switch self {
        case .iCloudDrive: "icloud"
        case .folder(let path): "folder:\(path)"
        case .webService: "web"
        case .thisMacOnly: "local"
        }
    }

    /// The destination `key` names (as stored in the core's settings).
    init?(key: String) {
        switch key {
        case "icloud": self = .iCloudDrive
        case "web": self = .webService
        case "local": self = .thisMacOnly
        case let k where k.hasPrefix("folder:") && k.count > "folder:".count:
            self = .folder(path: String(k.dropFirst("folder:".count)))
        default: return nil
        }
    }
}

/// Why the destination can't be written right now.
enum ArchiveUnavailableReason: Hashable, Sendable {
    /// iCloud Drive is turned off or the user is signed out of iCloud.
    case iCloudDriveOff
    /// The folder doesn't exist (disk unplugged, share unmounted, folder deleted).
    case folderMissing
    case readOnly
    /// Anything else the core reports, already human-readable.
    case other(String)

    var explanation: String {
        switch self {
        case .iCloudDriveOff: "iCloud Drive is off or you're signed out of iCloud."
        case .folderMissing: "The folder can't be found. Is the disk connected?"
        case .readOnly: "AgentBar can't write to the folder."
        case .other(let message): message
        }
    }
}

enum ArchiveAvailability: Hashable, Sendable {
    case available
    case unavailable(ArchiveUnavailableReason)
    /// "Only on this Mac": there is nothing to reach.
    case notApplicable

    var isAvailable: Bool { self == .available }

    var unavailableReason: ArchiveUnavailableReason? {
        if case .unavailable(let reason) = self { return reason }
        return nil
    }
}

/// One machine folder (`machines/<machine_id>/`) found in the archive.
struct ArchiveMachine: Hashable, Sendable, Identifiable {
    /// The random `machine_id`.
    var id: String
    /// From `machine.json` (the Mac's name when it last pushed).
    var name: String
    var isThisMac: Bool
    var lastPush: Date?
    /// Logical-day range covered by the machine's snapshots.
    var firstDay: Date?
    var lastDay: Date?
}

/// What a destination already holds, for the onboarding restore offer.
struct ExistingArchive: Hashable, Sendable {
    var machines: [ArchiveMachine]
    var firstDay: Date?
    var events: Int
}

/// The result of looking at a destination before choosing it. Read-only: probing never writes.
struct ArchiveProbe: Hashable, Sendable {
    var destination: ArchiveDestination
    var availability: ArchiveAvailability
    /// `nil` when there's no `archive.json` (or no machine folders) there yet.
    var existing: ExistingArchive?
}

/// Archive health as recorded by the core (`archive.last_push_ms`, `archive.last_pull_ms`,
/// last error) plus the destination's contents.
struct ArchiveStatus: Hashable, Sendable {
    var destination: ArchiveDestination
    /// Absolute path of the archive folder; `nil` for `.thisMacOnly`.
    var location: String?
    var availability: ArchiveAvailability
    /// Last *successful* push.
    var lastPush: Date?
    var lastPull: Date?
    /// The last push or pull error, if the most recent attempt failed.
    var lastError: String?
    /// Every machine folder in the archive, this Mac included once it has pushed.
    var machines: [ArchiveMachine]
    /// The destination holds archived history (from this or other Macs).
    var hasExistingArchive: Bool
    /// Other Macs' snapshots here that are iCloud placeholders (`.icloud`), waiting to download
    /// before the next pull can import them (or a destination change can copy them).
    var filesNotDownloaded: Int = 0
    /// Files a destination change couldn't copy from the old (iCloud) destination because they
    /// hadn't downloaded yet. The core remembers them and the next pulls copy them here once
    /// iCloud has them; nothing is removed from the old destination.
    var filesAwaitingCopy: Int = 0
    /// The most recent ingest of local logs.
    var lastScan: Date?
    /// The most recent stretch of 25+ days without an ingest (SPEC §4.1 Health): AgentBar wasn't
    /// running while Claude Code may have deleted transcripts it never read. The core records it
    /// when an ingest ends such a gap and forgets it 30 days later.
    var scanGap: DateInterval?

    static let thisMacOnly = ArchiveStatus(
        destination: .thisMacOnly, location: nil, availability: .notApplicable, lastPush: nil,
        lastPull: nil, lastError: nil, machines: [], hasExistingArchive: false)

    /// Availability with the app's own iCloud check applied: the core only sees a folder, the
    /// app knows whether iCloud Drive is actually on.
    func effectiveAvailability(iCloudAvailable: Bool) -> ArchiveAvailability {
        if destination == .iCloudDrive && !iCloudAvailable { return .unavailable(.iCloudDriveOff) }
        return availability
    }
}

/// The outcome of a destination change.
struct ArchiveMoveReport: Hashable, Sendable {
    /// Other Macs' files copied from the old destination.
    var copied: Int = 0
    /// Files still iCloud placeholders after the wait; copied later, once downloaded.
    var awaitingDownload: Int = 0
}

extension ArchiveStatus {
    /// "N files from other Macs are still downloading from iCloud."
    static func stillDownloadingText(_ count: Int) -> String {
        count == 1
            ? "1 file from another Mac is still downloading from iCloud."
            : "\(count) files from other Macs are still downloading from iCloud."
    }
}

struct ArchivePushReport: Hashable, Sendable {
    var filesWritten: Int
    var finishedAt: Date
}

struct ArchivePullReport: Hashable, Sendable {
    var importedEvents: Int
    var machines: Int
    var finishedAt: Date
    /// Snapshots that are iCloud placeholders; their download was requested and the next pull
    /// imports them.
    var notDownloaded: Int = 0
}

/// Errors the archive calls can throw. The real provider maps core errors onto these.
enum ArchiveError: LocalizedError, Equatable, Sendable {
    case destinationUnavailable(ArchiveUnavailableReason)
    case unsupportedDestination
    case noArchive

    var errorDescription: String? {
        switch self {
        case .destinationUnavailable(let reason): "Couldn't reach the archive. \(reason.explanation)"
        case .unsupportedDestination: "That destination isn't available yet."
        case .noArchive: "There's no AgentBar archive at this destination."
        }
    }
}

// MARK: - iCloud Drive availability

/// Whether iCloud Drive is on, behind a seam so tests (and mock scenarios) don't depend on the
/// machine. Only ever *reads* the filesystem.
struct ICloudDriveCheck: Sendable {
    let isAvailable: @Sendable () -> Bool

    /// `~/Library/Mobile Documents/com~apple~CloudDocs`, the iCloud Drive root (a stand-in
    /// folder under `-AgentBarDataDir` in development runs; see `AppPaths`).
    static var driveRoot: URL { AppPaths.current.iCloudDriveRoot }

    /// `iCloud Drive/AgentBar/`, the archive folder (SPEC §4.1).
    static var archiveDirectory: URL { driveRoot.appending(path: "AgentBar", directoryHint: .isDirectory) }

    /// The real check. `ubiquityIdentityToken` needs an iCloud entitlement this non-sandboxed
    /// build doesn't have, so it's only a positive signal; the drive folder existing is the
    /// main one.
    static let system = ICloudDriveCheck {
        if !AppPaths.current.isRelocated, FileManager.default.ubiquityIdentityToken != nil { return true }
        var isDirectory: ObjCBool = false
        return FileManager.default.fileExists(atPath: driveRoot.path, isDirectory: &isDirectory) && isDirectory.boolValue
    }

    static func fixed(_ available: Bool) -> ICloudDriveCheck { ICloudDriveCheck { available } }

    /// `-AgentBarICloud on|off` overrides the check (debug and screenshots); otherwise `fallback`.
    static func fromEnvironment(fallback: ICloudDriveCheck) -> ICloudDriveCheck {
        switch UserDefaults.standard.string(forKey: "AgentBarICloud") {
        case "on": .fixed(true)
        case "off": .fixed(false)
        default: fallback
        }
    }
}

// MARK: - iCloud downloads

/// Asks iCloud Drive to download placeholder files ("Optimize Mac Storage"), behind a seam so
/// tests never touch iCloud. Used before switching away from iCloud Drive (so other Macs'
/// history can be copied) and for snapshots a pull couldn't read yet.
struct ICloudDownloads: Sendable {
    /// Requests the download of these absolute paths. Returns `false` if none of them can be
    /// downloaded (not in iCloud Drive, or a relocated development run), so waiting is pointless.
    let request: @Sendable ([String]) -> Bool
    /// How long a destination change waits for the requested files.
    var timeout: Duration = .seconds(45)
    /// How often it checks whether they have arrived.
    var pollInterval: Duration = .seconds(1)

    /// `FileManager.startDownloadingUbiquitousItem`. Does nothing in a relocated run: its
    /// stand-in iCloud Drive folder isn't ubiquitous.
    static func system(_ paths: AppPaths) -> ICloudDownloads {
        let relocated = paths.isRelocated
        return ICloudDownloads(request: { list in
            guard !relocated else { return false }
            var requested = false
            for path in list {
                if (try? FileManager.default.startDownloadingUbiquitousItem(at: URL(fileURLWithPath: path))) != nil {
                    requested = true
                }
            }
            return requested
        })
    }
}
