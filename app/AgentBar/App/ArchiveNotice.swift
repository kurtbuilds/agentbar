import Foundation

/// A window notice about the archive's health (SPEC §9.6). Pure value: which notices apply is
/// decided by `active(status:iCloudAvailable:now:)`, dismissal by `AppModel`.
///
/// Each notice's `id` names the *condition*, not just the kind: a dismissed notice stays hidden
/// while its condition lasts and comes back when the condition changes (another destination
/// becomes unreachable, a newer backup goes stale, a new scan gap appears).
enum ArchiveNotice: Hashable, Sendable, Identifiable {
    /// iCloud signed out, folder missing or read-only.
    case destinationUnavailable(ArchiveDestination, ArchiveUnavailableReason)
    /// The last successful push is 7+ days old.
    case backupStale(lastPush: Date)
    /// "Only on this Mac" is selected.
    case localOnly
    /// AgentBar didn't scan for 25+ days; Claude Code may have deleted logs it never read.
    case scanGap(DateInterval)

    static let staleBackupAfter: TimeInterval = 7 * 86_400
    static let scanGapAfter: TimeInterval = 25 * 86_400

    var id: String {
        switch self {
        case .destinationUnavailable(let destination, let reason):
            "unavailable:\(destination.key):\(Self.key(reason))"
        case .backupStale(let lastPush):
            "stale:\(Int(lastPush.timeIntervalSince1970))"
        case .localOnly:
            "local-only"
        case .scanGap(let gap):
            "scan-gap:\(Int(gap.start.timeIntervalSince1970))"
        }
    }

    private static func key(_ reason: ArchiveUnavailableReason) -> String {
        switch reason {
        case .iCloudDriveOff: "icloud-off"
        case .folderMissing: "missing"
        case .readOnly: "read-only"
        case .other: "other"
        }
    }

    /// The notices that apply, most urgent first. `status == nil` (not loaded yet) shows none.
    static func active(status: ArchiveStatus?, iCloudAvailable: Bool, now: Date) -> [ArchiveNotice] {
        guard let status else { return [] }
        var out: [ArchiveNotice] = []
        switch status.effectiveAvailability(iCloudAvailable: iCloudAvailable) {
        case .unavailable(let reason):
            out.append(.destinationUnavailable(status.destination, reason))
        case .available:
            // An unreachable destination already explains a stale backup; don't show both.
            if let last = status.lastPush, now.timeIntervalSince(last) >= staleBackupAfter {
                out.append(.backupStale(lastPush: last))
            }
        case .notApplicable:
            break
        }
        if status.destination == .thisMacOnly { out.append(.localOnly) }
        if let gap = status.scanGap, gap.duration >= scanGapAfter {
            out.append(.scanGap(gap))
        } else if let last = status.lastScan, now.timeIntervalSince(last) >= scanGapAfter {
            // Not scanned yet since the gap (e.g. the launch ingest is still running). Same `id`
            // as the recorded gap that follows, so a dismissal carries over.
            out.append(.scanGap(DateInterval(start: last, end: now)))
        }
        return out
    }

    /// Whole days, for messages.
    static func days(_ interval: TimeInterval) -> Int { Int(interval / 86_400) }
}
