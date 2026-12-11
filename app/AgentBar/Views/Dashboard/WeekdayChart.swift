import Charts
import SwiftUI

/// Average per active day for Mon–Sun, with today's weekday highlighted and the baseline as a rule.
struct WeekdayChart: View {
    @Environment(AppModel.self) private var model
    let snapshot: DashboardSnapshot

    private static let names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]

    var body: some View {
        @Bindable var model = model
        let unit = snapshot.unit
        let todayIndex = snapshot.todayWeekday
        let tint = snapshot.tint
        DashboardSection(title: "Day of Week", subtitle: "Average per active day") {
            Picker("Range", selection: $model.range) {
                ForEach(UsageRange.allCases) { Text($0.shortTitle).tag($0) }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .fixedSize()
        } content: {
            Chart {
                ForEach(snapshot.weekday, id: \.weekday) { p in
                    BarMark(
                        x: .value("Weekday", Self.names[p.weekday]),
                        y: .value("Average", p.value(unit)),
                        width: .ratio(0.6)
                    )
                    .foregroundStyle(p.weekday == todayIndex ? tint : tint.opacity(0.35))
                    .cornerRadius(4)
                    .annotation(position: .top, spacing: 4) {
                        if p.activeDays > 0 {
                            Text(Fmt.short(p.value(unit), unit))
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
                if let baseline = snapshot.gauge.baseline {
                    RuleMark(y: .value("Baseline", baseline))
                        .foregroundStyle(.secondary)
                        .lineStyle(StrokeStyle(lineWidth: 1, dash: [4, 3]))
                        .annotation(position: .top, alignment: .trailing) {
                            Text("Baseline \(Fmt.short(baseline, unit))")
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
                        if let v = value.as(Double.self) { Text(Fmt.short(v, unit)) }
                    }
                }
            }
            .frame(height: 200)
        }
    }
}

#Preview("Day of week") {
    SnapshotPreview { WeekdayChart(snapshot: $0) }
        .frame(width: 700)
}
