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
    /// Like `normal`, but the last successful upload to iCloud was 9 days ago (and the last
    /// attempt failed).
    case syncStale = "sync-stale"
    /// Like `normal`, but the Mac isn't signed in to iCloud.
    case iCloudOff = "icloud-off"
    /// Like `normal`, but iCloud sync is turned off.
    case syncOff = "sync-off"
    /// Like `normal`, but AgentBar hadn't scanned for 32 days before this launch.
    case scanGap = "scan-gap"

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
        case .firstrun, .empty: false
        case .normal, .newsource, .syncStale, .iCloudOff, .syncOff, .scanGap: true
        }
    }

    /// The iCloud account this scenario simulates (see `MockCloudSync`).
    var iCloudAccount: ICloudAccount { self == .iCloudOff ? .noAccount : .available }

    /// Whether iCloud sync starts out on.
    var syncEnabled: Bool { self != .syncOff }
}

/// iCloud sync for mock scenarios: reports the scenario's account and does nothing else.
actor MockCloudSync: CloudSyncing {
    let account: ICloudAccount
    private(set) var started = false
    private(set) var syncs = 0
    private(set) var localChanges = 0

    init(account: ICloudAccount = .available) { self.account = account }

    func start() async { started = true }
    func stop(forget: Bool) async { started = false }
    func localDataChanged() async { localChanges += 1 }
    func syncNow() async throws { syncs += 1 }
    func accountStatus() async -> ICloudAccount { account }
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

    // Sync state, entirely in memory.
    private var sync = SyncStatus()

    // tokscale: a synthetic sign-in, no real account.
    private var tokscale = TokscaleStatus(signedIn: true, username: "example")

    /// Signs the mock in or out of tokscale (tests).
    func setTokscaleSignedIn(_ signedIn: Bool) {
        tokscale.signedIn = signedIn
        tokscale.username = signedIn ? "example" : nil
    }

    /// - Parameters:
    ///   - latency: Simulated time per query; previews and tests pass `.zero`.
    init(
        scenario: MockScenario = .fromEnvironment(),
        now: @escaping @Sendable () -> Date = { Date() },
        latency: Duration = .milliseconds(40),
        ingestLatency: Duration = .milliseconds(350)
    ) {
        self.scenario = scenario
        self.nowProvider = now
        self.queryLatency = latency
        self.ingestLatency = ingestLatency
        // The core persists `onboarding_completed`; scenarios that already ingested have it set.
        appSettings.onboardingCompleted = scenario.hasIngested
        var cal = Calendar(identifier: .iso8601)
        cal.timeZone = .current
        cal.locale = .current
        self.calendar = cal
        switch scenario {
        case .normal, .syncStale, .iCloudOff, .syncOff, .scanGap:
            ingested = true
            enabled = [.claude: true, .codex: true, .antigravity: true]
        case .newsource:
            ingested = true
            enabled = [.claude: true, .codex: true, .antigravity: false]
            newSources = [.antigravity]
        case .firstrun, .empty:
            ingested = false
            enabled = [.claude: false, .codex: false, .antigravity: false]
        }
        let today = Self.logicalDay(now(), rollover: 4, calendar: cal)
        if ingested { records = Self.generate(calendar: cal, today: today) }
        sync = Self.initialSync(scenario, now: now(), today: today, calendar: cal)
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
            sums[i].tokens += Double(a.tokens.total)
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
        case .firstrun: s != .antigravity
        case .normal, .newsource, .syncStale, .iCloudOff, .syncOff, .scanGap: true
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
        // New rows wait for upload until `MockCloudSync` would have sent them.
        if added > 0, scenario.iCloudAccount.isAvailable, scenario.syncEnabled, scenario != .syncStale {
            sync.lastUpload = nowProvider()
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

    // MARK: - tokscale

    func tokscaleSubmission() async throws -> TokscaleSubmission? {
        guard tokscale.signedIn else { return nil }
        let days = Set(records.filter { enabled[$0.source] ?? false }.map(\.day)).count
        return TokscaleSubmission(
            url: URL(string: "https://tokscale.example/api/submit")!, token: "mock-token",
            username: tokscale.username, deviceID: "mock-device", body: Data(#"{"contributions":[]}"#.utf8),
            days: days, totalTokens: 0, totalCost: 0)
    }

    func tokscaleStatus() async throws -> TokscaleStatus { tokscale }

    func recordTokscaleResult(error: String?) async throws {
        let now = nowProvider()
        tokscale.lastAttempt = now
        tokscale.lastError = error
        if error == nil { tokscale.lastSuccess = now }
    }

    // MARK: - Sync

    // A fixed, synthetic machine id and a generic name (no real machine data).
    private static let otherMacID = "0A3E8C51-7D24-4B9F-8E06-5F2B1C9D4A77"

    private static func initialSync(_ scenario: MockScenario, now: Date, today: Date, calendar: Calendar) -> SyncStatus {
        let daysAgo = { (d: Double) in now.addingTimeInterval(-d * 86_400) }
        var s = SyncStatus()
        guard scenario.hasIngested else { return s }
        s.lastScan = scenario == .scanGap ? daysAgo(32) : now.addingTimeInterval(-3 * 3600)
        guard scenario.syncEnabled else { return s }
        s.otherMacs = [
            SyncedMac(
                id: otherMacID, name: "Mac Studio", lastSeen: daysAgo(0.2),
                firstDay: calendar.date(byAdding: .day, value: -120, to: today), lastDay: today, events: 4_812),
        ]
        switch scenario {
        case .syncStale:
            s.lastUpload = daysAgo(9.3)
            s.lastDownload = daysAgo(9.3)
            s.pendingRollups = 212
            s.lastError = "Your iCloud storage is full."
        case .iCloudOff:
            s.lastUpload = daysAgo(3.1)
            s.lastDownload = daysAgo(3.1)
            s.pendingRollups = 54
        default:
            s.lastUpload = now.addingTimeInterval(-40 * 60)
            s.lastDownload = now.addingTimeInterval(-40 * 60)
        }
        return s
    }

    /// Records an ingest; remembers a 25+ day gap it ends.
    private func recordScan() {
        let now = nowProvider()
        if let last = sync.lastScan, now.timeIntervalSince(last) >= 25 * 86_400 {
            sync.scanGap = DateInterval(start: last, end: now)
        }
        sync.lastScan = now
    }

    func syncStatus() async throws -> SyncStatus {
        try await latency()
        return sync
    }
}
