import Charts
import SwiftUI

/// Bars per ISO week; stacked by provider on Overall.
struct WeeklyChart: View {
    @Environment(AppModel.self) private var model
    let item: SidebarItem

    @AppStorage("weeklyAllHistory") private var allHistory = false
    @State private var weeks: [UsageWeek] = []

    var body: some View {
        DashboardSection(title: "Weekly", subtitle: subtitle) {
            Picker("Span", selection: $allHistory) {
                Text("52 Weeks").tag(false)
                Text("All History").tag(true)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .fixedSize()
        } content: {
            Chart {
                ForEach(weeks, id: \.weekStart) { week in
                    if item == .overall {
                        ForEach(week.bySource, id: \.source) { part in
                            BarMark(
                                x: .value("Week", week.weekStart, unit: .weekOfYear),
                                y: .value("Value", part.amount.value(model.unit))
                            )
                            .foregroundStyle(by: .value("Source", model.displayName(part.source)))
                        }
                    } else {
                        BarMark(
                            x: .value("Week", week.weekStart, unit: .weekOfYear),
                            y: .value("Value", week.amount.value(model.unit))
                        )
                        .foregroundStyle(item.source?.color ?? .accentColor)
                    }
                }
            }
            .chartForegroundStyleScale(
                domain: model.enabledSources.map(\.displayName),
                range: model.enabledSources.map(\.source.color)
            )
            .chartLegend(item == .overall ? .visible : .hidden)
            .chartLegend(position: .top, alignment: .leading)
            .chartYAxis {
                AxisMarks(position: .leading) { value in
                    AxisGridLine()
                    AxisValueLabel {
                        if let v = value.as(Double.self) { Text(Fmt.short(v, model.unit)) }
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
        .task(id: Key(item: item, allHistory: allHistory, revision: model.revision)) {
            var range = DayRange.all
            if !allHistory {
                range.since = Calendar.current.date(byAdding: .weekOfYear, value: -51, to: model.today)
            }
            weeks = (try? await model.provider.weekly(UsageQuery(range: range, source: item.source))) ?? []
        }
    }

    private var subtitle: String {
        let total = weeks.reduce(0) { $0 + $1.amount.value(model.unit) }
        let active = weeks.filter { !$0.amount.isZero }.count
        guard active > 0 else { return "No usage in this span" }
        return "Average \(Fmt.short(total / Double(active), model.unit)) per active week"
    }

    private struct Key: Hashable {
        var item: SidebarItem
        var allHistory: Bool
        var revision: Int
    }
}
