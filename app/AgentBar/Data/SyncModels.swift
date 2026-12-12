import Foundation

// App-native mirrors of the core's sync bookkeeping. The data itself lives in
// the user's private CloudKit database as hourly rollups (see `CloudSync`); the core records what
// was sent and keeps the other Macs' rollups.

/// Another Mac whose usage arrived through iCloud.
struct SyncedMac: Hashable, Sendable, Identifiable {
    /// The Mac's random `machine_id`.
    var id: String
    /// From its machine record; "Unknown Mac" until that arrives.
    var name: String
    /// When it last updated its machine record.
    var lastSeen: Date?
    /// Logical-day range covered by its rollups.
    var firstDay: Date?
    var lastDay: Date?
    var events: Int
}

/// Sync health as recorded by the core, plus the other Macs.
struct SyncStatus: Hashable, Sendable {
    /// Last successful upload / download.
    var lastUpload: Date?
    var lastDownload: Date?
    /// The last sync error, if the most recent attempt failed.
    var lastError: String?
    /// Hourly rollups of this Mac changed since they were last uploaded.
    var pendingRollups: Int = 0
    var otherMacs: [SyncedMac] = []
    /// The most recent ingest of local logs.
    var lastScan: Date?
    /// The most recent stretch of 25+ days without an ingest: AgentBar wasn't
    /// running while Claude Code may have deleted transcripts it never read. The core records it
    /// when an ingest ends such a gap and forgets it 30 days later.
    var scanGap: DateInterval?

    static let empty = SyncStatus()
}

/// The iCloud account, as CloudKit reports it.
enum ICloudAccount: Hashable, Sendable {
    case available
    /// Not signed in to iCloud.
    case noAccount
    /// Parental controls or a device profile block iCloud.
    case restricted
    /// Signed in, but iCloud isn't ready (e.g. the account needs attention).
    case temporarilyUnavailable
    /// Not checked yet, or the check failed.
    case unknown
    /// This build can't use iCloud (no iCloud entitlement, a development run with a relocated
    /// data folder, tests and previews).
    case unsupported

    var isAvailable: Bool { self == .available }

    var explanation: String {
        switch self {
        case .available: "Signed in to iCloud."
        case .noAccount: "You're not signed in to iCloud. Sign in in System Settings › Apple Account."
        case .restricted: "iCloud is restricted on this Mac."
        case .temporarilyUnavailable: "iCloud isn't available right now. Check System Settings › Apple Account."
        case .unknown: "Checking iCloud…"
        case .unsupported: "This build of AgentBar can't use iCloud."
        }
    }
}
