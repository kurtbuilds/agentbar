import Foundation
import Observation

/// A sidebar row.
enum SidebarItem: Hashable, Sendable {
    case overall
    case source(SourceID)

    var source: SourceID? {
        if case .source(let s) = self { return s }
        return nil
    }
}

/// The range used by range-dependent sections (day of week, projects).
enum UsageRange: String, CaseIterable, Identifiable, Sendable {
    case fourWeeks
    case threeMonths
    case year
    case all

    var id: String { rawValue }

    var title: String {
        switch self {
        case .fourWeeks: "Last 4 Weeks"
        case .threeMonths: "Last 3 Months"
        case .year: "Last Year"
        case .all: "All Time"
        }
    }

    var shortTitle: String {
        switch self {
        case .fourWeeks: "4w"
        case .threeMonths: "3m"
        case .year: "1y"
        case .all: "All"
        }
    }

    /// Inclusive day range ending today (excluding nothing; the gauge does its own exclusions).
    func dayRange(today: Date, calendar: Calendar = .current) -> DayRange {
        let since: Date? = switch self {
        case .fourWeeks: calendar.date(byAdding: .day, value: -27, to: today)
        case .threeMonths: calendar.date(byAdding: .month, value: -3, to: today)
        case .year: calendar.date(byAdding: .year, value: -1, to: today)
        case .all: nil
        }
        return DayRange(since: since, until: nil)
    }
}

/// Why cached state must be reloaded. Each reason reloads what it can affect.
enum InvalidationReason: Sendable, Equatable {
    /// An ingest (or a deletion) changed stored usage.
    case dataChanged
    /// The logical day rolled over (detected by the minute timer).
    case dayChanged
    /// A setting that shapes the data changed (the rollover hour moves day boundaries).
    case settingsChanged
    /// A source was enabled, disabled or renamed.
    case sourcesChanged
}

/// App-wide state shared by the status item and every window.
///
/// ## Where state lives
/// - **Core (provider) settings** – rollover hour, pricing, `onboardingCompleted`, source flags.
///   Persisted in the DB so the CLI and the app agree; `settings` mirrors them.
/// - **Launch at login** – `SMAppService` status only (`loginItem`).
/// - **View preferences** – unit, range and weekly span. Pure UI state, kept in `UserDefaults`.
///
/// ## Data loading
/// Views never call the provider. `AppModel` loads global state (gauge, sources, badges) and
/// `dashboard` loads one snapshot per `DashboardKey`. Every load is a single task that is
/// cancelled and replaced by the next, and results are dropped if they were superseded.
@MainActor
@Observable
final class AppModel {
    let provider: any UsageProvider
    let dashboard: DashboardModel
    let loginItem: LoginItemController

    // MARK: View preferences (UserDefaults)

    /// Global `$ | Tokens` toggle.
    var unit: DisplayUnit {
        didSet {
            guard unit != oldValue else { return }
            defaults.set(unit.rawValue, forKey: Keys.unit)
            startGaugeLoad()
            syncDashboard()
        }
    }

    /// Range for range-dependent sections.
    var range: UsageRange {
        didSet {
            defaults.set(range.rawValue, forKey: Keys.range)
            syncDashboard()
        }
    }

    /// Weekly chart: all history instead of the past 52 weeks.
    var weeklyAllHistory: Bool {
        didSet {
            defaults.set(weeklyAllHistory, forKey: Keys.weeklyAllHistory)
            syncDashboard()
        }
    }

    var heatmapSpan: HeatmapSpan = .trailing365 {
        didSet { syncDashboard() }
    }

    var selection: SidebarItem = .overall {
        didSet { syncDashboard() }
    }

    // MARK: Provider state

    /// Core settings as shown: the last value the provider confirmed with pending writes applied.
    private(set) var settings = AppSettings()
    /// Presents the first-launch source opt-in sheet.
    var showOnboarding = false
    /// Set by the app delegate; opens the Settings window.
    @ObservationIgnored var openSettings: (() -> Void)?

    /// The Overall gauge for the status item. Sanitized.
    private(set) var gauge: GaugeState?
    private(set) var sources: [SourceStatus] = []
    /// Today's usage per enabled source, for the sidebar badges.
    private(set) var todayBySource: [SourceID: UsageAmount] = [:]
    private(set) var isRefreshing = false
    private(set) var lastRefresh: Date?
    private(set) var lastError: String?
    /// The most recent invalidation, for diagnostics and tests.
    private(set) var lastInvalidation: InvalidationReason?

    enum Keys {
        static let unit = "displayUnit"
        static let range = "usageRange"
        static let weeklyAllHistory = "weeklyAllHistory"
    }

    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private var started = false
    @ObservationIgnored private var gaugeTask: Task<Void, Never>?
    @ObservationIgnored private var sourcesTask: Task<Void, Never>?
    @ObservationIgnored private var sourcesGeneration = 0
    @ObservationIgnored private var refreshTask: Task<Void, Never>?
    @ObservationIgnored private var refreshAgain = false
    @ObservationIgnored private var writeChain: Task<Void, Never>?
    @ObservationIgnored private var confirmedSettings = AppSettings()
    @ObservationIgnored private var pendingSettings: [(id: Int, change: SettingsChange)] = []
    @ObservationIgnored private var writeCounter = 0

    typealias SettingsChange = @Sendable (inout AppSettings) -> Void

    init(provider: any UsageProvider, defaults: UserDefaults = .standard, loginItem: LoginItemController? = nil) {
        self.provider = provider
        self.defaults = defaults
        self.dashboard = DashboardModel(provider: provider)
        self.loginItem = loginItem ?? LoginItemController()
        self.unit = defaults.string(forKey: Keys.unit).flatMap(DisplayUnit.init(rawValue:)) ?? .cost
        self.range = defaults.string(forKey: Keys.range).flatMap(UsageRange.init(rawValue:)) ?? .threeMonths
        self.weeklyAllHistory = defaults.bool(forKey: Keys.weeklyAllHistory)
        // Debug: `-AgentBarSelect codex` preselects a sidebar row (for screenshots).
        if let id = defaults.string(forKey: "AgentBarSelect").flatMap(SourceID.init(rawValue:)) {
            self.selection = .source(id)
        }
        dashboard.overallGauge = { [weak self] in self?.gauge }
    }

    var enabledSources: [SourceStatus] { sources.filter(\.enabled) }

    func displayName(_ source: SourceID) -> String {
        sources.first { $0.source == source }?.displayName ?? source.defaultName
    }

    func title(for item: SidebarItem) -> String {
        switch item {
        case .overall: "Overall"
        case .source(let s): displayName(s)
        }
    }

    /// The logical day the gauge describes; falls back to the calendar day.
    var today: Date { gauge?.day ?? Calendar.current.startOfDay(for: Date()) }

    // MARK: - Lifecycle

    /// Launch: show stored data right away, then ingest (unless onboarding still has to pick
    /// sources; nothing is ingested before the user continues).
    func start(ingest: Bool = true) async {
        await loadSettings()
        showOnboarding = !settings.onboardingCompleted && !defaults.bool(forKey: "AgentBarSkipOnboarding")
        await reloadAll()
        started = true
        syncDashboard()
        if ingest && !showOnboarding { await refresh() }
    }

    /// Runs an incremental ingest, then reloads everything.
    ///
    /// Calls while an ingest is in flight are coalesced: they schedule one more pass after the
    /// current one (so e.g. a source enabled mid-ingest is picked up) and return when it ends.
    func refresh() async {
        if let refreshTask {
            refreshAgain = true
            await refreshTask.value
            return
        }
        let task = Task {
            isRefreshing = true
            repeat {
                refreshAgain = false
                do {
                    try await provider.refresh()
                    lastRefresh = Date()
                    lastError = nil
                } catch {
                    lastError = error.localizedDescription
                }
                await invalidate(.dataChanged)
            } while refreshAgain
            isRefreshing = false
            refreshTask = nil
        }
        refreshTask = task
        await task.value
    }

    /// The minute timer: reloads the gauge (time-of-day mode advances), and everything if the
    /// logical day rolled over.
    func minuteTick() async {
        await reloadGauge(detectDayChange: true)
    }

    /// Reloads whatever `reason` can affect.
    func invalidate(_ reason: InvalidationReason) async {
        lastInvalidation = reason
        switch reason {
        case .dataChanged, .settingsChanged, .sourcesChanged:
            await reloadAll()
        case .dayChanged:
            // The gauge was just reloaded and found the new day; reload the rest.
            await reloadSourcesAndBadges()
            dashboard.invalidate()
            syncDashboard()
        }
    }

    private func reloadAll() async {
        // Gauge first: Overall's dashboard reuses it.
        await reloadGauge(detectDayChange: false)
        await reloadSourcesAndBadges()
        dashboard.invalidate()
        syncDashboard()
    }

    private func syncDashboard() {
        guard started else { return }
        dashboard.request(DashboardKey(
            selection: selection, unit: unit, range: range, weeklyAllHistory: weeklyAllHistory,
            heatmapSpan: heatmapSpan, today: today))
    }

    // MARK: - Gauge

    /// Loads the Overall gauge for the current unit, replacing any load in flight. The result is
    /// tagged with its unit and dropped if the unit changed meanwhile.
    func reloadGauge(detectDayChange: Bool = true) async {
        await startGaugeLoad(detectDayChange: detectDayChange).value
    }

    @discardableResult
    private func startGaugeLoad(detectDayChange: Bool = false) -> Task<Void, Never> {
        gaugeTask?.cancel()
        let unit = self.unit
        let provider = self.provider
        let task = Task {
            do {
                let g = try await provider.gauge(unit: unit, source: nil).sanitized()
                guard !Task.isCancelled, g.unit == unit, unit == self.unit else { return }
                let previousDay = gauge?.day
                gauge = g
                if detectDayChange, let previousDay, previousDay != g.day {
                    await invalidate(.dayChanged)
                }
            } catch is CancellationError {
            } catch {
                if !Task.isCancelled { lastError = error.localizedDescription }
            }
        }
        gaugeTask = task
        return task
    }

    // MARK: - Sources

    /// Reloads source statuses and the sidebar's today badges as one cancellable load.
    func reloadSourcesAndBadges() async {
        sourcesTask?.cancel()
        sourcesGeneration += 1
        let gen = sourcesGeneration
        let provider = self.provider
        let task = Task {
            do {
                let statuses = try await provider.sources()
                guard !Task.isCancelled, gen == sourcesGeneration else { return }
                sources = statuses
                if let s = selection.source, !enabledSources.contains(where: { $0.source == s }) {
                    selection = .overall
                }
                var badges: [SourceID: UsageAmount] = [:]
                for s in statuses where s.enabled {
                    badges[s.source] = try await provider.summary(UsageQuery(source: s.source)).today
                }
                guard !Task.isCancelled, gen == sourcesGeneration else { return }
                todayBySource = badges
            } catch is CancellationError {
            } catch {
                if gen == sourcesGeneration { lastError = error.localizedDescription }
            }
        }
        sourcesTask = task
        await task.value
    }

    /// Rescans the filesystem for onboarding.
    func detectSources() async -> [SourceStatus] {
        do { return try await provider.detectedSources() } catch {
            lastError = error.localizedDescription
            return []
        }
    }

    /// Finishes onboarding: applies the chosen sources, records completion in the core, then
    /// runs the first ingest.
    func completeOnboarding(enabled: [SourceID: Bool]) async {
        for source in SourceID.allCases {
            guard let on = enabled[source] else { continue }
            await serialized { [provider] in
                do { try await provider.setSourceEnabled(source, enabled: on) } catch { self.lastError = error.localizedDescription }
            }
        }
        await updateSettings { $0.onboardingCompleted = true }
        showOnboarding = false
        await refresh()
    }

    func setSourceEnabled(_ source: SourceID, _ on: Bool) async {
        // Optimistic, so the switch doesn't snap back while the write is queued.
        if let i = sources.firstIndex(where: { $0.source == source }) {
            sources[i].enabled = on
            if on { sources[i].isNew = false }
        }
        if !on, selection == .source(source) { selection = .overall }
        let ok = await serialized { [provider] in
            do {
                try await provider.setSourceEnabled(source, enabled: on)
                return true
            } catch {
                self.lastError = error.localizedDescription
                return false
            }
        }
        // Turning a source on ingests it (coalescing with an ingest in flight). Otherwise reload,
        // which also rolls the optimistic value back if the write failed.
        if ok && on { await refresh() } else { await invalidate(.sourcesChanged) }
    }

    func renameSource(_ source: SourceID, to name: String) async {
        await serialized { [provider] in
            do { try await provider.renameSource(source, to: name) } catch { self.lastError = error.localizedDescription }
        }
        await reloadSourcesAndBadges()
    }

    func deleteSourceData(_ source: SourceID) async {
        await serialized { [provider] in
            do { try await provider.deleteSourceData(source) } catch { self.lastError = error.localizedDescription }
        }
        await invalidate(.dataChanged)
    }

    // MARK: - Settings

    /// Reads core settings (after any queued writes).
    func loadSettings() async {
        await serialized { [provider] in
            do {
                self.confirmedSettings = try await provider.settings()
                self.recomputeSettings()
            } catch {
                self.lastError = error.localizedDescription
            }
        }
    }

    /// Applies `change` locally at once and queues the write. Writes run one at a time in the
    /// order they were made; if one fails, its change is rolled back (later changes stay).
    func updateSettings(_ change: @escaping SettingsChange) async {
        writeCounter += 1
        let id = writeCounter
        pendingSettings.append((id, change))
        recomputeSettings()
        let rolloverChanged = await serialized { [provider] in
            let before = self.confirmedSettings
            var next = before
            change(&next)
            do {
                try await provider.updateSettings(next)
                self.confirmedSettings = next
            } catch {
                self.lastError = "Couldn't save settings: \(error.localizedDescription)"
            }
            self.pendingSettings.removeAll { $0.id == id }
            self.recomputeSettings()
            return self.confirmedSettings.rolloverHour != before.rolloverHour
        }
        if rolloverChanged { await invalidate(.settingsChanged) }
    }

    private func recomputeSettings() {
        var s = confirmedSettings
        for p in pendingSettings { p.change(&s) }
        settings = s
    }

    /// Runs provider writes one after another, in call order.
    private func serialized<T: Sendable>(_ op: @escaping @MainActor () async -> T) async -> T {
        let previous = writeChain
        let task = Task {
            await previous?.value
            return await op()
        }
        writeChain = Task { _ = await task.value }
        return await task.value
    }

    func clearError() { lastError = nil }
}

// MARK: - Previews

extension AppModel {
    /// A model on the mock provider with no latency and no persisted preferences, already
    /// loading. For `#Preview`s.
    static func preview(_ scenario: MockScenario = .normal, selection: SidebarItem = .overall) -> AppModel {
        let defaults = UserDefaults(suiteName: "AgentBarPreview-\(scenario.rawValue)") ?? .standard
        let model = AppModel(
            provider: MockUsageProvider(scenario: scenario, latency: .zero, ingestLatency: .zero),
            defaults: defaults, loginItem: LoginItemController(registersOnFirstLaunch: false))
        model.selection = selection
        model.dashboard.isActive = true
        Task { await model.start(ingest: false) }
        return model
    }
}
