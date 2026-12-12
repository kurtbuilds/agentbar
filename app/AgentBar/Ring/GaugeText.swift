import AppKit

/// Human-readable descriptions of a `GaugeState`.
enum GaugeText {
    /// e.g. "Today $12.40 · 83% of avg Tuesday (4-wk)".
    static func tooltip(_ gauge: GaugeState?) -> String {
        guard let gauge else { return "AgentBar" }
        let today = "Today \(Fmt.value(gauge.today, gauge.unit))"
        return "\(today) · \(baselineDescription(gauge))"
    }

    /// The part after the "·", also used by the Today card.
    static func baselineDescription(_ gauge: GaugeState) -> String {
        let percent = Fmt.percent(gauge.fill)
        switch gauge.mode {
        case .weekday4w:
            let weekday = gauge.day.formatted(.dateTime.weekday(.wide))
            return "\(percent) of avg \(weekday) (4-wk)"
        case .trailing7d:
            return "\(percent) of 7-day avg"
        case .timeOfDay:
            return "first day — no history yet"
        }
    }
}

/// Human-readable descriptions of the subscription quota, for the status item in that mode.
enum QuotaText {
    /// One line per window, fullest first, then any note about stale or missing data.
    static func tooltip(_ snapshot: QuotaSnapshot, now: Date = Date()) -> String {
        let windows = snapshot.windows(at: now).sorted { $0.fraction > $1.fraction }
        var lines = windows.map { line($0, now: now) }
        if lines.isEmpty { lines.append("No subscription usage yet") }
        if let note = claudeNote(snapshot, now: now) { lines.append(note) }
        if let codex = snapshot.codex, now.timeIntervalSince(codex.asOf) > 30 * 60 {
            lines.append("Codex as of \(asOf(codex.asOf, now: now))")
        }
        return lines.joined(separator: "\n")
    }

    static func line(_ w: QuotaWindow, now: Date, includeSource: Bool = true) -> String {
        var text = "\(w.label.prefix(1).uppercased())\(w.label.dropFirst()) \(Fmt.percent(w.fraction))"
        if includeSource { text = "\(w.source.defaultName) \(w.label) \(Fmt.percent(w.fraction))" }
        if let reset = w.resetsAt { text += " · resets \(resetTime(reset, now: now))" }
        return text
    }

    static func claudeNote(_ snapshot: QuotaSnapshot, now: Date) -> String? {
        switch snapshot.claudeStatus {
        case .notChecked, .ok:
            return nil
        case .notSignedIn:
            return "Claude: sign in to Claude Code to see its limits"
        case .waitingForClaudeCode:
            let age = snapshot.claude.map { " as of \(asOf($0.asOf, now: now))" } ?? ""
            return "Claude\(age): updates after Claude Code next runs"
        case .failed(let message):
            let age = snapshot.claude.map { " (showing \(asOf($0.asOf, now: now)))" } ?? ""
            return "Claude: couldn't update\(age): \(message)"
        }
    }

    /// "4:10 PM" today or tomorrow-ish, "Tue 4:10 PM" within a week, else "Dec 18".
    static func resetTime(_ date: Date, now: Date) -> String {
        let interval = date.timeIntervalSince(now)
        if interval < 20 * 3600 { return date.formatted(date: .omitted, time: .shortened) }
        if interval < 6 * 86400 { return date.formatted(.dateTime.weekday(.abbreviated).hour().minute()) }
        return date.formatted(.dateTime.month(.abbreviated).day())
    }

    static func asOf(_ date: Date, now: Date) -> String {
        Calendar.current.isDate(date, inSameDayAs: now)
            ? date.formatted(date: .omitted, time: .shortened)
            : date.formatted(.dateTime.month(.abbreviated).day().hour().minute())
    }
}

/// Number formatting shared by the whole app.
enum Fmt {
    /// A fraction as a whole percentage ("83%"). Never traps: non-finite input shows as "0%"
    /// (formatting a Double avoids `Int(...)` conversions, which crash on NaN or infinity).
    static func percent(_ fraction: Double) -> String {
        let f = fraction.isFinite ? fraction : 0
        return f.formatted(.percent.precision(.fractionLength(0)))
    }

    static func usd(_ v: Double) -> String {
        if abs(v) >= 1000 {
            return v.formatted(.currency(code: "USD").precision(.fractionLength(0)))
        }
        return v.formatted(.currency(code: "USD").precision(.fractionLength(2)))
    }

    /// Compact token counts: 950, 12.3K, 1.2M, 3.4B.
    static func tokens(_ v: Double) -> String {
        v.formatted(.number.notation(.compactName).precision(.significantDigits(1...3)))
    }

    static func value(_ v: Double, _ unit: DisplayUnit) -> String {
        unit == .cost ? usd(v) : "\(tokens(v)) tokens"
    }

    /// Without the "tokens" suffix, for axes and tight layouts.
    static func short(_ v: Double, _ unit: DisplayUnit) -> String {
        unit == .cost ? usd(v) : tokens(v)
    }
}

/// The agent rows of the status item's menu: the agent's name over one line with today's usage
/// against its usual day, and its fullest subscription limit with the time until that resets.
enum StatusMenuText {
    /// e.g. "Today 83% of usual  ·  Limit 42% · resets in 2h 10m".
    static func detail(gauge: GaugeState?, limit: QuotaWindow?, now: Date) -> String {
        var parts = [today(gauge)]
        if let limit { parts.append(self.limit(limit, now: now)) }
        return parts.joined(separator: "  ·  ")
    }

    static func today(_ gauge: GaugeState?) -> String {
        guard let gauge else { return "Today —" }
        if gauge.mode == .timeOfDay { return "Today \(Fmt.short(gauge.today, gauge.unit)), no history yet" }
        return "Today \(Fmt.percent(gauge.fill)) of usual"
    }

    static func limit(_ w: QuotaWindow, now: Date) -> String {
        var text = "Limit \(Fmt.percent(w.fraction))"
        if let reset = w.resetsAt { text += " · resets in \(countdown(to: reset, now: now))" }
        return text
    }

    /// "45m", "2h 10m", "3d 4h".
    static func countdown(to date: Date, now: Date) -> String {
        let minutes = max(0, Int((date.timeIntervalSince(now) / 60).rounded(.up)))
        let (d, h, m) = (minutes / 1440, minutes % 1440 / 60, minutes % 60)
        if d > 0 { return h > 0 ? "\(d)d \(h)h" : "\(d)d" }
        if h > 0 { return m > 0 ? "\(h)h \(m)m" : "\(h)h" }
        return "\(m)m"
    }

    /// The full story for the row's tooltip.
    static func tooltip(gauge: GaugeState?, limit: QuotaWindow?, now: Date) -> String {
        var lines = [GaugeText.tooltip(gauge)]
        if let limit { lines.append(QuotaText.line(limit, now: now, includeSource: false)) }
        return lines.joined(separator: "\n")
    }

    @MainActor
    static func title(name: String, detail: String) -> NSAttributedString {
        let title = NSMutableAttributedString(
            string: name + "\n", attributes: [.font: NSFont.menuFont(ofSize: 0)])
        title.append(NSAttributedString(string: detail, attributes: [
            .font: NSFont.menuFont(ofSize: NSFont.smallSystemFontSize),
            .foregroundColor: NSColor.secondaryLabelColor,
        ]))
        return title
    }
}

/// The caption under each source in the main window's sidebar: today against its usual day, and
/// its fullest subscription limit with the time until that resets.
enum SidebarText {
    /// e.g. "83% of usual", or `nil` with no gauge yet.
    static func baseline(_ gauge: GaugeState?) -> String? {
        guard let gauge else { return nil }
        if gauge.mode == .timeOfDay { return "No history yet" }
        return "\(Fmt.percent(gauge.fill)) of usual"
    }

    /// e.g. "5-hour limit 42% · resets in 2h 10m", or `nil` without subscription data.
    static func limit(_ w: QuotaWindow?, now: Date) -> String? {
        guard let w else { return nil }
        var text = "\(w.label.prefix(1).uppercased())\(w.label.dropFirst()) limit \(Fmt.percent(w.fraction))"
        if let reset = w.resetsAt { text += " · resets in \(StatusMenuText.countdown(to: reset, now: now))" }
        return text
    }

    /// The fullest window of `source`, as of `now`.
    static func fullest(_ windows: [QuotaWindow], for source: SourceID) -> QuotaWindow? {
        windows.filter { $0.source == source }.max { $0.fraction < $1.fraction }
    }
}
