import Foundation
import Synchronization

/// `UsageProvider` over the Rust core (`AgentBarCore`, SPEC §7).
///
/// Every core call blocks, so each runs on a dedicated executor, never on the main thread or
/// the cooperative pool (see `BlockingCoreExecutor`):
/// - `reads` is **concurrent**: queries, settings and status reads. The core answers them from
///   its own reader connections (or a separate short-operation connection), so they never wait
///   behind an ingest.
/// - `writes` is **serial**: ingest, deleting data and archive transfers, in submission order.
final class RustUsageProvider: UsageProvider {
    private let core: AgentBarCore
    private let paths: AppPaths
    private let reads = BlockingCoreExecutor(label: "com.kurtbuilds.AgentBar.core.reads", concurrent: true)
    private let writes = BlockingCoreExecutor(label: "com.kurtbuilds.AgentBar.core.writes", qos: .utility)
    /// The archive destination, stored in the core's settings (`archive.destination`).
    /// `stored` is false until one was ever chosen (onboarding): iCloud Drive is the default,
    /// but there's nothing to copy from it on the first choice.
    private let destination: Mutex<(current: ArchiveDestination, stored: Bool)>
    private let downloads: ICloudDownloads

    static var calendar: Calendar { DashboardModel.calendar }

    init(paths: AppPaths = .current, timeZone: TimeZone = .current, downloads: ICloudDownloads? = nil) throws {
        self.paths = paths
        self.downloads = downloads ?? .system(paths)
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0"
        do {
            core = try AgentBarCore.open(dbPath: paths.database.path, timeZone: timeZone.identifier, appVersion: version)
        } catch {
            throw CoreFailure(error)
        }
        let stored = (try? core.archiveDestination()).flatMap { $0 }.flatMap(ArchiveDestination.init(key:))
        destination = Mutex((stored ?? .iCloudDrive, stored != nil))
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

    // MARK: Archive

    /// The archive folder (`…/AgentBar`) of `destination`; `nil` when there is none.
    func archiveRoot(_ destination: ArchiveDestination) -> URL? {
        switch destination {
        case .iCloudDrive: paths.iCloudDriveRoot.appending(path: "AgentBar", directoryHint: .isDirectory)
        case .folder(let path): URL(fileURLWithPath: path, isDirectory: true).appending(path: "AgentBar")
        case .webService, .thisMacOnly: nil
        }
    }

    private var currentDestination: ArchiveDestination { destination.withLock { $0.current } }

    @concurrent func archiveStatus() async throws -> ArchiveStatus {
        let destination = currentDestination
        let root = archiveRoot(destination)
        let s = try await read { try $0.archiveStatus(root: root?.path) }
        return ArchiveStatus(s, destination: destination, root: root)
    }

    @concurrent func probeArchiveDestination(_ destination: ArchiveDestination) async throws -> ArchiveProbe {
        guard destination.isSupported else { throw ArchiveError.unsupportedDestination }
        guard let root = archiveRoot(destination) else {
            return ArchiveProbe(destination: destination, availability: .notApplicable)
        }
        let p = try await read { try $0.archiveProbe(root: root.path) }
        let availability = ArchiveAvailability(available: p.available, listError: p.listError, destination: destination)
        var existing: ExistingArchive?
        if availability.isAvailable && p.hasArchive {
            let machines = p.machines.filter { !$0.isSelf }.map(ArchiveMachine.init)
            existing = ExistingArchive(
                machines: machines, firstDay: machines.compactMap(\.firstDay).min(), events: Int(p.events))
        }
        return ArchiveProbe(destination: destination, availability: availability, existing: existing)
    }

    @discardableResult
    @concurrent func setArchiveDestination(
        _ destination: ArchiveDestination, progress: @escaping @Sendable (Int) -> Void
    ) async throws -> ArchiveMoveReport {
        guard destination.isSupported else { throw ArchiveError.unsupportedDestination }
        let to = archiveRoot(destination)
        if to != nil {
            let probe = try await probeArchiveDestination(destination)
            if let reason = probe.availability.unavailableReason {
                throw ArchiveError.destinationUnavailable(reason)
            }
        }
        let (current, stored) = self.destination.withLock { $0 }
        let from = stored ? archiveRoot(current) : nil
        if let from, let to, from != to {
            await waitForDownloads(in: from, progress: progress)
        }
        // The core copies the old archive's files (remembering any that are still placeholders),
        // then switches and pushes this Mac's history.
        let report: CoreSwitchReport
        do {
            report = try await write { core in
                try core.setArchiveDestination(destination: destination.key, fromRoot: from?.path, toRoot: to?.path)
            }
        } catch let failure as CoreFailure {
            throw failure.archiveError(destination)
        }
        self.destination.withLock { $0 = (destination, true) }
        _ = downloads.request(report.notLocalPaths)
        return ArchiveMoveReport(copied: Int(report.copied), awaitingDownload: Int(report.notLocal))
    }

    /// Asks iCloud to download the other Macs' files in `root` that are placeholders, and waits
    /// (at most `downloads.timeout`) until they're local. Gives up early if they can't be
    /// downloaded or the task is cancelled; whatever is still missing is copied later.
    private func waitForDownloads(in root: URL, progress: @escaping @Sendable (Int) -> Void) async {
        let path = root.path
        func remainingFiles() async -> [String]? {
            try? await read { try $0.archiveNotLocalPaths(root: path) }
        }
        guard var remaining = await remainingFiles(), !remaining.isEmpty else { return }
        progress(remaining.count)
        guard downloads.request(remaining) else { return }
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: downloads.timeout)
        while !remaining.isEmpty, clock.now < deadline {
            do { try await Task.sleep(for: downloads.pollInterval) } catch { return }
            remaining = await remainingFiles() ?? remaining
            progress(remaining.count)
        }
    }

    @concurrent func backUpInBackground() async throws -> ArchivePushReport? {
        let destination = currentDestination
        guard let root = archiveRoot(destination) else { return nil }
        do {
            let r = try await write { try $0.archivePush(root: root.path, wait: false) }
            return ArchivePushReport(filesWritten: r.monthsWritten.count, finishedAt: Date(ms: r.finishedMs))
        } catch let failure as CoreFailure {
            if case .Busy = failure.error { return nil }
            throw failure.archiveError(destination)
        }
    }

    @discardableResult
    @concurrent func backUpNow() async throws -> ArchivePushReport {
        let destination = currentDestination
        guard let root = archiveRoot(destination) else { throw ArchiveError.noArchive }
        do {
            let r = try await write { try $0.archivePush(root: root.path, wait: true) }
            return ArchivePushReport(filesWritten: r.monthsWritten.count, finishedAt: Date(ms: r.finishedMs))
        } catch let failure as CoreFailure {
            throw failure.archiveError(destination)
        }
    }

    @discardableResult
    @concurrent func pullArchive() async throws -> ArchivePullReport {
        let destination = currentDestination
        guard let root = archiveRoot(destination) else { throw ArchiveError.noArchive }
        do {
            let r = try await write { try $0.archivePull(root: root.path) }
            let others = try await read { try $0.archiveStatus(root: root.path) }.machines.filter { !$0.isSelf }
            // Snapshots here, and files an earlier move left behind, that are still placeholders.
            _ = downloads.request(r.notLocalPaths + r.pendingCopyPaths)
            return ArchivePullReport(
                importedEvents: Int(r.eventsUpserted), machines: others.count, finishedAt: Date(ms: r.finishedMs),
                notDownloaded: r.notLocalPaths.count)
        } catch let failure as CoreFailure {
            throw failure.archiveError(destination)
        }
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
        case .DestinationUnavailable(let path): "The archive at \(Fmt.abbreviatingHome(path)) can't be reached."
        case .Failed(let message): message
        }
    }

    /// The app's archive error for a failure while using `destination`.
    func archiveError(_ destination: ArchiveDestination) -> any Error {
        guard case .DestinationUnavailable = error else { return self }
        return ArchiveError.destinationUnavailable(ArchiveUnavailableReason.unreachable(destination))
    }
}

extension ArchiveUnavailableReason {
    /// Why `destination`'s folder can't be reached when the core reports it unavailable.
    static func unreachable(_ destination: ArchiveDestination) -> ArchiveUnavailableReason {
        destination == .iCloudDrive ? .iCloudDriveOff : .folderMissing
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

    /// The first day of `'YYYY-MM'`.
    init?(month: String) {
        let parts = month.split(separator: "-").compactMap { Int($0) }
        guard parts.count == 2 else { return nil }
        self.init(year: Int32(parts[0]), month: UInt32(parts[1]), day: 1)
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
            showUnpricedWarnings: s.showUnpricedWarnings)
    }
}

extension CoreSettings {
    init(_ s: AppSettings) {
        self.init(
            rolloverHour: UInt8(clamping: min(max(s.rolloverHour, 0), 23)), onboardingCompleted: s.onboardingCompleted,
            priceRefreshEnabled: s.priceRefreshEnabled, lastPriceRefreshMs: nil,
            showUnpricedWarnings: s.showUnpricedWarnings)
    }
}

extension ArchiveAvailability {
    init(available: Bool, listError: String?, destination: ArchiveDestination) {
        if !available {
            self = .unavailable(.unreachable(destination))
        } else if let listError {
            self = .unavailable(.other(listError))
        } else if case .folder(let path) = destination, !FileManager.default.isWritableFile(atPath: path) {
            self = .unavailable(.readOnly)
        } else {
            self = .available
        }
    }
}

extension ArchiveMachine {
    init(_ m: CoreArchiveMachine) {
        let cal = RustUsageProvider.calendar
        let lastPush = m.lastPushMs.map(Date.init(ms:))
        let first = m.months.first.flatMap(CoreDate.init(month:)).map(Date.init)
        let lastMonthEnd = m.months.last.flatMap(CoreDate.init(month:)).map(Date.init).flatMap {
            cal.date(byAdding: DateComponents(month: 1, day: -1), to: $0)
        }
        let last: Date? = switch (lastMonthEnd, lastPush.map { cal.startOfDay(for: $0) }) {
        case (let end?, let push?): min(end, push)
        case (let end, let push): end ?? push
        }
        let name = m.name.isEmpty ? (m.hardwareModel.isEmpty ? "Unknown Mac" : m.hardwareModel) : m.name
        self.init(id: m.machineId, name: name, isThisMac: m.isSelf, lastPush: lastPush, firstDay: first, lastDay: last)
    }
}

extension ArchiveStatus {
    init(_ s: CoreArchiveStatus, destination: ArchiveDestination, root: URL?) {
        let machines = s.machines.map(ArchiveMachine.init)
        let gap: DateInterval? = switch (s.scanGapStartMs, s.scanGapEndMs) {
        case (let start?, let end?) where end >= start: DateInterval(start: Date(ms: start), end: Date(ms: end))
        default: nil
        }
        self.init(
            destination: destination, location: root?.path,
            availability: root == nil
                ? .notApplicable
                : ArchiveAvailability(available: s.available, listError: s.listError, destination: destination),
            lastPush: s.lastPushMs.map(Date.init(ms:)), lastPull: s.lastPullMs.map(Date.init(ms:)),
            lastError: s.lastError, machines: machines, hasExistingArchive: !machines.isEmpty,
            filesNotDownloaded: Int(s.machines.filter { !$0.isSelf }.reduce(0) { $0 + $1.notLocal }),
            filesAwaitingCopy: Int(s.pendingCopy),
            lastScan: s.lastIngestMs.map(Date.init(ms:)), scanGap: gap)
    }
}
