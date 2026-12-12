import Foundation

/// A window notice about iCloud sync and history health. Pure value: which notices
/// apply is decided by `active(status:enabled:account:now:)`, dismissal by `AppModel`.
///
/// Each notice's `id` names the *condition*, not just the kind: a dismissed notice stays hidden
/// while its condition lasts and comes back when the condition changes (the account changes
/// state, a newer upload goes stale, a new scan gap appears).
enum SyncNotice: Hashable, Sendable, Identifiable {
    /// Sync is on but the iCloud account can't be used.
    case iCloudUnavailable(ICloudAccount)
    /// This Mac has changes and its last successful upload is 7+ days old.
    case uploadStale(lastUpload: Date)
    /// Sync is off: the history exists only on this Mac.
    case syncOff
    /// AgentBar didn't scan for 25+ days; Claude Code may have deleted logs it never read.
    case scanGap(DateInterval)

    static let staleUploadAfter: TimeInterval = 7 * 86_400
    static let scanGapAfter: TimeInterval = 25 * 86_400

    var id: String {
        switch self {
        case .iCloudUnavailable(let account): "icloud:\(account)"
        case .uploadStale(let last): "stale:\(Int(last.timeIntervalSince1970))"
        case .syncOff: "sync-off"
        case .scanGap(let gap): "scan-gap:\(Int(gap.start.timeIntervalSince1970))"
        }
    }

    /// The notices that apply, most urgent first. `status == nil` (not loaded yet) shows none.
    /// A build that can't use iCloud (`.unsupported`) shows no sync notices at all.
    static func active(status: SyncStatus?, enabled: Bool, account: ICloudAccount, now: Date) -> [SyncNotice] {
        guard let status else { return [] }
        var out: [SyncNotice] = []
        if account != .unsupported {
            if !enabled {
                out.append(.syncOff)
            } else {
                switch account {
                case .noAccount, .restricted, .temporarilyUnavailable:
                    out.append(.iCloudUnavailable(account))
                default:
                    // An unusable account already explains a stale upload; don't show both.
                    if status.pendingRollups > 0, let last = status.lastUpload,
                       now.timeIntervalSince(last) >= staleUploadAfter {
                        out.append(.uploadStale(lastUpload: last))
                    }
                }
            }
        }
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
