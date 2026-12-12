import Foundation

/// Which fake world `MockUsageProvider` simulates.
///
/// Select with the environment variable `AGENTBAR_MOCK=<scenario>` or the launch argument
/// `-AgentBarMock <scenario>` (read through `UserDefaults`), e.g.
/// `open AgentBar.app --args -AgentBarMock firstrun`.
enum MockScenario: String, Sendable {
    /// A year of history for all three providers; all enabled.
    case normal
    /// First launch: sources are on disk but nothing is ingested until the user continues.
    case firstrun
    /// First launch on a machine with no agent logs at all.
    case empty
    /// Like `normal`, but Antigravity was installed after onboarding and isn't tracked yet.
    case newsource
    /// First launch on a new Mac whose iCloud Drive already holds history from two other Macs:
    /// onboarding offers to restore it.
    case archiveRestore = "archive-restore"
    /// Like `normal`, but the last successful backup was 9 days ago (and the last push failed).
    case archiveStale = "archive-stale"
    /// Like `normal`, but iCloud Drive is off, so the archive can't be reached.
    case archiveUnavailable = "archive-unavailable"
    /// Like `normal`, but the destination is "Only on this Mac".
    case localOnly = "local-only"
    /// Like `normal`, but AgentBar hadn't scanned for 32 days before this launch.
    case archiveGap = "archive-gap"

    static func fromEnvironment() -> MockScenario {
        let raw = ProcessInfo.processInfo.environment["AGENTBAR_MOCK"]
            ?? UserDefaults.standard.string(forKey: "AgentBarMock")
        return raw.flatMap(MockScenario.init(rawValue:)) ?? .normal
    }

    /// Whether the app should present first-launch onboarding regardless of saved state.
    var forcesOnboarding: Bool { !hasIngested }

    /// Whether the scenario starts with usage already ingested (onboarding done).
    var hasIngested: Bool {
        switch self {
        case .firstrun, .empty, .archiveRestore: false
        case .normal, .newsource, .archiveStale, .archiveUnavailable, .localOnly, .archiveGap: true
        }
    }

    /// The iCloud Drive check this scenario implies. Scenarios about iCloud pin it so they look
    /// the same on every Mac; the rest use the real check.
    var iCloudCheck: ICloudDriveCheck {
        switch self {
        case .archiveUnavailable: .fixed(false)
        case .archiveRestore: .fixed(true)
        default: .system
        }
    }
}

/// Deterministic, realistic fake data shaped like the Rust core's results.
///
/// - Weekday-heavy usage with quiet weekends and a two-week vacation in August.
/// - Claude Code throughout the year, dense since November.
/// - Codex from May. Antigravity only in the last two weeks (partly unpriced).
/// The same calendar day always produces the same numbers, independent of "now".
actor MockUsageProvider: UsageProvider {
    private struct Record {
        var day: Date
        var source: SourceID
        var project: String
        var amount: UsageAmount
        var sessions: Int
    }

    private let scenario: MockScenario
    private let calendar: Calendar
    private let nowProvider: @Sendable () -> Date

    private var records: [Record] = []
    private var ingested: Bool
    private var enabled: [SourceID: Bool]
    private var names: [SourceID: String] = [:]
    private var deleted: Set<SourceID> = []
    private var newSources: Set<SourceID> = []
    private var appSettings = AppSettings(lastPriceRefresh: Date().addingTimeInterval(-3 * 3600))
    private let queryLatency: Duration
    private let ingestLatency: Duration

    // Archive state. Nothing here touches the filesystem except read-only checks of
    // a picked folder; the iCloud "archive" is entirely in memory.
    private let iCloud: ICloudDriveCheck
    private var archiveDestination: ArchiveDestination = .iCloudDrive
    /// What each destination holds: its machine folders.
    private var archives: [ArchiveDestination: [ArchiveMachine]] = [:]
    private var lastPush: Date?
    private var lastPull: Date?
    private var archiveError: String?
    private var lastScan: Date?
    private var scanGap: DateInterval?
    /// Other Macs' files in the iCloud archive that are still placeholders.
    private var iCloudPlaceholders = 0
    /// Files a move away from iCloud Drive left behind (like the core's pending copies).
    private var awaitingCopy = 0

    /// - Parameters:
    ///   - latency: Simulated time per query; previews and tests pass `.zero`.
    ///   - iCloud: Whether iCloud Drive is on; defaults to what the scenario implies.
    init(
        scenario: MockScenario = .fromEnvironment(),
        now: @escaping @Sendable () -> Date = { Date() },
        latency: Duration = .milliseconds(40),
        ingestLatency: Duration = .milliseconds(350),
        iCloud: ICloudDriveCheck? = nil
    ) {
        self.scenario = scenario
        self.nowProvider = now
        self.queryLatency = latency
        self.ingestLatency = ingestLatency
        self.iCloud = iCloud ?? scenario.iCloudCheck
        // The core persists `onboarding_completed`; scenarios that already ingested have it set.
        appSettings.onboardingCompleted = scenario.hasIngested
        var cal = Calendar(identifier: .iso8601)
        cal.timeZone = .current
        cal.locale = .current
        self.calendar = cal
        switch scenario {
        case .normal, .archiveStale, .archiveUnavailable, .localOnly, .archiveGap:
            ingested = true
            enabled = [.claude: true, .codex: true, .antigravity: true]
        case .newsource:
            ingested = true
            enabled = [.claude: true, .codex: true, .antigravity: false]
            newSources = [.antigravity]
        case .firstrun, .empty, .archiveRestore:
            ingested = false
            enabled = [.claude: false, .codex: false, .antigravity: false]
        }
        let today = Self.logicalDay(now(), rollover: 4, calendar: cal)
        if ingested { records = Self.generate(calendar: cal, today: today) }
        let archive = Self.initialArchive(scenario, now: now(), today: today, calendar: cal)
        archiveDestination = archive.destination
        archives = archive.archives
        lastPush = archive.lastPush
        lastPull = archive.lastPull
        archiveError = archive.error
        lastScan = archive.lastScan
    }

    // MARK: - Calendar helpers

    private static func logicalDay(_ date: Date, rollover: Int, calendar: Calendar) -> Date {
        calendar.startOfDay(for: date.addingTimeInterval(-Double(rollover) * 3600))
    }

    private var today: Date { Self.logicalDay(nowProvider(), rollover: appSettings.rolloverHour, calendar: calendar) }

    /// Fraction of the current logical day that has elapsed.
    private var elapsedFraction: Double {
        let start = today.addingTimeInterval(Double(appSettings.rolloverHour) * 3600)
        return min(max(nowProvider().timeIntervalSince(start) / 86_400, 0), 1)
    }

    private func weekdayIndex(_ day: Date) -> Int { calendar.mondayFirstWeekday(of: day) }

    private func addDays(_ n: Int, to day: Date) -> Date { calendar.date(byAdding: .day, value: n, to: day)! }

    private func weekStart(_ day: Date) -> Date {
        calendar.dateInterval(of: .weekOfYear, for: day)!.start
    }

    // MARK: - Generation

    /// SplitMix64 hash → [0, 1).
    private static func rand(_ a: Int, _ b: Int, _ c: Int = 0) -> Double {
        var z = UInt64(bitPattern: Int64(a &* 1_000_003 &+ b &* 7919 &+ c &* 31)) &+ 0x9E37_79B9_7F4A_7C15
        z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
        z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
        z = z ^ (z >> 31)
        return Double(z >> 11) / Double(1 << 53)
    }

    private static let projects: [(path: String, weight: [SourceID: Double])] = [
        ("~/code/agentbar", [.claude: 5, .codex: 3, .antigravity: 4]),
        ("~/code/tokscale", [.claude: 2, .codex: 3, .antigravity: 1]),
        ("~/code/kurtbuilds.com", [.claude: 2, .codex: 1, .antigravity: 0]),
        ("~/code/ledger-api", [.claude: 3, .codex: 4, .antigravity: 2]),
        ("~/dotfiles", [.claude: 1, .codex: 0.5, .antigravity: 0]),
        ("(unknown)", [.claude: 0.4, .codex: 0.2, .antigravity: 0.5]),
    ]

    /// Most recent `month`/1 that is at least `minDaysAgo` before `today`.
    private static func anchor(month: Int, today: Date, minDaysAgo: Int, calendar: Calendar) -> Date {
        var year = calendar.component(.year, from: today)
        while true {
            let d = calendar.date(from: DateComponents(year: year, month: month, day: 1))!
            if calendar.dateComponents([.day], from: d, to: today).day! >= minDaysAgo { return d }
            year -= 1
        }
    }

    private static func generate(calendar: Calendar, today: Date) -> [Record] {
        let start = calendar.date(byAdding: .day, value: -420, to: today)!
        let codexStart = anchor(month: 5, today: today, minDaysAgo: 120, calendar: calendar)
        let claudeDense = anchor(month: 11, today: today, minDaysAgo: 25, calendar: calendar)
        let antigravityStart = calendar.date(byAdding: .day, value: -13, to: today)!
        let vacation = anchor(month: 8, today: today, minDaysAgo: 30, calendar: calendar)
        let vacationRange = calendar.date(byAdding: .day, value: 3, to: vacation)!...calendar.date(byAdding: .day, value: 17, to: vacation)!

        var out: [Record] = []
        var day = start
        while day <= today {
            defer { day = calendar.date(byAdding: .day, value: 1, to: day)! }
            if vacationRange.contains(day) { continue }
            // Stable per-calendar-day seed.
            let seed = Int(day.timeIntervalSince1970 / 86_400)
            let weekday = calendar.mondayFirstWeekday(of: day)
            let weekend = weekday >= 5
            let busyness = 0.7 + 0.6 * rand(seed, 99)  // shared "how busy was I" factor

            for source in SourceID.allCases {
                let sIdx = SourceID.allCases.firstIndex(of: source)! + 1
                let (activeP, mean): (Double, Double)
                switch source {
                case .claude:
                    if day >= claudeDense {
                        (activeP, mean) = weekend ? (0.45, 14) : (0.97, 38)
                    } else {
                        (activeP, mean) = weekend ? (0.15, 4) : (0.6, 9)
                    }
                case .codex:
                    guard day >= codexStart else { continue }
                    (activeP, mean) = weekend ? (0.2, 4) : (0.75, 11)
                case .antigravity:
                    guard day >= antigravityStart else { continue }
                    (activeP, mean) = weekend ? (0.3, 2) : (0.85, 5)
                }
                guard rand(seed, sIdx, 1) < activeP else { continue }
                // Roughly log-normal spread around the mean.
                let spread = exp((rand(seed, sIdx, 2) - 0.5) * 1.6)
                var cost = mean * spread * busyness
                if day == today { cost *= 1.1 }

                // Split across 1–3 projects by weight.
                let weighted = projects.filter { ($0.weight[source] ?? 0) > 0 }
                let count = 1 + Int(rand(seed, sIdx, 3) * 3)
                var picks: [(String, Double)] = []
                for i in 0..<count {
                    let total = weighted.reduce(0) { $0 + $1.weight[source]! }
                    var r = rand(seed, sIdx, 10 + i) * total
                    var chosen = weighted[0].path
                    for p in weighted {
                        r -= p.weight[source]!
                        if r <= 0 { chosen = p.path; break }
                    }
                    picks.append((chosen, 0.3 + rand(seed, sIdx, 20 + i)))
                }
                let shareSum = picks.reduce(0) { $0 + $1.1 }
                for (path, share) in picks {
                    let c = cost * share / shareSum
                    out.append(Record(
                        day: day, source: source, project: path,
                        amount: amount(for: source, cost: c, seed: seed &+ path.count),
                        sessions: 1 + Int(rand(seed, sIdx, 30 + path.count) * c / 6)))
                }
            }
        }
        return out
    }

    private static func amount(for source: SourceID, cost: Double, seed: Int) -> UsageAmount {
        let jitter = 0.85 + 0.3 * rand(seed, 7)
        func t(_ perDollar: Double) -> UInt64 { UInt64(max(0, perDollar * cost * jitter)) }
        switch source {
        case .claude:
            return UsageAmount(
                costUSD: cost,
                tokens: TokenCounts(
                    input: t(10_000), output: t(10_000), reasoning: 0, cacheRead: t(800_000),
                    cacheWrite5m: t(36_000), cacheWrite1h: t(12_000)),
                unpricedTokens: 0, events: UInt64(cost * 3) + 1)
        case .codex:
            return UsageAmount(
                costUSD: cost,
                tokens: TokenCounts(
                    input: t(240_000), output: t(25_000), reasoning: t(15_000), cacheRead: t(2_400_000),
                    cacheWrite5m: 0, cacheWrite1h: 0),
                unpricedTokens: 0, events: UInt64(cost * 4) + 1)
        case .antigravity:
            // About a third of Antigravity calls use an internal model id with no known price.
            let tokens = TokenCounts(
                input: t(320_000), output: t(50_000), reasoning: t(20_000), cacheRead: t(800_000),
                cacheWrite5m: 0, cacheWrite1h: 0)
            let unpriced = UInt64(Double(tokens.total) * 0.33)
            return UsageAmount(costUSD: cost * 0.67, tokens: tokens, unpricedTokens: unpriced, events: UInt64(cost * 5) + 1)
        }
    }

    // MARK: - Filtering

    private func included(_ r: Record, _ q: UsageQuery) -> Bool {
        if let s = q.source { if r.source != s { return false } } else if enabled[r.source] != true { return false }
        if let since = q.range.since, r.day < since { return false }
        if let until = q.range.until, r.day > until { return false }
        return true
    }

    /// Records with today's amounts scaled to the elapsed part of the day.
    private func visible(_ q: UsageQuery) -> [Record] {
        let today = self.today
        let fraction = elapsedFraction
        return records.compactMap { r in
            guard included(r, q), r.day <= today else { return nil }
            guard r.day == today else { return r }
            var r = r
            let f = max(fraction, 0.05)
            r.amount = scaled(r.amount, f)
            return r
        }
    }

    private func scaled(_ a: UsageAmount, _ f: Double) -> UsageAmount {
        func s(_ v: UInt64) -> UInt64 { UInt64(Double(v) * f) }
        return UsageAmount(
            costUSD: a.costUSD * f,
            tokens: TokenCounts(
                input: s(a.tokens.input), output: s(a.tokens.output), reasoning: s(a.tokens.reasoning),
                cacheRead: s(a.tokens.cacheRead), cacheWrite5m: s(a.tokens.cacheWrite5m),
                cacheWrite1h: s(a.tokens.cacheWrite1h)),
            unpricedTokens: s(a.unpricedTokens), events: max(1, s(a.events)))
    }

    private func byDay(_ q: UsageQuery) -> [Date: UsageAmount] {
        var out: [Date: UsageAmount] = [:]
        for r in visible(q) { out[r.day, default: .zero] += r.amount }
        return out
    }

    /// Simulated query time. Throws `CancellationError` if the calling task is cancelled, like a
    /// real provider should, instead of swallowing it.
    private func latency(_ duration: Duration? = nil) async throws {
        let d = duration ?? queryLatency
        if d > .zero { try await Task.sleep(for: d) }
        try Task.checkCancellation()
    }

    // MARK: - Queries

    /// The gauge baseline rules, applied to one source or to all enabled sources. The first qualifying mode wins;
    /// today and zero-usage days never count toward a baseline.
    func gauge(unit: DisplayUnit, source: SourceID?) async throws -> GaugeState {
        try await latency()
        let today = self.today
        let days = byDay(UsageQuery(source: source)).filter { $0.value.value(unit) > 0 }
        let todayValue = days[today]?.value(unit) ?? 0
        func mean(_ ds: [Date]) -> Double {
            ds.reduce(0) { $0 + (days[$1]?.value(unit) ?? 0) } / Double(ds.count)
        }
        func state(_ mode: BaselineMode, _ baselineDays: [Date]) -> GaugeState {
            let baseline = mean(baselineDays)
            return GaugeState(
                fill: todayValue / baseline, mode: mode, unit: unit, today: todayValue,
                baseline: baseline, baselineDays: baselineDays.sorted(), day: today)
        }

        // 1. Weekday mode: history spanning ≥ 28 days, and ≥ 2 active days of today's weekday
        //    among the trailing 28 (today − 7, −14, −21, −28).
        let firstPastDay = days.keys.filter { $0 < today }.min()
        let span = firstPastDay.flatMap { calendar.dateComponents([.day], from: $0, to: today).day } ?? 0
        if span >= 28 {
            let sameWeekday = (1...4).map { addDays(-7 * $0, to: today) }.filter { days[$0] != nil }
            if sameWeekday.count >= 2 { return state(.weekday4w, sameWeekday) }
        }
        // 2. Trailing-7 mode: ≥ 1 active day in the trailing 7.
        let trailing = (1...7).map { addDays(-$0, to: today) }.filter { days[$0] != nil }
        if !trailing.isEmpty { return state(.trailing7d, trailing) }
        // 3. Time-of-day mode: no usable history.
        return GaugeState(
            fill: elapsedFraction, mode: .timeOfDay, unit: unit, today: todayValue,
            baseline: nil, baselineDays: [], day: today)
    }

    func summary(_ query: UsageQuery) async throws -> UsageSummary {
        try await latency()
        let today = self.today
        let week = weekStart(today)
        let month = calendar.dateInterval(of: .month, for: today)!.start
        var s = UsageSummary.empty
        var q = query
        q.range = .all
        for r in visible(q) {
            s.allTime += r.amount
            if r.day >= month { s.thisMonth += r.amount }
            if r.day >= week { s.thisWeek += r.amount }
            if r.day == today { s.today += r.amount }
            s.firstEvent = min(s.firstEvent ?? r.day, r.day)
            s.lastEvent = max(s.lastEvent ?? r.day, r.day)
        }
        if s.lastEvent == today { s.lastEvent = nowProvider().addingTimeInterval(-11 * 60) }
        return s
    }

    func daily(_ query: UsageQuery) async throws -> [UsageDay] {
        try await latency()
        return byDay(query).map { UsageDay(day: $0.key, amount: $0.value) }.sorted { $0.day < $1.day }
    }

    func weekly(_ query: UsageQuery) async throws -> [UsageWeek] {
        try await latency()
        var weeks: [Date: [SourceID: UsageAmount]] = [:]
        let rows = visible(query)
        for r in rows { weeks[weekStart(r.day), default: [:]][r.source, default: .zero] += r.amount }
        guard let firstWeek = query.range.since.map(weekStart) ?? weeks.keys.min() else { return [] }
        let lastWeek = weekStart(min(query.range.until ?? today, today))
        var out: [UsageWeek] = []
        var w = firstWeek
        while w <= lastWeek {
            let split = (weeks[w] ?? [:]).map { SourceUsage(source: $0.key, amount: $0.value) }.sorted { $0.source < $1.source }
            out.append(UsageWeek(weekStart: w, amount: split.reduce(.zero) { $0 + $1.amount }, bySource: split))
            w = addDays(7, to: w)
        }
        return out
    }

    func weekdayAverages(_ query: UsageQuery) async throws -> [WeekdayAverage] {
        try await latency()
        var sums = Array(repeating: (cost: 0.0, tokens: 0.0, days: 0), count: 7)
        for (day, a) in byDay(query) where !a.isZero {
            let i = weekdayIndex(day)
            sums[i].cost += a.costUSD
            sums[i].tokens += Double(a.tokens.metricTokens)
            sums[i].days += 1
        }
        return sums.enumerated().map { i, s in
            WeekdayAverage(
                weekday: i, avgCostUSD: s.days > 0 ? s.cost / Double(s.days) : 0,
                avgMetricTokens: s.days > 0 ? s.tokens / Double(s.days) : 0, activeDays: s.days)
        }
    }

    func heatmap(_ query: UsageQuery, unit: DisplayUnit) async throws -> [HeatmapCell] {
        try await latency()
        let days = byDay(query)
        guard let since = query.range.since ?? days.keys.min() else { return [] }
        let until = min(query.range.until ?? today, today)
        let maxValue = days.values.map { $0.value(unit) }.max() ?? 0
        var out: [HeatmapCell] = []
        var d = since
        while d <= until {
            let a = days[d] ?? .zero
            let v = a.value(unit)
            let level: Int
            if v <= 0 || maxValue <= 0 { level = 0 }
            else if v >= 0.75 * maxValue { level = 4 }
            else if v >= 0.5 * maxValue { level = 3 }
            else if v >= 0.25 * maxValue { level = 2 }
            else { level = 1 }
            out.append(HeatmapCell(day: d, amount: a, level: level))
            d = addDays(1, to: d)
        }
        return out
    }

    func projects(_ query: UsageQuery) async throws -> [ProjectUsage] {
        try await latency()
        var map: [String: ProjectUsage] = [:]
        for r in visible(query) {
            let name = r.project == "(unknown)" ? "(unknown)" : (r.project as NSString).lastPathComponent
            var p = map[r.project] ?? ProjectUsage(path: r.project, name: name, amount: .zero, sessions: 0, lastActive: r.day)
            p.amount += r.amount
            p.sessions += r.sessions
            let active = r.day == today ? nowProvider().addingTimeInterval(-11 * 60) : r.day.addingTimeInterval(17.5 * 3600)
            p.lastActive = max(p.lastActive, active)
            map[r.project] = p
        }
        return map.values.sorted { $0.amount.costUSD > $1.amount.costUSD }
    }

    // MARK: - Sources

    private func isDetected(_ s: SourceID) -> Bool {
        switch scenario {
        case .empty: false
        case .firstrun, .archiveRestore: s != .antigravity
        case .normal, .newsource, .archiveStale, .archiveUnavailable, .localOnly, .archiveGap: true
        }
    }

    private static let mockPaths: [SourceID: [String]] = [
        .claude: ["~/.claude/projects", "~/Library/Application Support/Claude/claude-code-sessions"],
        .codex: ["~/.codex/sessions", "~/.codex/archived_sessions"],
        .antigravity: ["~/.gemini/antigravity-cli/conversations"],
    ]

    private static let mockFileCounts: [SourceID: Int] = [.claude: 1_284, .codex: 412, .antigravity: 9]

    private func status(_ s: SourceID) -> SourceStatus {
        let detected = isDetected(s)
        let mine = records.filter { $0.source == s }
        var first = mine.map(\.day).min()
        var last = mine.map(\.day).max()
        if !ingested && detected {
            // Not ingested yet: report what a scan of the files would show.
            let generated = Self.generate(calendar: calendar, today: today).filter { $0.source == s }
            first = generated.map(\.day).min()
            last = generated.map(\.day).max()
        }
        if s == .claude, detected, let l = last {
            // Claude keeps ~30 days of transcripts on disk by default.
            first = max(first ?? l, addDays(-30, to: today))
        }
        return SourceStatus(
            source: s, displayName: names[s] ?? s.defaultName,
            paths: detected ? Self.mockPaths[s]! : [], fileCount: detected ? Self.mockFileCounts[s]! : 0,
            firstEvent: first, lastEvent: last, detected: detected, enabled: enabled[s] ?? false,
            isNew: newSources.contains(s), storedEvents: Int(mine.reduce(0) { $0 + $1.amount.events }))
    }

    func sources() async throws -> [SourceStatus] {
        SourceID.allCases.map(status)
    }

    func detectedSources() async throws -> [SourceStatus] {
        try await latency()
        return SourceID.allCases.map(status)
    }

    func setSourceEnabled(_ source: SourceID, enabled on: Bool) async throws {
        enabled[source] = on
        newSources.remove(source)
    }

    func renameSource(_ source: SourceID, to name: String) async throws {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        names[source] = trimmed.isEmpty ? nil : trimmed
    }

    func deleteSourceData(_ source: SourceID) async throws {
        records.removeAll { $0.source == source }
        deleted.insert(source)
    }

    // MARK: - Ingest and settings

    func refresh() async throws -> RefreshReport {
        try await latency(ingestLatency)
        var added = 0
        if !ingested && scenario != .empty && enabled.values.contains(true) {
            ingested = true
            records = Self.generate(calendar: calendar, today: today).filter { enabled[$0.source] == true }
            added = records.count
        } else if ingested {
            // Re-ingesting a source whose data was deleted brings back only what's still on disk.
            let all = Self.generate(calendar: calendar, today: today)
            for s in SourceID.allCases where enabled[s] == true && !records.contains(where: { $0.source == s }) {
                var restored = all.filter { $0.source == s }
                if deleted.contains(s) { restored.removeAll { $0.day < addDays(-30, to: today) } }
                records += restored
                added += restored.count
            }
        }
        recordScan()
        // The core pushes after an ingest that changed rows (debounced); the mock pushes at once.
        if added > 0, archiveDestination != .thisMacOnly, availability(of: archiveDestination).isAvailable {
            push()
        }
        return RefreshReport(newEvents: added, filesScanned: enabled.filter(\.value).count * 40, finishedAt: Date())
    }

    func settings() async throws -> AppSettings { appSettings }

    func updateSettings(_ settings: AppSettings) async throws {
        // The refresh time belongs to the price refresh, like in the core.
        let last = appSettings.lastPriceRefresh
        appSettings = settings
        appSettings.lastPriceRefresh = last
    }

    /// Accepts any JSON object; prices never change in the mock.
    func applyModelsDev(_ json: Data) async throws -> Bool {
        guard (try? JSONSerialization.jsonObject(with: json)) is [String: Any] else {
            throw CocoaError(.coderReadCorrupt)
        }
        appSettings.lastPriceRefresh = nowProvider()
        return false
    }

    // MARK: - Archive

    /// Starting archive state per scenario.
    private struct InitialArchive {
        var destination: ArchiveDestination = .iCloudDrive
        var archives: [ArchiveDestination: [ArchiveMachine]] = [:]
        var lastPush: Date?
        var lastPull: Date?
        var error: String?
        var lastScan: Date?
    }

    // Fixed, synthetic machine ids and generic model names (no real machine data).
    private static let thisMacID = "6F1C2A9E-0B7D-4E43-9A51-3C8D2E7F1A04"

    private static func machine(
        _ id: String, _ name: String, thisMac: Bool = false, lastPush: Date?, firstDay: Date?, lastDay: Date?
    ) -> ArchiveMachine {
        ArchiveMachine(id: id, name: name, isThisMac: thisMac, lastPush: lastPush, firstDay: firstDay, lastDay: lastDay)
    }

    private static func initialArchive(
        _ scenario: MockScenario, now: Date, today: Date, calendar: Calendar
    ) -> InitialArchive {
        func daysAgo(_ n: Double) -> Date { now.addingTimeInterval(-n * 86_400) }
        func day(_ n: Int) -> Date { calendar.date(byAdding: .day, value: -n, to: today)! }
        let since = anchor(month: 5, today: today, minDaysAgo: 120, calendar: calendar)
        let first = calendar.date(byAdding: .day, value: -420, to: today)!

        var a = InitialArchive()
        switch scenario {
        case .firstrun, .empty:
            break
        case .archiveRestore:
            // A new Mac: iCloud Drive already holds two other Macs' history.
            a.archives[.iCloudDrive] = [
                machine("A3E0D1C4-5B6F-4782-9C1D-2E3F4A5B6C7D", "MacBook Air", lastPush: daysAgo(1.2), firstDay: first, lastDay: day(1)),
                machine("0D9C8B7A-6E5F-4D3C-8B2A-1F0E9D8C7B6A", "Mac Studio", lastPush: daysAgo(64), firstDay: since, lastDay: day(64)),
            ]
        case .localOnly:
            a.destination = .thisMacOnly
            a.lastScan = now.addingTimeInterval(-3 * 3600)
        case .normal, .newsource, .archiveStale, .archiveUnavailable, .archiveGap:
            let lastPush: Date = switch scenario {
            case .archiveStale: daysAgo(9.3)
            case .archiveUnavailable: daysAgo(3.1)
            default: now.addingTimeInterval(-2 * 3600)
            }
            a.lastPush = lastPush
            a.lastPull = scenario == .archiveStale ? daysAgo(9.3) : now.addingTimeInterval(-40 * 60)
            a.archives[.iCloudDrive] = [
                machine(thisMacID, "MacBook Pro", thisMac: true, lastPush: lastPush, firstDay: first, lastDay: day(0)),
                machine("B7C6D5E4-F3A2-4B1C-9D8E-7F6A5B4C3D2E", "Mac mini", lastPush: daysAgo(1.1), firstDay: since, lastDay: day(1)),
            ]
            switch scenario {
            case .archiveStale: a.error = "iCloud Drive is full. Free up space or choose another destination."
            case .archiveUnavailable: a.error = "iCloud Drive is off."
            default: break
            }
            // In `archive-gap` the launch ingest ends a 32-day gap.
            a.lastScan = scenario == .archiveGap ? daysAgo(32) : now.addingTimeInterval(-3 * 3600)
        }
        return a
    }

    /// Read-only reachability check. The mock never creates or writes anything.
    private func availability(of destination: ArchiveDestination) -> ArchiveAvailability {
        switch destination {
        case .thisMacOnly, .webService:
            return .notApplicable
        case .iCloudDrive:
            return iCloud.isAvailable() ? .available : .unavailable(.iCloudDriveOff)
        case .folder(let path):
            var isDirectory: ObjCBool = false
            guard FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory), isDirectory.boolValue else {
                return .unavailable(.folderMissing)
            }
            return FileManager.default.isWritableFile(atPath: path) ? .available : .unavailable(.readOnly)
        }
    }

    private func location(of destination: ArchiveDestination) -> String? {
        switch destination {
        case .iCloudDrive: ICloudDriveCheck.archiveDirectory.path
        case .folder(let path): (path as NSString).appendingPathComponent("AgentBar")
        case .webService, .thisMacOnly: nil
        }
    }

    /// Records an ingest; remembers a 25+ day gap it ends.
    private func recordScan() {
        let now = nowProvider()
        if let last = lastScan, now.timeIntervalSince(last) >= 25 * 86_400 {
            scanGap = DateInterval(start: last, end: now)
        }
        lastScan = now
    }

    /// "Writes" this Mac's snapshots (in memory). Returns the number of month files.
    @discardableResult
    private func push() -> Int {
        let now = nowProvider()
        var machines = archives[archiveDestination] ?? []
        let days = records.map(\.day)
        let isFirstPush = !machines.contains { $0.isThisMac }
        machines.removeAll { $0.isThisMac }
        // Like the core: a Mac with no history writes nothing and isn't listed.
        if let first = days.min(), let last = days.max() {
            machines.insert(
                Self.machine(Self.thisMacID, "MacBook Pro", thisMac: true, lastPush: now, firstDay: first, lastDay: last),
                at: 0)
        }
        archives[archiveDestination] = machines
        lastPush = now
        archiveError = nil
        guard let first = days.min() else { return 0 }
        // The first push writes every month; later pushes only the current one.
        return isFirstPush ? (calendar.dateComponents([.month], from: first, to: today).month ?? 0) + 1 : 1
    }

    func archiveStatus() async throws -> ArchiveStatus {
        try await latency()
        let machines = archives[archiveDestination] ?? []
        return ArchiveStatus(
            destination: archiveDestination, location: location(of: archiveDestination),
            availability: availability(of: archiveDestination), lastPush: lastPush, lastPull: lastPull,
            lastError: archiveError, machines: machines, hasExistingArchive: !machines.isEmpty,
            filesNotDownloaded: archiveDestination == .iCloudDrive ? iCloudPlaceholders : 0,
            filesAwaitingCopy: archiveDestination == .thisMacOnly ? 0 : awaitingCopy,
            lastScan: lastScan, scanGap: scanGap)
    }

    func probeArchiveDestination(_ destination: ArchiveDestination) async throws -> ArchiveProbe {
        try await latency()
        let availability = availability(of: destination)
        var existing: ExistingArchive?
        if availability.isAvailable, let machines = archives[destination], !machines.isEmpty {
            // Events in the archive: what a restore would import.
            let archived = ingested ? records : Self.generate(calendar: calendar, today: today)
            existing = ExistingArchive(
                machines: machines, firstDay: machines.compactMap(\.firstDay).min(),
                events: Int(archived.reduce(0) { $0 + $1.amount.events }))
        }
        return ArchiveProbe(destination: destination, availability: availability, existing: existing)
    }

    func setArchiveDestination(
        _ destination: ArchiveDestination, progress: @escaping @Sendable (Int) -> Void
    ) async throws -> ArchiveMoveReport {
        guard destination.isSupported else { throw ArchiveError.unsupportedDestination }
        guard destination != archiveDestination else { return ArchiveMoveReport() }
        if destination != .thisMacOnly, let reason = availability(of: destination).unavailableReason {
            throw ArchiveError.destinationUnavailable(reason)
        }
        // Moving away from iCloud: placeholders "don't download" in time and are left pending.
        let leaving = archiveDestination == .iCloudDrive && destination != .thisMacOnly ? iCloudPlaceholders : 0
        if leaving > 0 { progress(leaving) }
        // Copy the existing archive files over before switching (simulated).
        try await latency(ingestLatency)
        let old = archives[archiveDestination] ?? []
        archiveDestination = destination
        lastPull = nil
        archiveError = nil
        // Back in iCloud Drive, the left-behind files are there already.
        awaitingCopy = destination == .iCloudDrive ? 0 : awaitingCopy + leaving
        guard destination != .thisMacOnly else {
            lastPush = nil
            return ArchiveMoveReport()
        }
        var merged = archives[destination] ?? []
        for m in old where !merged.contains(where: { $0.id == m.id }) { merged.append(m) }
        archives[destination] = merged
        if ingested { push() } else { lastPush = nil }
        return ArchiveMoveReport(copied: old.count, awaitingDownload: awaitingCopy)
    }

    /// Simulates "Optimize Mac Storage": `count` of other Macs' files in iCloud are placeholders.
    func setICloudPlaceholders(_ count: Int) { iCloudPlaceholders = count }

    /// Simulates iCloud finishing its downloads: the next pull copies what a move left behind.
    func finishICloudDownloads() { iCloudPlaceholders = 0 }

    func backUpNow() async throws -> ArchivePushReport {
        try reachableDestination()
        try await latency(ingestLatency)
        return ArchivePushReport(filesWritten: push(), finishedAt: nowProvider())
    }

    func pullArchive() async throws -> ArchivePullReport {
        try reachableDestination()
        try await latency(ingestLatency)
        let others = (archives[archiveDestination] ?? []).filter { !$0.isThisMac }
        var imported = 0
        if !ingested && !others.isEmpty {
            // Restore into an empty store: the other Macs' history, before any local scan.
            ingested = true
            records = Self.generate(calendar: calendar, today: today)
            imported = Int(records.reduce(0) { $0 + $1.amount.events })
        }
        lastPull = nowProvider()
        archiveError = nil
        // Like the core: left-behind files are copied once iCloud has downloaded them.
        if iCloudPlaceholders == 0 { awaitingCopy = 0 }
        return ArchivePullReport(importedEvents: imported, machines: others.count, finishedAt: nowProvider())
    }

    /// Throws (and records the error, like the core does) unless the destination can be used.
    private func reachableDestination() throws {
        guard archiveDestination != .thisMacOnly else { throw ArchiveError.noArchive }
        if let reason = availability(of: archiveDestination).unavailableReason {
            archiveError = ArchiveError.destinationUnavailable(reason).localizedDescription
            throw ArchiveError.destinationUnavailable(reason)
        }
    }
}
