import Foundation

/// The app's only view of usage data. `MockUsageProvider` implements it today; the integration
/// phase adds a `RustUsageProvider` that adapts the UniFFI `AgentBarCore` object (SPEC §7).
///
/// All methods are async so the real implementation can run its synchronous Rust calls off the
/// main actor. Days are local-midnight `Date`s of logical days (see `UsageModels.swift`).
protocol UsageProvider: Sendable {
    // MARK: Queries (mirror the core's query functions)

    /// The menu bar ring for "now", computed in `unit`.
    func gauge(unit: DisplayUnit) async throws -> GaugeState
    func summary(_ query: UsageQuery) async throws -> UsageSummary
    /// One point per logical day in the range (days without usage may be omitted).
    func daily(_ query: UsageQuery) async throws -> [UsageDay]
    /// One point per ISO week, with a per-source split.
    func weekly(_ query: UsageQuery) async throws -> [UsageWeek]
    /// Seven points, Monday first, averaged over active days.
    func weekdayAverages(_ query: UsageQuery) async throws -> [WeekdayAverage]
    /// One cell per day in the range; levels are computed for `unit`.
    func heatmap(_ query: UsageQuery, unit: DisplayUnit) async throws -> [HeatmapCell]
    func projects(_ query: UsageQuery) async throws -> [ProjectUsage]

    // MARK: Sources (SPEC §9.5)

    /// Sources as currently stored (enabled flags, names, archive counts).
    func sources() async throws -> [SourceStatus]
    /// Rescans the filesystem for source roots (paths, file counts, date ranges) without ingesting.
    func detectedSources() async throws -> [SourceStatus]
    func setSourceEnabled(_ source: SourceID, enabled: Bool) async throws
    func renameSource(_ source: SourceID, to name: String) async throws
    /// Removes a source's archived events. Irreversible for logs that no longer exist.
    func deleteSourceData(_ source: SourceID) async throws

    // MARK: Ingest and settings

    /// Incremental ingest of all enabled sources.
    @discardableResult
    func refresh() async throws -> RefreshReport
    func settings() async throws -> AppSettings
    func updateSettings(_ settings: AppSettings) async throws
}
