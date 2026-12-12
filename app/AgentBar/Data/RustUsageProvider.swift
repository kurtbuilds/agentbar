import Foundation

/// `UsageProvider` over the Rust core (`AgentBarCore`).
///
/// Every core call blocks, so each runs on a dedicated executor, never on the main thread or
/// the cooperative pool (see `BlockingCoreExecutor`):
/// - `reads` is **concurrent**: queries, settings and status reads. The core answers them from
///   its own reader connections (or a separate short-operation connection), so they never wait
///   behind an ingest.
/// - `writes` is **serial**: ingest, deleting data and storing downloaded rollups, in submission order.
final class RustUsageProvider: UsageProvider, SyncStore {
    private let core: AgentBarCore
    private let reads = BlockingCoreExecutor(label: "com.kurtbuilds.AgentBar.core.reads", concurrent: true)
    private let writes = BlockingCoreExecutor(label: "com.kurtbuilds.AgentBar.core.writes", qos: .utility)

    static var calendar: Calendar { DashboardModel.calendar }

    init(paths: AppPaths = .current, timeZone: TimeZone = .current) throws {
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0"
        do {
            core = try AgentBarCore.open(dbPath: paths.database.path, timeZone: timeZone.identifier, appVersion: version)
        } catch {
            throw CoreFailure(error)
        }
    }

    /// The machine's time zone changed: day boundaries move.
    func setTimeZone(_ timeZone: TimeZone) {
        try? core.setTimeZone(timeZone: timeZone.identifier)
    }

    /// Existing log folders of enabled sources, for the file watcher.
    func watchRoots() async -> [String] {
        (try? await read { core in try core.watchRoots() }) ?? []
    }

    private func read<T: Sendable>(_ work: @escaping @Sendable (AgentBarCore) throws -> T) async throws -> T {
        let core = self.core
        do {
            return try await reads.run { try work(core) }
        } catch let error as CoreError {
            throw CoreFailure(error)
        }
    }

    private func write<T: Sendable>(_ work: @escaping @Sendable (AgentBarCore) throws -> T) async throws -> T {
        let core = self.core
        do {
            return try await writes.run { try work(core) }
        } catch let error as CoreError {
            throw CoreFailure(error)
        }
    }

    // MARK: Queries

    @concurrent func gauge(unit: DisplayUnit, source: SourceID?) async throws -> GaugeState {
        let filter = CoreFilter(since: nil, until: nil, source: source.map(CoreSource.init))
        let metric = CoreMetric(unit)
        return GaugeState(try await read { try $0.gauge(filter: filter, metric: metric) })
    }

    @concurrent func summary(_ query: UsageQuery) async throws -> UsageSummary {
        let filter = CoreFilter(query)
        return UsageSummary(try await read { try $0.summary(filter: filter) })
    }

    @concurrent func daily(_ query: UsageQuery) async throws -> [UsageDay] {
        let filter = CoreFilter(query)
        return try await read { try $0.daily(filter: filter) }.map {
            UsageDay(day: Date($0.day), amount: UsageAmount($0.amount))
        }
    }

    @concurrent func weekly(_ query: UsageQuery) async throws -> [UsageWeek] {
        let filter = CoreFilter(query)
        return try await read { try $0.weekly(filter: filter) }.map { w in
            UsageWeek(
                weekStart: Date(w.weekStart), amount: UsageAmount(w.amount),
                bySource: w.bySource.map { SourceUsage(source: SourceID($0.source), amount: UsageAmount($0.amount)) })
        }
    }

    @concurrent func weekdayAverages(_ query: UsageQuery) async throws -> [WeekdayAverage] {
        let filter = CoreFilter(query)
        // Both averages come back either way; the metric only decides which days are "active".
        return try await read { try $0.weekdayAvg(filter: filter, metric: .cost) }.map {
            WeekdayAverage(
                weekday: Int($0.weekday), avgCostUSD: $0.avgCostUsd, avgMetricTokens: $0.avgMetricTokens,
                activeDays: Int($0.activeDays))
        }
    }

    @concurrent func heatmap(_ query: UsageQuery, unit: DisplayUnit) async throws -> [HeatmapCell] {
        let filter = CoreFilter(query)
        let metric = CoreMetric(unit)
        return try await read { try $0.heatmap(filter: filter, metric: metric) }.map {
            HeatmapCell(day: Date($0.day), amount: UsageAmount($0.amount), level: Int($0.level))
        }
    }

    @concurrent func projects(_ query: UsageQuery) async throws -> [ProjectUsage] {
        let filter = CoreFilter(query)
        return try await read { try $0.projects(filter: filter, metric: .cost) }.map {
            ProjectUsage(
                path: $0.project, name: $0.name, amount: UsageAmount($0.amount), sessions: Int($0.sessions),
                lastActive: Date(ms: $0.lastActiveMs))
        }
    }

    // MARK: Sources

    @concurrent func sources() async throws -> [SourceStatus] {
        // Counting files too: Settings shows the counts, and walking a few thousand log files
        // takes milliseconds (the ingest walks them anyway).
        try await read { try $0.detectedSources() }.compactMap(SourceStatus.init)
    }

    @concurrent func detectedSources() async throws -> [SourceStatus] {
        try await read { try $0.detectedSources() }.compactMap(SourceStatus.init)
    }

    @concurrent func setSourceEnabled(_ source: SourceID, enabled: Bool) async throws {
        try await read { try $0.setSourceEnabled(source: CoreSource(source), enabled: enabled) }
    }

    @concurrent func renameSource(_ source: SourceID, to name: String) async throws {
        try await read { try $0.renameSource(source: CoreSource(source), name: name) }
    }

    @concurrent func deleteSourceData(_ source: SourceID) async throws {
        _ = try await write { try $0.deleteSourceData(source: CoreSource(source)) }
    }

    // MARK: Ingest and settings

    @discardableResult
    @concurrent func refresh() async throws -> RefreshReport {
        let r = try await write { try $0.ingest() }
        return RefreshReport(
            newEvents: Int(r.eventsUpserted), filesScanned: Int(r.filesSeen), finishedAt: Date(ms: r.finishedMs))
    }

    @concurrent func settings() async throws -> AppSettings {
        AppSettings(try await read { try $0.settings() })
    }

    @concurrent func updateSettings(_ settings: AppSettings) async throws {
        let s = CoreSettings(settings)
        try await read { try $0.setSettings(settings: s) }
    }

    @discardableResult
    @concurrent func applyModelsDev(_ json: Data) async throws -> Bool {
        let text = String(decoding: json, as: UTF8.self)
        return try await write { try $0.refreshPrices(modelsDevJson: text) }.changed
    }

    // MARK: tokscale

    @concurrent func tokscaleSubmission() async throws -> TokscaleSubmission? {
        // Reads the whole local history; off the writer so an ingest never waits on it.
        try await read { try $0.tokscaleSubmission() }.flatMap(TokscaleSubmission.init)
    }

    @concurrent func tokscaleStatus() async throws -> TokscaleStatus {
        TokscaleStatus(try await read { try $0.tokscaleStatus() })
    }

    @concurrent func recordTokscaleResult(error: String?) async throws {
        try await read { try $0.tokscaleRecordResult(error: error) }
    }

    // MARK: iCloud sync

    @concurrent func syncStatus() async throws -> SyncStatus {
        SyncStatus(try await read { try $0.syncStatus() })
    }

    @concurrent func thisMachine() async throws -> CoreMachineInfo {
        try await read { $0.syncThisMachine() }
    }

    @concurrent func pendingRollups() async throws -> [CorePendingRollup] {
        try await read { try $0.syncPending() }
    }

    @concurrent func localRollups(_ names: [String]) async throws -> [CoreLocalRollup] {
        try await read { try $0.syncLocalRollups(names: names) }
    }

    @concurrent func rollupSent(_ name: String, seq: Int64) async throws {
        try await read { try $0.syncRollupSent(name: name, seq: seq) }
    }

    @concurrent func rollupDeleted(_ name: String, seq: Int64) async throws {
        try await read { try $0.syncRollupDeleted(name: name, seq: seq) }
    }

    @concurrent func changeToken() async throws -> Data? {
        try await read { try $0.syncChangeToken() }
    }

    @concurrent func applyRemote(
        rollups: [CoreRollup], machines: [CoreMachineInfo], deleted: [String], token: Data?
    ) async throws -> Int {
        Int(try await write {
            try $0.syncApplyRemote(rollups: rollups, machines: machines, deleted: deleted, token: token)
        })
    }

    @concurrent func clearRemote() async throws {
        _ = try await write { try $0.syncClearRemote() }
    }

    @concurrent func resetSync() async throws {
        _ = try await read { try $0.syncReset() }
    }

    @concurrent func recordSyncResult(upload: Bool, error: String?) async throws {
        try await read { try $0.syncRecordResult(send: upload, error: error) }
    }
}

// MARK: - Errors

/// A core error with a readable message.
struct CoreFailure: LocalizedError, Equatable {
    let error: CoreError

    init(_ error: CoreError) { self.error = error }

    init(_ error: any Error) {
        self.error = (error as? CoreError) ?? .Failed(message: error.localizedDescription)
    }

    var errorDescription: String? {
        switch error {
        case .Busy: "Another AgentBar process is updating the database. Try again in a moment."
        case .Failed(let message): message
        }
    }
}

// MARK: - Mapping core records onto app models

extension Date {
    init(ms: Int64) { self.init(timeIntervalSince1970: Double(ms) / 1000) }

    /// Local midnight starting a logical day.
    init(_ d: CoreDate) {
        let comps = DateComponents(year: Int(d.year), month: Int(d.month), day: Int(d.day))
        self = RustUsageProvider.calendar.date(from: comps) ?? Date(timeIntervalSince1970: 0)
    }
}

extension CoreDate {
    init(_ date: Date) {
        let c = RustUsageProvider.calendar.dateComponents([.year, .month, .day], from: date)
        self.init(year: Int32(c.year ?? 1970), month: UInt32(c.month ?? 1), day: UInt32(c.day ?? 1))
    }
}

extension CoreFilter {
    init(_ q: UsageQuery) {
        self.init(
            since: q.range.since.map(CoreDate.init), until: q.range.until.map(CoreDate.init),
            source: q.source.map(CoreSource.init))
    }
}

extension CoreSource {
    init(_ s: SourceID) {
        switch s {
        case .claude: self = .claude
        case .codex: self = .codex
        case .antigravity: self = .antigravity
        }
    }
}

extension SourceID {
    init(_ s: CoreSource) {
        switch s {
        case .claude: self = .claude
        case .codex: self = .codex
        case .antigravity: self = .antigravity
        }
    }
}

extension CoreMetric {
    init(_ unit: DisplayUnit) { self = unit == .cost ? .cost : .tokens }
}

extension UsageAmount {
    init(_ a: CoreAmount) {
        self.init(
            costUSD: a.costUsd,
            tokens: TokenCounts(
                input: a.tokens.input, output: a.tokens.output, reasoning: a.tokens.reasoning,
                cacheRead: a.tokens.cacheRead, cacheWrite5m: a.tokens.cacheWrite5m, cacheWrite1h: a.tokens.cacheWrite1h),
            unpricedTokens: a.unpricedTokens, events: a.events)
    }
}

extension UsageSummary {
    init(_ s: CoreSummary) {
        self.init(
            today: UsageAmount(s.today), thisWeek: UsageAmount(s.thisWeek), thisMonth: UsageAmount(s.thisMonth),
            allTime: UsageAmount(s.allTime), firstEvent: s.firstEventMs.map(Date.init(ms:)),
            lastEvent: s.lastEventMs.map(Date.init(ms:)))
    }
}

extension GaugeState {
    init(_ g: CoreGauge) {
        let mode: BaselineMode = switch g.mode {
        case .weekday4w: .weekday4w
        case .trailing7d: .trailing7d
        case .timeOfDay: .timeOfDay
        }
        self.init(
            fill: g.fill, mode: mode, unit: g.metric == .cost ? .cost : .tokens, today: g.today, baseline: g.baseline,
            baselineDays: g.baselineDays.map(Date.init), day: Date(g.day))
    }
}

extension SourceStatus {
    init(_ s: CoreSourceStatus) {
        self.init(
            source: SourceID(s.source), displayName: s.displayName,
            paths: s.roots.map(Fmt.abbreviatingHome), fileCount: Int(s.fileCount),
            firstEvent: s.firstEventMs.map(Date.init(ms:)), lastEvent: s.lastEventMs.map(Date.init(ms:)),
            detected: s.detected, enabled: s.enabled, isNew: s.isNew, storedEvents: Int(s.storedEvents))
    }
}

extension AppSettings {
    init(_ s: CoreSettings) {
        self.init(
            rolloverHour: Int(s.rolloverHour), onboardingCompleted: s.onboardingCompleted,
            priceRefreshEnabled: s.priceRefreshEnabled, lastPriceRefresh: s.lastPriceRefreshMs.map(Date.init(ms:)),
            showUnpricedWarnings: s.showUnpricedWarnings, tokscaleSubmitEnabled: s.tokscaleSubmitEnabled)
    }
}

extension TokscaleSubmission {
    /// `nil` if the core's URL doesn't parse.
    init?(_ s: CoreTokscaleSubmission) {
        guard let url = URL(string: s.url) else { return nil }
        self.init(
            url: url, token: s.token, username: s.username, deviceID: s.deviceId, body: Data(s.body.utf8),
            days: Int(s.days), totalTokens: Int(clamping: s.totalTokens), totalCost: s.totalCost)
    }
}

extension TokscaleStatus {
    init(_ s: CoreTokscaleStatus) {
        self.init(
            signedIn: s.signedIn, username: s.username, lastAttempt: s.lastAttemptMs.map(Date.init(ms:)),
            lastSuccess: s.lastSuccessMs.map(Date.init(ms:)), lastError: s.lastError)
    }
}

extension CoreSettings {
    init(_ s: AppSettings) {
        self.init(
            rolloverHour: UInt8(clamping: min(max(s.rolloverHour, 0), 23)), onboardingCompleted: s.onboardingCompleted,
            priceRefreshEnabled: s.priceRefreshEnabled, lastPriceRefreshMs: nil,
            showUnpricedWarnings: s.showUnpricedWarnings, tokscaleSubmitEnabled: s.tokscaleSubmitEnabled)
    }
}

extension SyncStatus {
    init(_ s: CoreSyncStatus) {
        let gap: DateInterval? = switch (s.scanGapStartMs, s.scanGapEndMs) {
        case (let start?, let end?) where end >= start: DateInterval(start: Date(ms: start), end: Date(ms: end))
        default: nil
        }
        self.init(
            lastUpload: s.lastSendMs.map(Date.init(ms:)), lastDownload: s.lastFetchMs.map(Date.init(ms:)),
            lastError: s.lastError, pendingRollups: Int(s.pendingRollups),
            otherMacs: s.machines.map(SyncedMac.init),
            lastScan: s.lastIngestMs.map(Date.init(ms:)), scanGap: gap)
    }
}

extension SyncedMac {
    init(_ m: CoreSyncMachine) {
        let cal = RustUsageProvider.calendar
        let info = m.info
        let name = switch (info?.name, info?.hardwareModel) {
        case (let name?, _) where !name.isEmpty: name
        case (_, let model?) where !model.isEmpty: model
        default: "Unknown Mac"
        }
        self.init(
            id: m.machineId, name: name, lastSeen: info.map { Date(ms: $0.updatedMs) },
            firstDay: cal.startOfDay(for: Date(ms: m.firstHourMs)), lastDay: cal.startOfDay(for: Date(ms: m.lastHourMs)),
            events: Int(clamping: m.events))
    }
}
