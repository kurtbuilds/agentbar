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

/// App-wide state shared by the status item and every window.
@MainActor
@Observable
final class AppModel {
    let provider: any UsageProvider
    let mockScenario: MockScenario

    /// Global `$ | Tokens` toggle; persisted.
    var unit: DisplayUnit {
        didSet {
            UserDefaults.standard.set(unit.rawValue, forKey: Keys.unit)
            Task { await reloadGauge() }
        }
    }

    /// Range for range-dependent sections; persisted.
    var range: UsageRange {
        didSet { UserDefaults.standard.set(range.rawValue, forKey: Keys.range) }
    }

    var selection: SidebarItem = .overall

    private(set) var settings = AppSettings()
    /// Presents the first-launch source opt-in sheet.
    var showOnboarding = false
    /// Set by the app delegate; opens the Settings window.
    var openSettings: (() -> Void)?

    private(set) var gauge: GaugeState?
    private(set) var sources: [SourceStatus] = []
    /// Today's usage per enabled source, for the sidebar badges.
    private(set) var todayBySource: [SourceID: UsageAmount] = [:]
    private(set) var isRefreshing = false
    private(set) var lastRefresh: Date?
    private(set) var lastError: String?
    /// Bumped whenever underlying data may have changed; views reload on change.
    private(set) var revision = 0

    enum Keys {
        static let unit = "displayUnit"
        static let range = "usageRange"
        static let didOnboard = "didCompleteOnboarding"
    }

    init(provider: any UsageProvider, mockScenario: MockScenario = .normal) {
        self.provider = provider
        self.mockScenario = mockScenario
        let defaults = UserDefaults.standard
        self.unit = defaults.string(forKey: Keys.unit).flatMap(DisplayUnit.init(rawValue:)) ?? .cost
        self.range = defaults.string(forKey: Keys.range).flatMap(UsageRange.init(rawValue:)) ?? .threeMonths
        self.showOnboarding = (!defaults.bool(forKey: Keys.didOnboard) || mockScenario.forcesOnboarding)
            && !defaults.bool(forKey: "AgentBarSkipOnboarding")  // debug
        // Debug: `-AgentBarSelect codex` preselects a sidebar row (for screenshots).
        if let id = defaults.string(forKey: "AgentBarSelect").flatMap(SourceID.init(rawValue:)) {
            self.selection = .source(id)
        }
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

    /// Runs an incremental ingest, then reloads everything.
    func refresh() async {
        guard !isRefreshing else { return }
        isRefreshing = true
        defer { isRefreshing = false }
        do {
            try await provider.refresh()
            lastRefresh = Date()
            lastError = nil
        } catch {
            lastError = error.localizedDescription
        }
        await reload()
    }

    /// Reloads cached state without ingesting.
    func reload() async {
        await loadSettings()
        await reloadSources()
        await reloadGauge()
        await reloadBadges()
        revision += 1
    }

    // MARK: Sources and settings

    /// Finishes onboarding: applies the chosen sources, then runs the first ingest.
    func completeOnboarding(enabled: [SourceID: Bool]) async {
        for (source, on) in enabled {
            try? await provider.setSourceEnabled(source, enabled: on)
        }
        UserDefaults.standard.set(true, forKey: Keys.didOnboard)
        showOnboarding = false
        await refresh()
    }

    func setSourceEnabled(_ source: SourceID, _ on: Bool) async {
        do { try await provider.setSourceEnabled(source, enabled: on) } catch { lastError = error.localizedDescription }
        // Turning a source on ingests it; turning it off just hides it.
        if on { await refresh() } else { await reload() }
    }

    func renameSource(_ source: SourceID, to name: String) async {
        do { try await provider.renameSource(source, to: name) } catch { lastError = error.localizedDescription }
        await reloadSources()
    }

    func deleteSourceData(_ source: SourceID) async {
        do { try await provider.deleteSourceData(source) } catch { lastError = error.localizedDescription }
        await reload()
    }

    func loadSettings() async {
        if let s = try? await provider.settings() { settings = s }
    }

    func updateSettings(_ change: (inout AppSettings) -> Void) async {
        var s = settings
        change(&s)
        let rolloverChanged = s.rolloverHour != settings.rolloverHour
        settings = s
        do { try await provider.updateSettings(s) } catch { lastError = error.localizedDescription }
        if rolloverChanged { await reload() }
    }

    func reloadGauge() async {
        do { gauge = try await provider.gauge(unit: unit) } catch { lastError = error.localizedDescription }
    }

    func reloadSources() async {
        do {
            sources = try await provider.sources()
            if let s = selection.source, !enabledSources.contains(where: { $0.source == s }) {
                selection = .overall
            }
        } catch {
            lastError = error.localizedDescription
        }
    }

    private func reloadBadges() async {
        var out: [SourceID: UsageAmount] = [:]
        for s in enabledSources {
            if let summary = try? await provider.summary(UsageQuery(source: s.source)) {
                out[s.source] = summary.today
            }
        }
        todayBySource = out
    }
}
