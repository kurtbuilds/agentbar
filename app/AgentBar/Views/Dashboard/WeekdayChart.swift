import Charts
import SwiftUI

/// Average per active day for Mon–Sun, with today's weekday highlighted and the baseline as a rule.
struct WeekdayChart: View {
    @Environment(AppModel.self) private var model
    let item: SidebarItem
    let baseline: Double?

    @State private var points: [WeekdayAverage] = []

    private static let names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]

    private var todayIndex: Int { (Calendar.current.component(.weekday, from: model.today) + 5) % 7 }
    private var tint: Color { item.source?.color ?? .accentColor }

    var body: some View {
        @Bindable var model = model
        DashboardSection(title: "Day of Week", subtitle: "Average per active day") {
            Picker("Range", selection: $model.range) {
                ForEach(UsageRange.allCases) { Text($0.shortTitle).tag($0) }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .fixedSize()
        } content: {
            Chart {
                ForEach(points, id: \.weekday) { p in
                    BarMark(
                        x: .value("Weekday", Self.names[p.weekday]),
                        y: .value("Average", p.value(model.unit)),
                        width: .ratio(0.6)
                    )
                    .foregroundStyle(p.weekday == todayIndex ? tint : tint.opacity(0.35))
                    .cornerRadius(4)
                    .annotation(position: .top, spacing: 4) {
                        if p.activeDays > 0 {
                            Text(Fmt.short(p.value(model.unit), model.unit))
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
                if let baseline {
                    RuleMark(y: .value("Baseline", baseline))
                        .foregroundStyle(.secondary)
                        .lineStyle(StrokeStyle(lineWidth: 1, dash: [4, 3]))
                        .annotation(position: .top, alignment: .trailing) {
                            Text("Baseline \(Fmt.short(baseline, model.unit))")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                }
            }
            .chartXScale(domain: Self.names)
            .chartYAxis {
                AxisMarks(position: .leading) { value in
                    AxisGridLine()
                    AxisValueLabel {
                        if let v = value.as(Double.self) { Text(Fmt.short(v, model.unit)) }
                    }
                }
            }
            .frame(height: 200)
        }
        .task(id: Key(item: item, range: model.range, revision: model.revision)) {
            let query = UsageQuery(range: model.range.dayRange(today: model.today), source: item.source)
            points = (try? await model.provider.weekdayAverages(query)) ?? []
        }
    }

    private struct Key: Hashable {
        var item: SidebarItem
        var range: UsageRange
        var revision: Int
    }
}
