import Foundation

/// The app's only view of usage data. `RustUsageProvider` adapts the UniFFI `AgentBarCore`
/// object (SPEC §7); `MockUsageProvider` backs previews, tests and `-AgentBarMock <scenario>`.
///
/// Days are local-midnight `Date`s of logical days (see `UsageModels.swift`).
///
/// ## Threading contract
///
/// - **Conformers must never block the caller.** Every requirement is `@concurrent`, so it runs
///   on the global executor rather than on the caller's actor, even under
///   `NonisolatedNonsendingByDefault`. A call from `@MainActor` code therefore never runs core
///   work on the main thread.
/// - A conformer wrapping a *synchronous* core (the UniFFI object makes blocking 10–250 ms calls,
///   longer during ingest) must not run that work on the cooperative pool either: blocking a
///   pool thread starves every other task. Hop to a dedicated thread with `BlockingCoreExecutor`
///   (a serial `DispatchQueue` behind a checked continuation), e.g.
///
///   ```swift
///   final class RustUsageProvider: UsageProvider {
///       private let core: AgentBarCore
///       private let executor = BlockingCoreExecutor(label: "com.kurtbuilds.AgentBar.core")
///
///       @concurrent func summary(_ query: UsageQuery) async throws -> UsageSummary {
///           try await executor.run { [core] in UsageSummary(core.summary(filter: Filter(query))) }
///       }
///   }
///   ```
/// - Conformers should honor cancellation (throw `CancellationError`) at their suspension
///   points. The app cancels superseded loads and discards their results either way.
protocol UsageProvider: Sendable {
    // MARK: Queries (mirror the core's query functions)

    /// The ring for "now", computed in `unit`, for one source or (`source == nil`) Overall.
    /// The core's `gauge()` takes the same `Filter` as the other queries.
    @concurrent func gauge(unit: DisplayUnit, source: SourceID?) async throws -> GaugeState
    @concurrent func summary(_ query: UsageQuery) async throws -> UsageSummary
    /// One point per logical day in the range (days without usage may be omitted).
    @concurrent func daily(_ query: UsageQuery) async throws -> [UsageDay]
    /// One point per ISO week, with a per-source split.
    @concurrent func weekly(_ query: UsageQuery) async throws -> [UsageWeek]
    /// Seven points, Monday first, averaged over active days.
    @concurrent func weekdayAverages(_ query: UsageQuery) async throws -> [WeekdayAverage]
    /// One cell per day in the range; levels are computed for `unit`.
    @concurrent func heatmap(_ query: UsageQuery, unit: DisplayUnit) async throws -> [HeatmapCell]
    @concurrent func projects(_ query: UsageQuery) async throws -> [ProjectUsage]

    // MARK: Sources (SPEC §9.5)

    /// Sources as currently stored (enabled flags, names, archive counts).
    @concurrent func sources() async throws -> [SourceStatus]
    /// Rescans the filesystem for source roots (paths, file counts, date ranges) without ingesting.
    @concurrent func detectedSources() async throws -> [SourceStatus]
    @concurrent func setSourceEnabled(_ source: SourceID, enabled: Bool) async throws
    @concurrent func renameSource(_ source: SourceID, to name: String) async throws
    /// Removes a source's archived events. Irreversible for logs that no longer exist.
    @concurrent func deleteSourceData(_ source: SourceID) async throws

    // MARK: Ingest and settings

    /// Incremental ingest of all enabled sources.
    @discardableResult
    @concurrent func refresh() async throws -> RefreshReport
    /// Settings persisted by the core (including whether onboarding finished).
    @concurrent func settings() async throws -> AppSettings
    @concurrent func updateSettings(_ settings: AppSettings) async throws
    /// Applies a downloaded models.dev `api.json` (SPEC §5): merged over the current prices
    /// (models that disappeared keep their price), costs recomputed. Records the refresh time.
    /// Returns whether any price changed. Invalid data throws and changes nothing.
    @discardableResult
    @concurrent func applyModelsDev(_ json: Data) async throws -> Bool

    // MARK: Archive (SPEC §4.1, §9.6)

    /// Destination, health (last push/pull, last error), the Macs found in the archive and the
    /// last two ingest times. Cheap: reads `setting` plus a listing of the destination.
    @concurrent func archiveStatus() async throws -> ArchiveStatus
    /// Looks at a destination without choosing it or writing anything: is it reachable, and does
    /// it already hold an archive (for the restore offer)?
    @concurrent func probeArchiveDestination(_ destination: ArchiveDestination) async throws -> ArchiveProbe
    /// Switches the destination. When moving from one archive to another the core first copies
    /// the existing archive files to the new place, then switches and pushes. An archive already
    /// at the new place is merged on the next pull. Throws `ArchiveError.unsupportedDestination`
    /// for `.webService` and `.destinationUnavailable` if the new place can't be written.
    ///
    /// Other Macs' files in the old destination that are iCloud placeholders are downloaded
    /// first, waiting a bounded time; `progress` gets the number still downloading. Any that
    /// haven't arrived are remembered and copied by a later pull (`filesAwaitingCopy`). Nothing
    /// is ever removed from the old destination.
    @discardableResult
    @concurrent func setArchiveDestination(
        _ destination: ArchiveDestination, progress: @escaping @Sendable (Int) -> Void
    ) async throws -> ArchiveMoveReport
    /// Pushes this Mac's changed months now ("Back up now").
    @discardableResult
    @concurrent func backUpNow() async throws -> ArchivePushReport
    /// The automatic push (after an ingest that changed rows, and at quit): like `backUpNow`,
    /// but returns `nil` instead of waiting when another process (the CLI) is ingesting, so
    /// the caller retries later.
    @concurrent func backUpInBackground() async throws -> ArchivePushReport?
    /// Imports other machines' snapshots. On an empty local DB this is the restore (SPEC §4.1
    /// Restore); afterwards it's the hourly pull. Re-importing is harmless.
    @discardableResult
    @concurrent func pullArchive() async throws -> ArchivePullReport
}

extension UsageProvider {
    @concurrent func backUpInBackground() async throws -> ArchivePushReport? { try await backUpNow() }

    @discardableResult
    @concurrent func setArchiveDestination(_ destination: ArchiveDestination) async throws -> ArchiveMoveReport {
        try await setArchiveDestination(destination, progress: { _ in })
    }
}

/// Runs blocking work (synchronous Rust/UniFFI calls) on a dedicated dispatch queue and suspends
/// the calling task until it finishes, so neither the main thread nor the cooperative pool blocks.
///
/// A serial executor keeps work in submission order; a `concurrent` one runs independent calls
/// side by side. `RustUsageProvider` uses one of each: queries go to a concurrent executor (the
/// core's reader pool never waits for the writer) and writes to a serial one, so a long ingest
/// never delays a query.
///
/// Cancellation is checked before the work starts. Work already running on the queue can't be
/// interrupted; its result is simply discarded by callers that were cancelled meanwhile.
final class BlockingCoreExecutor: Sendable {
    private let queue: DispatchQueue

    init(label: String, qos: DispatchQoS = .userInitiated, concurrent: Bool = false) {
        queue = DispatchQueue(label: label, qos: qos, attributes: concurrent ? .concurrent : [])
    }

    func run<T: Sendable>(_ work: @escaping @Sendable () throws -> T) async throws -> T {
        try Task.checkCancellation()
        return try await withCheckedThrowingContinuation { continuation in
            queue.async {
                continuation.resume(with: Result { try work() })
            }
        }
    }
}
