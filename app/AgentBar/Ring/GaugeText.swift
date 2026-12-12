import Foundation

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
