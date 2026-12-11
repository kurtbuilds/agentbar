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
