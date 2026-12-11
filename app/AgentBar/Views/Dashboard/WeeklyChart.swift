import Charts
import SwiftUI

/// Bars per ISO week; stacked by provider on Overall.
struct WeeklyChart: View {
    @Environment(AppModel.self) private var model
    let snapshot: DashboardSnapshot

    var body: some View {
        @Bindable var model = model
        let unit = snapshot.unit
        let isOverall = snapshot.key.selection == .overall
        DashboardSection(title: "Weekly", subtitle: subtitle) {
            Picker("Span", selection: $model.weeklyAllHistory) {
                Text("52 Weeks").tag(false)
                Text("All History").tag(true)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .fixedSize()
        } content: {
            Chart {
                ForEach(snapshot.weekly, id: \.weekStart) { week in
                    if isOverall {
                        ForEach(week.bySource, id: \.source) { part in
                            BarMark(
                                x: .value("Week", week.weekStart, unit: .weekOfYear),
                                y: .value("Value", part.amount.value(unit))
                            )
                            .foregroundStyle(by: .value("Source", model.displayName(part.source)))
                        }
                    } else {
                        BarMark(
                            x: .value("Week", week.weekStart, unit: .weekOfYear),
                            y: .value("Value", week.amount.value(unit))
                        )
                        .foregroundStyle(snapshot.tint)
                    }
                }
            }
            .chartForegroundStyleScale(
                domain: model.enabledSources.map(\.displayName),
                range: model.enabledSources.map(\.source.color)
            )
            .chartLegend(isOverall ? .visible : .hidden)
            .chartLegend(position: .top, alignment: .leading)
            .chartYAxis {
                AxisMarks(position: .leading) { value in
                    AxisGridLine()
                    AxisValueLabel {
                        if let v = value.as(Double.self) { Text(Fmt.short(v, unit)) }
                    }
                }
            }
            .chartXAxis {
                AxisMarks(values: .stride(by: .month)) { _ in
                    AxisGridLine()
                    AxisValueLabel(format: .dateTime.month(.abbreviated), centered: false)
                }
            }
            .frame(height: 200)
        }
    }

    private var subtitle: String {
        let unit = snapshot.unit
        let total = snapshot.weekly.reduce(0) { $0 + $1.amount.value(unit) }
        let active = snapshot.weekly.filter { !$0.amount.isZero }.count
        guard active > 0 else { return "No usage in this span" }
        return "Average \(Fmt.short(total / Double(active), unit)) per active week"
    }
}

#Preview("Weekly") {
    SnapshotPreview { WeeklyChart(snapshot: $0) }
        .frame(width: 700)
}
