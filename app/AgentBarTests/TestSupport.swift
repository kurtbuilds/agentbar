import Foundation
import os
@testable import AgentBar

/// A mutable "now" shared with `MockUsageProvider`.
final class TestClock: Sendable {
    private let state: OSAllocatedUnfairLock<Date>
    init(_ date: Date = Date()) { state = OSAllocatedUnfairLock(initialState: date) }
    var now: Date { state.withLock { $0 } }
    func advance(days: Int) { state.withLock { $0 = $0.addingTimeInterval(Double(days) * 86_400) } }
}

/// Wraps the zero-latency mock with scripted delays per source, cancellation tracking, call
/// counters and injectable failures.
actor ScriptedProvider: UsageProvider {
    let base: MockUsageProvider

    /// Delay before each query for a source (`nil` key = Overall).
    private var delays: [SourceID?: Duration] = [:]
    private(set) var cancelledQueries: [SourceID?] = []
    private(set) var refreshCount = 0
    private var refreshDelay: Duration = .zero
    private(set) var settingsWrites: [AppSettings] = []
    private var failSettingsWrites = false
    private var poisonGauge = false

    init(scenario: MockScenario = .normal, clock: TestClock? = nil, iCloud: ICloudDriveCheck = .fixed(true)) {
        if let clock {
            base = MockUsageProvider(
                scenario: scenario, now: { clock.now }, latency: .zero, ingestLatency: .zero, iCloud: iCloud)
        } else {
            base = MockUsageProvider(scenario: scenario, latency: .zero, ingestLatency: .zero, iCloud: iCloud)
        }
    }

    func setDelay(_ d: Duration, for source: SourceID?) { delays[source] = d }
    func setRefreshDelay(_ d: Duration) { refreshDelay = d }
    func setFailSettingsWrites(_ fail: Bool) { failSettingsWrites = fail }
    /// Make `gauge` return NaN / infinite numbers, like a buggy core might.
    func setPoisonGauge(_ on: Bool) { poisonGauge = on }

    private func wait(_ source: SourceID?) async throws {
        guard let d = delays[source] else { return }
        do {
            try await Task.sleep(for: d)
        } catch {
            cancelledQueries.append(source)
            throw error
        }
    }

    func gauge(unit: DisplayUnit, source: SourceID?) async throws -> GaugeState {
        try await wait(source)
        var g = try await base.gauge(unit: unit, source: source)
        if poisonGauge {
            g.fill = .nan
            g.today = -.infinity
            g.baseline = .infinity
        }
        return g
    }

    func summary(_ query: UsageQuery) async throws -> UsageSummary {
        try await wait(query.source)
        return try await base.summary(query)
    }

    func daily(_ query: UsageQuery) async throws -> [UsageDay] {
        try await wait(query.source)
        return try await base.daily(query)
    }

    func weekly(_ query: UsageQuery) async throws -> [UsageWeek] {
        try await wait(query.source)
        return try await base.weekly(query)
    }

    func weekdayAverages(_ query: UsageQuery) async throws -> [WeekdayAverage] {
        try await wait(query.source)
        return try await base.weekdayAverages(query)
    }

    func heatmap(_ query: UsageQuery, unit: DisplayUnit) async throws -> [HeatmapCell] {
        try await wait(query.source)
        return try await base.heatmap(query, unit: unit)
    }

    func projects(_ query: UsageQuery) async throws -> [ProjectUsage] {
        try await wait(query.source)
        return try await base.projects(query)
    }

    func sources() async throws -> [SourceStatus] { try await base.sources() }
    func detectedSources() async throws -> [SourceStatus] { try await base.detectedSources() }
    func setSourceEnabled(_ source: SourceID, enabled: Bool) async throws {
        try await base.setSourceEnabled(source, enabled: enabled)
    }
    func renameSource(_ source: SourceID, to name: String) async throws { try await base.renameSource(source, to: name) }
    func deleteSourceData(_ source: SourceID) async throws { try await base.deleteSourceData(source) }

    func refresh() async throws -> RefreshReport {
        refreshCount += 1
        archiveCalls.append("refresh")
        if refreshDelay > .zero { try await Task.sleep(for: refreshDelay) }
        return try await base.refresh()
    }

    func settings() async throws -> AppSettings { try await base.settings() }
    func applyModelsDev(_ json: Data) async throws -> Bool {
        archiveCalls.append("prices")
        return try await base.applyModelsDev(json)
    }

    struct WriteFailed: Error {}

    func updateSettings(_ settings: AppSettings) async throws {
        // Yield so writes issued back to back would interleave if they weren't serialized.
        try await Task.sleep(for: .milliseconds(Int.random(in: 1...15)))
        if failSettingsWrites { throw WriteFailed() }
        settingsWrites.append(settings)
        try await base.updateSettings(settings)
    }

    // Archive: forwarded, with a call log for ordering tests.
    private(set) var archiveCalls: [String] = []

    func archiveStatus() async throws -> ArchiveStatus { try await base.archiveStatus() }
    func probeArchiveDestination(_ destination: ArchiveDestination) async throws -> ArchiveProbe {
        try await base.probeArchiveDestination(destination)
    }
    func setArchiveDestination(
        _ destination: ArchiveDestination, progress: @escaping @Sendable (Int) -> Void
    ) async throws -> ArchiveMoveReport {
        archiveCalls.append("set:\(destination.key)")
        return try await base.setArchiveDestination(destination, progress: progress)
    }
    func backUpNow() async throws -> ArchivePushReport {
        archiveCalls.append("push")
        return try await base.backUpNow()
    }
    func pullArchive() async throws -> ArchivePullReport {
        archiveCalls.append("pull")
        return try await base.pullArchive()
    }
}

@MainActor
func makeModel(_ provider: any UsageProvider, iCloud: ICloudDriveCheck = .fixed(true), defaults: UserDefaults? = nil) -> AppModel {
    let defaults = defaults ?? UserDefaults(suiteName: "AgentBarTests-\(UUID().uuidString)")!
    return AppModel(
        provider: provider, defaults: defaults, loginItem: LoginItemController(registersOnFirstLaunch: false),
        iCloud: iCloud)
}

func logicalToday() -> Date {
    Calendar.current.startOfDay(for: Date().addingTimeInterval(-4 * 3600))
}

func dashboardKey(
    _ selection: SidebarItem, unit: DisplayUnit = .cost, range: UsageRange = .threeMonths, today: Date = logicalToday()
) -> DashboardKey {
    DashboardKey(
        selection: selection, unit: unit, range: range, weeklyAllHistory: false, heatmapSpan: .trailing365, today: today)
}
