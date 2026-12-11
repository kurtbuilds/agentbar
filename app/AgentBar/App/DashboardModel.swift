import Foundation
import Observation

/// Which year the heatmap shows.
enum HeatmapSpan: Hashable, Identifiable, Sendable {
    case trailing365
    case year(Int)

    var id: String {
        switch self {
        case .trailing365: "trailing"
        case .year(let y): String(y)
        }
    }

    var title: String {
        switch self {
        case .trailing365: "Last 365 Days"
        case .year(let y): String(y)
        }
    }

    /// Inclusive day range; a year never extends past `today`.
    func dayRange(today: Date, calendar: Calendar) -> (since: Date, until: Date) {
        switch self {
        case .trailing365:
            return (calendar.date(byAdding: .day, value: -364, to: today) ?? today, today)
        case .year(let y):
            guard let start = calendar.date(from: DateComponents(year: y, month: 1, day: 1)),
                  let end = calendar.date(from: DateComponents(year: y, month: 12, day: 31))
            else { return (today, today) }
            return (min(start, today), min(end, today))
        }
    }
}

/// Everything that determines what the dashboard shows. One snapshot is loaded per key.
struct DashboardKey: Hashable, Sendable {
    var selection: SidebarItem
    var unit: DisplayUnit
    var range: UsageRange
    var weeklyAllHistory: Bool
    var heatmapSpan: HeatmapSpan
    /// The logical day every query is relative to.
    var today: Date
}

/// All data the dashboard renders, loaded together for one `DashboardKey`.
/// Views read only from this; they never query the provider.
struct DashboardSnapshot: Sendable {
    var key: DashboardKey
    var summary: UsageSummary
    /// The gauge for the selection (Overall or one source), in `key.unit`. Sanitized.
    var gauge: GaugeState
    var weekday: [WeekdayAverage]
    var weekly: [UsageWeek]
    var heatmap: HeatmapLayout
    var projects: [ProjectUsage]

    var unit: DisplayUnit { key.unit }
    var source: SourceID? { key.selection.source }
    /// Monday-first index of the logical today.
    var todayWeekday: Int { DashboardModel.calendar.mondayFirstWeekday(of: key.today) }
}

/// Loads dashboard snapshots off the main actor and publishes only the one for the current key.
///
/// - One structured task per load; a new key or an invalidation cancels the previous load.
/// - Results are assigned only if the task wasn't cancelled and its generation is still current,
///   so a slow, superseded load can never overwrite a newer one.
/// - When the selection or the logical day changes, the old snapshot is cleared immediately: the
///   wrong source's (or day's) numbers never show under the new title. Other key changes (unit,
///   range, span) keep the previous snapshot on screen until the new one arrives; every view
///   formats with the snapshot's own `key.unit`, so labels and numbers always agree.
/// - Sections whose inputs didn't change are reused from the previous snapshot unless the data
///   was invalidated.
@MainActor
@Observable
final class DashboardModel {
    nonisolated static let calendar: Calendar = {
        var c = Calendar(identifier: .gregorian)
        c.firstWeekday = 2  // Monday
        c.timeZone = .current
        c.locale = .current
        return c
    }()

    private let provider: any UsageProvider
    /// Supplies the Overall gauge `AppModel` already loaded, so Overall doesn't compute it twice.
    @ObservationIgnored var overallGauge: (@MainActor () -> GaugeState?)?

    /// The requested key.
    private(set) var key: DashboardKey?
    /// What views render. Its `key.selection` and `key.today` always match `key`'s.
    private(set) var snapshot: DashboardSnapshot?
    private(set) var isLoading = false
    private(set) var error: String?

    /// Loads run only while the main window is open; requests made meanwhile are deferred.
    var isActive = false {
        didSet { if isActive && needsLoad { startLoad() } }
    }

    @ObservationIgnored private var loadTask: Task<Void, Never>?
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var needsLoad = false
    /// False after `invalidate()` until a fresh snapshot lands; stale sections can't be reused.
    @ObservationIgnored private var cacheValid = true

    init(provider: any UsageProvider) {
        self.provider = provider
    }

    /// Shows the dashboard for `newKey`, loading it if needed.
    func request(_ newKey: DashboardKey) {
        guard newKey != key || needsLoad else { return }
        if let s = snapshot, s.key.selection != newKey.selection || s.key.today != newKey.today {
            snapshot = nil
        }
        key = newKey
        needsLoad = true
        if isActive { startLoad() }
    }

    /// The underlying data changed (ingest, source toggles, settings); reload the current key.
    func invalidate() {
        cacheValid = false
        needsLoad = true
        if isActive { startLoad() }
    }

    /// Waits for the in-flight load, if any (tests and previews).
    func waitUntilLoaded() async {
        while let task = loadTask {
            await task.value
            if loadTask == task { break }
        }
    }

    private func startLoad() {
        guard let key else { return }
        loadTask?.cancel()
        generation += 1
        let gen = generation
        needsLoad = false
        isLoading = true
        let previous = cacheValid ? snapshot : nil
        let overall = key.selection == .overall ? overallGauge?() : nil
        let provider = self.provider
        loadTask = Task {
            do {
                let next = try await Self.load(key, provider: provider, previous: previous, overallGauge: overall)
                // Drop results from a load that was superseded while it ran.
                guard !Task.isCancelled, gen == generation else { return }
                snapshot = next
                cacheValid = true
                error = nil
                isLoading = false
            } catch {
                guard !Task.isCancelled, gen == generation, !(error is CancellationError) else { return }
                self.error = error.localizedDescription
                isLoading = false
            }
        }
    }

    /// Fetches every section for `key` concurrently, reusing sections of `previous` whose inputs
    /// are unchanged. Runs off the main actor (including the heatmap layout).
    @concurrent
    private static func load(
        _ key: DashboardKey, provider: any UsageProvider, previous: DashboardSnapshot?, overallGauge: GaugeState?
    ) async throws -> DashboardSnapshot {
        let source = key.selection.source
        let today = key.today
        let calendar = Self.calendar
        // A section can be reused only for the same selection and day (guaranteed by `request`).
        let prev = previous.flatMap { $0.key.selection == key.selection && $0.key.today == today ? $0 : nil }

        let rangeQuery = UsageQuery(range: key.range.dayRange(today: today, calendar: calendar), source: source)
        let weeklyRange = DayRange(
            since: key.weeklyAllHistory ? nil : calendar.date(byAdding: .weekOfYear, value: -51, to: today),
            until: nil)
        let heat = key.heatmapSpan.dayRange(today: today, calendar: calendar)

        let cachedGauge: GaugeState? = {
            if let prev, prev.key.unit == key.unit { return prev.gauge }
            if let g = overallGauge, g.unit == key.unit, g.day == today { return g }
            return nil
        }()

        async let summary = reuse(prev?.summary) {
            try await provider.summary(UsageQuery(source: source))
        }
        async let gauge = reuse(cachedGauge) {
            try await provider.gauge(unit: key.unit, source: source).sanitized()
        }
        async let weekday = reuse(prev?.key.range == key.range ? prev?.weekday : nil) {
            try await provider.weekdayAverages(rangeQuery)
        }
        async let weekly = reuse(prev?.key.weeklyAllHistory == key.weeklyAllHistory ? prev?.weekly : nil) {
            try await provider.weekly(UsageQuery(range: weeklyRange, source: source))
        }
        async let projects = reuse(prev?.key.range == key.range ? prev?.projects : nil) {
            try await provider.projects(rangeQuery)
        }
        let heatmapReusable = prev?.key.heatmapSpan == key.heatmapSpan && prev?.key.unit == key.unit
        async let heatmap = reuse(heatmapReusable ? prev?.heatmap : nil) {
            let cells = try await provider.heatmap(
                UsageQuery(range: DayRange(since: heat.since, until: heat.until), source: source), unit: key.unit)
            return HeatmapLayout(cells: cells, since: heat.since, until: heat.until, unit: key.unit, calendar: calendar)
        }

        let snapshot = try await DashboardSnapshot(
            key: key, summary: summary, gauge: gauge, weekday: weekday, weekly: weekly,
            heatmap: heatmap, projects: projects)
        try Task.checkCancellation()
        return snapshot
    }

    @concurrent
    private static func reuse<T: Sendable>(
        _ cached: T?, _ fetch: @Sendable () async throws -> T
    ) async throws -> T {
        if let cached { return cached }
        return try await fetch()
    }
}
