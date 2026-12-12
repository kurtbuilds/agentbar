import Foundation

// App-native mirrors of the Rust core's query results (crates/agentbar-core/src/query.rs).
// Names deliberately differ from the Rust/UniFFI types (`DayPoint`, `Summary`, `Gauge`, ...)
// so the integration adapter can map one onto the other without collisions.
//
// Day semantics: a "logical day" (rollover-hour shifted) is represented as the
// `Date` of local midnight that starts that calendar date in `Calendar.current`.

/// A tracked provider. Raw values match the core's `SourceKind::id()`.
enum SourceID: String, CaseIterable, Codable, Sendable, Hashable, Identifiable, Comparable {
    case claude
    case codex
    case antigravity

    var id: String { rawValue }

    /// Default display name (the user may rename a source in Settings).
    var defaultName: String {
        switch self {
        case .claude: "Claude Code"
        case .codex: "Codex"
        case .antigravity: "Antigravity"
        }
    }

    static func < (lhs: SourceID, rhs: SourceID) -> Bool {
        allCases.firstIndex(of: lhs)! < allCases.firstIndex(of: rhs)!
    }
}

extension Calendar {
    /// 0 = Monday … 6 = Sunday, regardless of the calendar's `firstWeekday`.
    func mondayFirstWeekday(of date: Date) -> Int {
        (component(.weekday, from: date) + 5) % 7
    }
}

/// Which number the UI shows. Mirrors the core's `Metric`.
enum DisplayUnit: String, CaseIterable, Codable, Sendable, Identifiable {
    case cost
    case tokens
    var id: String { rawValue }
}

/// Token counts, normalized like the core's `TokenBreakdown`
/// (`input` is non-cached, `output` excludes reasoning).
struct TokenCounts: Hashable, Sendable {
    var input: UInt64 = 0
    var output: UInt64 = 0
    var reasoning: UInt64 = 0
    var cacheRead: UInt64 = 0
    var cacheWrite5m: UInt64 = 0
    var cacheWrite1h: UInt64 = 0

    static let zero = TokenCounts()

    /// Every token, including cache reads: the "tokens" metric used by the gauge and charts.
    var total: UInt64 { input + output + reasoning + cacheRead + cacheWrite5m + cacheWrite1h }
    var cacheWrite: UInt64 { cacheWrite5m + cacheWrite1h }

    static func + (a: TokenCounts, b: TokenCounts) -> TokenCounts {
        TokenCounts(
            input: a.input + b.input, output: a.output + b.output, reasoning: a.reasoning + b.reasoning,
            cacheRead: a.cacheRead + b.cacheRead, cacheWrite5m: a.cacheWrite5m + b.cacheWrite5m,
            cacheWrite1h: a.cacheWrite1h + b.cacheWrite1h)
    }

    static func += (a: inout TokenCounts, b: TokenCounts) { a = a + b }
}

/// A summed quantity of usage. Mirrors the core's `Amount`.
struct UsageAmount: Hashable, Sendable {
    /// Sum of priced events only (USD).
    var costUSD: Double = 0
    var tokens: TokenCounts = .zero
    /// Tokens belonging to events with no known price; non-zero means `costUSD` is a lower bound.
    var unpricedTokens: UInt64 = 0
    var events: UInt64 = 0

    static let zero = UsageAmount()

    var isZero: Bool { events == 0 && tokens.total == 0 }

    func value(_ unit: DisplayUnit) -> Double {
        switch unit {
        case .cost: costUSD
        case .tokens: Double(tokens.total)
        }
    }

    static func + (a: UsageAmount, b: UsageAmount) -> UsageAmount {
        UsageAmount(
            costUSD: a.costUSD + b.costUSD, tokens: a.tokens + b.tokens,
            unpricedTokens: a.unpricedTokens + b.unpricedTokens, events: a.events + b.events)
    }

    static func += (a: inout UsageAmount, b: UsageAmount) { a = a + b }
}

/// Inclusive range of logical days; `nil` bounds are open.
struct DayRange: Hashable, Sendable {
    var since: Date?
    var until: Date?
    static let all = DayRange()
}

/// Query filter. `source == nil` means Overall (all enabled sources). Mirrors `Filter`.
struct UsageQuery: Hashable, Sendable {
    var range: DayRange = .all
    var source: SourceID?
}

struct UsageDay: Hashable, Sendable {
    var day: Date
    var amount: UsageAmount
}

struct SourceUsage: Hashable, Sendable {
    var source: SourceID
    var amount: UsageAmount
}

struct UsageWeek: Hashable, Sendable {
    /// Monday of the ISO week.
    var weekStart: Date
    var amount: UsageAmount
    /// Per-source split (enabled sources with non-zero usage), for stacking.
    var bySource: [SourceUsage]
}

/// Average per **active** day (zero days excluded).
struct WeekdayAverage: Hashable, Sendable {
    /// 0 = Monday … 6 = Sunday.
    var weekday: Int
    var avgCostUSD: Double
    var avgMetricTokens: Double
    var activeDays: Int

    func value(_ unit: DisplayUnit) -> Double {
        unit == .cost ? avgCostUSD : avgMetricTokens
    }
}

struct HeatmapCell: Hashable, Sendable {
    var day: Date
    var amount: UsageAmount
    /// 0 (none) ... 4 (busiest), relative to the busiest day in the result for the requested unit.
    var level: Int
}

struct ProjectUsage: Hashable, Sendable, Identifiable {
    /// Git root (or cwd); "(unknown)" when there was no cwd.
    var path: String
    /// Last path component, for display.
    var name: String
    var amount: UsageAmount
    var sessions: Int
    var lastActive: Date
    var id: String { path }
}

struct UsageSummary: Hashable, Sendable {
    var today: UsageAmount
    var thisWeek: UsageAmount
    var thisMonth: UsageAmount
    var allTime: UsageAmount
    var firstEvent: Date?
    var lastEvent: Date?

    static let empty = UsageSummary(today: .zero, thisWeek: .zero, thisMonth: .zero, allTime: .zero)
}

/// How the gauge baseline was chosen. Mirrors `GaugeMode`.
enum BaselineMode: String, Hashable, Sendable {
    /// Mean of active same-weekday days in the trailing 28 days.
    case weekday4w
    /// Mean of active days in the trailing 7 days.
    case trailing7d
    /// No usable history: fill is the elapsed fraction of the logical day.
    case timeOfDay
}

struct GaugeState: Hashable, Sendable {
    /// 0 = empty, 1 = one full ring, > 1 = laps.
    var fill: Double
    var mode: BaselineMode
    var unit: DisplayUnit
    /// Today's value in `unit`.
    var today: Double
    /// Baseline in `unit`; `nil` in `.timeOfDay` mode.
    var baseline: Double?
    var baselineDays: [Date]
    /// The logical day this gauge describes.
    var day: Date

    /// Largest fill the app will represent; anything beyond is clamped (the ring draws at most
    /// the final lap anyway).
    static let maxFill: Double = 1_000

    /// A copy safe to display: `fill` and `today` are finite and non-negative, and `baseline` is
    /// either a finite positive number or `nil`. Applied once where provider results enter the
    /// model, so views and the status item never see NaN or infinity.
    func sanitized() -> GaugeState {
        var g = self
        g.fill = Self.clean(fill, max: Self.maxFill)
        g.today = Self.clean(today, max: .greatestFiniteMagnitude)
        if let b = baseline, !(b.isFinite && b > 0) { g.baseline = nil }
        return g
    }

    /// Non-finite and negative values become 0; finite values are capped at `upper`.
    static func clean(_ v: Double, max upper: Double) -> Double {
        guard v.isFinite, v > 0 else { return 0 }
        return min(v, upper)
    }
}

/// Status of one source as known to the core plus a fresh filesystem scan.
struct SourceStatus: Hashable, Sendable, Identifiable {
    var source: SourceID
    var displayName: String
    /// Root directories found on disk (empty when not detected).
    var paths: [String]
    var fileCount: Int
    /// Date range of the log files / stored events.
    var firstEvent: Date?
    var lastEvent: Date?
    var detected: Bool
    var enabled: Bool
    /// Detected after the user's initial opt-in and not yet turned on.
    var isNew: Bool
    /// Events kept in our archive (survives log deletion).
    var storedEvents: Int

    var id: SourceID { source }
}

/// Settings persisted by the core (the DB), shared with the CLI.
///
/// Launch at login is deliberately absent: `SMAppService.mainApp.status` is its only source of
/// truth. Pure view preferences (unit, range, weekly span) live in `UserDefaults`; see `AppModel`.
struct AppSettings: Hashable, Sendable {
    /// Hour (0–23) at which a logical day starts. Default 4.
    var rolloverHour: Int = 4
    /// Whether the first-launch source opt-in finished (core setting `onboarding_completed`).
    /// Kept in the DB rather than `UserDefaults` so it can't drift from what was ingested.
    var onboardingCompleted: Bool = false
    var priceRefreshEnabled: Bool = true
    var lastPriceRefresh: Date?
    var showUnpricedWarnings: Bool = true
    /// Submit this Mac's usage to tokscale in the background. Off by default.
    var tokscaleSubmitEnabled: Bool = false
}

struct RefreshReport: Hashable, Sendable {
    var newEvents: Int
    var filesScanned: Int
    var finishedAt: Date
}
