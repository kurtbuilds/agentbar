import Foundation

/// How today compares with its baseline for the selected item.
///
/// Overall uses the core's gauge directly. A single source has no gauge of its own, so its
/// baseline is that source's average for today's weekday over the trailing four weeks
/// (falling back to its average active day), which matches the gauge's first mode.
struct TodayBaseline: Hashable, Sendable {
    var fill: Double
    var baseline: Double?
    var description: String

    @MainActor
    static func load(for item: SidebarItem, model: AppModel) async -> TodayBaseline? {
        let unit = model.unit
        guard let source = item.source else {
            guard let gauge = try? await model.provider.gauge(unit: unit) else { return nil }
            return TodayBaseline(fill: gauge.fill, baseline: gauge.baseline, description: GaugeText.baselineDescription(gauge))
        }
        let today = model.today
        let calendar = Calendar.current
        guard let yesterday = calendar.date(byAdding: .day, value: -1, to: today),
              let since = calendar.date(byAdding: .day, value: -28, to: today)
        else { return nil }
        let provider = model.provider
        let query = UsageQuery(range: DayRange(since: since, until: yesterday), source: source)
        guard let averages = try? await provider.weekdayAverages(query),
              let summary = try? await provider.summary(UsageQuery(source: source))
        else { return nil }
        let todayValue = summary.today.value(unit)
        let weekday = (calendar.component(.weekday, from: today) + 5) % 7
        let sameDay = averages.first { $0.weekday == weekday }
        if let sameDay, sameDay.activeDays >= 2 {
            let base = sameDay.value(unit)
            let fill = base > 0 ? todayValue / base : 0
            let name = today.formatted(.dateTime.weekday(.wide))
            return TodayBaseline(fill: fill, baseline: base, description: "\(Int((fill * 100).rounded()))% of avg \(name) (4-wk)")
        }
        let active = averages.filter { $0.activeDays > 0 }
        let days = active.reduce(0) { $0 + $1.activeDays }
        guard days > 0 else {
            return TodayBaseline(fill: 0, baseline: nil, description: "no recent history")
        }
        let base = active.reduce(0) { $0 + $1.value(unit) * Double($1.activeDays) } / Double(days)
        let fill = base > 0 ? todayValue / base : 0
        return TodayBaseline(fill: fill, baseline: base, description: "\(Int((fill * 100).rounded()))% of 4-wk avg")
    }
}
