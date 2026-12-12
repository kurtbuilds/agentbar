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
            reloadSourceGauges()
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

    /// What the menu bar ring shows. Subscription mode turns on the quota checks.
    var menuBarIndicator: MenuBarIndicator {
        didSet {
            defaults.set(menuBarIndicator.rawValue, forKey: Keys.menuBarIndicator)
            quota.setActive(menuBarIndicator == .subscription)
        }
    }

    /// The time as of the last minute tick, so time-dependent views (quota resets) redraw.
    private(set) var minute = Date()

    /// Subscription quota (Claude, Codex), checked only while the menu bar shows it.
    @ObservationIgnored let quota: QuotaMonitor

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

    // MARK: iCloud sync state

    /// The core's sync bookkeeping; `nil` until first loaded.
    private(set) var sync: SyncStatus?
    /// Whether iCloud sync is on. Persisted; on by default.
    private(set) var syncEnabled: Bool
    /// The iCloud account, re-checked whenever the sync status loads.
    private(set) var iCloudAccount: ICloudAccount
    /// "Sync Now" is running.
    private(set) var isSyncing = false
    /// The last manual sync's failure, for Settings.
    private(set) var syncActionError: String?
    /// `SyncNotice.id`s the user dismissed. Persisted; pruned once their condition ends.
    private(set) var dismissedNotices: Set<String>

    // MARK: tokscale state

    /// tokscale sign-in and the last submission's outcome.
    private(set) var tokscale = TokscaleStatus()
    /// A submission is in flight.
    private(set) var isSubmittingToTokscale = false

    enum Keys {
        static let unit = "displayUnit"
        static let range = "usageRange"
        static let weeklyAllHistory = "weeklyAllHistory"
        static let dismissedNotices = "dismissedSyncNotices"
        static let syncEnabled = "iCloudSyncEnabled"
        static let menuBarIndicator = "menuBarIndicator"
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
    /// iCloud sync; `nil` where this build can't use iCloud (tests, previews, ad-hoc builds).
    @ObservationIgnored private let cloud: (any CloudSyncing)?
    @ObservationIgnored private var syncTask: Task<Void, Never>?
    @ObservationIgnored private var syncGeneration = 0
    @ObservationIgnored private var cloudStarted = false

    typealias SettingsChange = @Sendable (inout AppSettings) -> Void

    init(
        provider: any UsageProvider, defaults: UserDefaults = .standard, loginItem: LoginItemController? = nil,
        cloud: (any CloudSyncing)? = nil, quota: QuotaMonitor? = nil
    ) {
        self.provider = provider
        self.defaults = defaults
        self.cloud = cloud
        self.iCloudAccount = cloud == nil ? .unsupported : .unknown
        self.syncEnabled = defaults.object(forKey: Keys.syncEnabled) as? Bool ?? true
        self.dismissedNotices = Set(defaults.stringArray(forKey: Keys.dismissedNotices) ?? [])
        // Earlier versions' notices (the Claude retention tip, then the file archive's).
        for key in ["dismissedClaudeRetentionTip", "dismissedArchiveNotices"] { defaults.removeObject(forKey: key) }
        self.dashboard = DashboardModel(provider: provider)
        self.loginItem = loginItem ?? LoginItemController()
        self.unit = defaults.string(forKey: Keys.unit).flatMap(DisplayUnit.init(rawValue:)) ?? .cost
        self.range = defaults.string(forKey: Keys.range).flatMap(UsageRange.init(rawValue:)) ?? .threeMonths
        self.weeklyAllHistory = defaults.bool(forKey: Keys.weeklyAllHistory)
        self.menuBarIndicator = defaults.string(forKey: Keys.menuBarIndicator).flatMap(MenuBarIndicator.init(rawValue:)) ?? .activity
        self.quota = quota ?? QuotaMonitor(defaults: defaults)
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
        quota.setActive(menuBarIndicator == .subscription)
        await loadSettings()
        showOnboarding = !settings.onboardingCompleted && !defaults.bool(forKey: "AgentBarSkipOnboarding")
        await reloadAll()
        started = true
        syncDashboard()
        if !showOnboarding { await startCloudIfEnabled() }
        if ingest && !showOnboarding { await refresh() }
    }

    /// Runs an incremental ingest, then reloads everything.
    ///
    /// Calls while an ingest is in flight are coalesced: they schedule one more pass after the
    /// current one (so e.g. a source enabled mid-ingest is picked up) and return when it ends.
    func refresh() async {
        // Nothing is ingested until the user finishes onboarding; the core gates
        // ingest the same way.
        guard !showOnboarding else { return }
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
                    let report = try await provider.refresh()
                    if report.newEvents > 0, cloudStarted { await cloud?.localDataChanged() }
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
        minute = Date()
        await reloadGauge(detectDayChange: true)
        // The sidebar shows each source's limits while the window is open; keep them current
        // (at most every few minutes, and not at all while the periodic check already runs).
        if dashboard.isActive { await quota.checkIfStale() }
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
        // An ingest moves the last scan and queues uploads; keep the sync notices current.
        await reloadSync()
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
                // The sidebar shows each source against its usual day.
                reloadSourceGauges()
            } catch is CancellationError {
            } catch {
                if gen == sourcesGeneration { lastError = error.localizedDescription }
            }
        }
        sourcesTask = task
        await task.value
    }

    /// Each enabled source's gauge (today vs. its usual day), for the sidebar and the status item's
    /// menu. Reloaded with the sources and on demand by `reloadSourceGauges()`. Sanitized.
    private(set) var gaugeBySource: [SourceID: GaugeState] = [:]
    @ObservationIgnored private var sourceGaugesTask: Task<Void, Never>?

    /// Reloads `gaugeBySource` for the enabled sources in the current unit.
    func reloadSourceGauges() {
        sourceGaugesTask?.cancel()
        let unit = self.unit
        let ids = enabledSources.map(\.source)
        let provider = self.provider
        sourceGaugesTask = Task {
            var gauges: [SourceID: GaugeState] = [:]
            for id in ids {
                guard let g = try? await provider.gauge(unit: unit, source: id).sanitized() else { continue }
                gauges[id] = g
            }
            guard !Task.isCancelled, unit == self.unit else { return }
            gaugeBySource = gauges
        }
    }

    /// Rescans the filesystem for onboarding.
    func detectSources() async -> [SourceStatus] {
        do { return try await provider.detectedSources() } catch {
            lastError = error.localizedDescription
            return []
        }
    }

    /// Finishes onboarding: applies the chosen sources and the iCloud sync choice, records
    /// completion in the core, then starts syncing (other Macs' history arrives on its own; a new
    /// Mac's restore is just the first download) and runs the first ingest.
    @discardableResult
    func completeOnboarding(enabled: [SourceID: Bool], sync: Bool = true) async -> Bool {
        for source in SourceID.allCases {
            guard let on = enabled[source] else { continue }
            await serialized { [provider] in
                do { try await provider.setSourceEnabled(source, enabled: on) } catch { self.lastError = error.localizedDescription }
            }
        }
        syncEnabled = sync
        defaults.set(sync, forKey: Keys.syncEnabled)
        await updateSettings { $0.onboardingCompleted = true }
        showOnboarding = false
        await startCloudIfEnabled()
        await refresh()
        return true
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

    // MARK: - Prices

    static let priceRefreshInterval: TimeInterval = 24 * 3600

    /// Whether the daily models.dev refresh is due.
    func priceRefreshDue(now: Date = Date()) -> Bool {
        guard settings.priceRefreshEnabled else { return false }
        guard let last = settings.lastPriceRefresh else { return true }
        return now.timeIntervalSince(last) >= Self.priceRefreshInterval
    }

    /// Downloads models.dev and applies it if the daily refresh is due. Failures are silent:
    /// the current (or bundled) prices simply stay. A successful download is cached at `cache`.
    ///
    /// - Returns: whether prices changed.
    @discardableResult
    func refreshPricesIfDue(
        now: Date = Date(), cache: URL? = nil, fetch: @escaping @Sendable () async throws -> Data
    ) async -> Bool {
        guard !showOnboarding, priceRefreshDue(now: now) else { return false }
        let provider = self.provider
        let changed: Bool? = await serialized {
            do {
                let json = try await fetch()
                let changed = try await provider.applyModelsDev(json)
                if let cache {
                    try? FileManager.default.createDirectory(
                        at: cache.deletingLastPathComponent(), withIntermediateDirectories: true)
                    try? json.write(to: cache, options: .atomic)
                }
                return changed
            } catch {
                return nil
            }
        }
        guard let changed else { return false }
        await loadSettings()
        if changed { await invalidate(.dataChanged) }
        return changed
    }

    /// Fetches `https://models.dev/api.json`.
    nonisolated static func fetchModelsDev() async throws -> Data {
        var request = URLRequest(url: URL(string: "https://models.dev/api.json")!, timeoutInterval: 30)
        request.setValue("AgentBar", forHTTPHeaderField: "User-Agent")
        let (data, response) = try await URLSession.shared.data(for: request)
        guard (response as? HTTPURLResponse)?.statusCode == 200 else { throw URLError(.badServerResponse) }
        return data
    }

    // MARK: - tokscale

    /// How often the background submission runs while it is on.
    static let tokscaleSubmitInterval: TimeInterval = 3600

    func loadTokscaleStatus() async {
        if let status = try? await provider.tokscaleStatus() { tokscale = status }
    }

    /// Whether the background submission is due: on, signed in to tokscale, past onboarding, and
    /// the last attempt (successful or not) at least `tokscaleSubmitInterval` ago.
    func tokscaleSubmitDue(now: Date = Date()) -> Bool {
        guard settings.tokscaleSubmitEnabled, tokscale.signedIn, !showOnboarding else { return false }
        guard let last = tokscale.lastAttempt else { return true }
        return now.timeIntervalSince(last) >= Self.tokscaleSubmitInterval
    }

    /// Submits if due (see `tokscaleSubmitDue`). Failures go to `tokscale.lastError`, never to
    /// `lastError`: a background upload shouldn't raise an alert.
    ///
    /// - Returns: whether a submission was accepted.
    @discardableResult
    func submitToTokscaleIfDue(now: Date = Date(), post: @escaping TokscalePost = TokscaleAPI.post) async -> Bool {
        await loadTokscaleStatus()
        guard tokscaleSubmitDue(now: now) else { return false }
        return await submitToTokscale(post: post)
    }

    /// Submits now (Settings' "Submit Now", or when due), whether or not the background
    /// submission is on. Does nothing while another submission runs or when not signed in.
    ///
    /// - Returns: whether the submission was accepted.
    @discardableResult
    func submitToTokscale(post: @escaping TokscalePost = TokscaleAPI.post) async -> Bool {
        guard !isSubmittingToTokscale, !showOnboarding else { return false }
        isSubmittingToTokscale = true
        defer { isSubmittingToTokscale = false }
        let provider = self.provider
        let submission: TokscaleSubmission?
        do {
            submission = try await provider.tokscaleSubmission()
        } catch {
            try? await provider.recordTokscaleResult(error: error.localizedDescription)
            await loadTokscaleStatus()
            return false
        }
        guard let submission else {
            // Signed out since the status loaded; nothing was attempted.
            await loadTokscaleStatus()
            return false
        }
        let failure: String?
        do {
            let (body, response) = try await post(TokscaleAPI.request(submission))
            failure = TokscaleAPI.failure(response: response, body: body)
        } catch {
            failure = error.localizedDescription
        }
        try? await provider.recordTokscaleResult(error: failure)
        await loadTokscaleStatus()
        return failure == nil
    }

    func clearError() { lastError = nil }

    /// Shows an error that didn't come from a model operation (e.g. opening the database).
    func reportError(_ message: String) { lastError = message }

    // MARK: - iCloud sync

    /// Reloads the sync status (and re-checks the iCloud account), replacing any load in flight.
    func reloadSync() async {
        syncTask?.cancel()
        syncGeneration += 1
        let gen = syncGeneration
        let provider = self.provider
        let cloud = self.cloud
        let task = Task {
            do {
                let status = try await provider.syncStatus()
                let account = await cloud?.accountStatus() ?? .unsupported
                guard !Task.isCancelled, gen == syncGeneration else { return }
                sync = status
                iCloudAccount = account
                pruneDismissedNotices()
            } catch is CancellationError {
            } catch {
                if gen == syncGeneration { lastError = error.localizedDescription }
            }
        }
        syncTask = task
        await task.value
    }

    /// Notices to show in the window: active and not dismissed.
    var notices: [SyncNotice] {
        activeNotices.filter { !dismissedNotices.contains($0.id) }
    }

    private var activeNotices: [SyncNotice] {
        SyncNotice.active(status: sync, enabled: syncEnabled, account: iCloudAccount, now: Date())
    }

    func dismiss(_ notice: SyncNotice) {
        dismissedNotices.insert(notice.id)
        defaults.set(Array(dismissedNotices).sorted(), forKey: Keys.dismissedNotices)
    }

    /// Forgets dismissals whose condition no longer holds, so the notice returns if it recurs.
    private func pruneDismissedNotices() {
        let kept = dismissedNotices.intersection(Set(activeNotices.map(\.id)))
        guard kept != dismissedNotices else { return }
        dismissedNotices = kept
        defaults.set(Array(kept).sorted(), forKey: Keys.dismissedNotices)
    }

    /// Turns iCloud sync on or off. Turning it off stops syncing, removes the other Macs' usage
    /// from this Mac and leaves what's in iCloud as it is; turning it back on uploads this Mac's
    /// history again and downloads the others'.
    func setSyncEnabled(_ on: Bool) async {
        guard on != syncEnabled else { return }
        syncEnabled = on
        defaults.set(on, forKey: Keys.syncEnabled)
        if on {
            await startCloudIfEnabled()
        } else if cloudStarted {
            cloudStarted = false
            await cloud?.stop(forget: true)
        }
        await invalidate(.dataChanged)
    }

    private func startCloudIfEnabled() async {
        guard syncEnabled, !showOnboarding, !cloudStarted, let cloud else { return }
        cloudStarted = true
        await cloud.start()
    }

    /// "Sync Now", the hourly timer and waking from sleep: fetch other Macs' changes and send this
    /// Mac's. Failures are recorded by the core and shown in Settings and as notices.
    func syncNow() async {
        guard cloudStarted, let cloud else { return }
        isSyncing = true
        syncActionError = nil
        do { try await cloud.syncNow() } catch { syncActionError = error.localizedDescription }
        isSyncing = false
        await reloadSync()
    }

    /// Other Macs' usage changed (called by `CloudSync`), or only the sync status did.
    func cloudDidChange(data: Bool) async {
        if data { await invalidate(.dataChanged) } else { await reloadSync() }
    }
}

// MARK: - Previews

extension AppModel {
    /// A model on the mock provider with no latency and no persisted preferences, already
    /// loading. For `#Preview`s.
    static func preview(_ scenario: MockScenario = .normal, selection: SidebarItem = .overall) -> AppModel {
        let defaults = UserDefaults(suiteName: "AgentBarPreview-\(scenario.rawValue)") ?? .standard
        defaults.set(scenario.syncEnabled, forKey: Keys.syncEnabled)
        let model = AppModel(
            provider: MockUsageProvider(scenario: scenario, latency: .zero, ingestLatency: .zero),
            defaults: defaults, loginItem: LoginItemController(registersOnFirstLaunch: false),
            cloud: MockCloudSync(account: scenario.iCloudAccount))
        model.selection = selection
        model.dashboard.isActive = true
        Task { await model.start(ingest: false) }
        return model
    }
}
