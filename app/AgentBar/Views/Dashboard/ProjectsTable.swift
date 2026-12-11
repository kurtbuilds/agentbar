import SwiftUI

extension ProjectUsage {
    // Sort keys for the table.
    var costUSD: Double { amount.costUSD }
    var metricTokens: UInt64 { amount.tokens.metricTokens }
}

/// Sortable per-project table with an inline share bar. Uses the global range.
struct ProjectsTable: View {
    @Environment(AppModel.self) private var model
    let item: SidebarItem

    @State private var rows: [ProjectUsage] = []
    @State private var sortOrder = [KeyPathComparator(\ProjectUsage.costUSD, order: .reverse)]

    private var tint: Color { item.source?.color ?? .accentColor }

    private var total: Double { rows.reduce(0) { $0 + $1.amount.value(model.unit) } }

    var body: some View {
        DashboardSection(title: "Projects", subtitle: "\(rows.count) projects · \(model.range.title.lowercased())") {
            EmptyView()
        } content: {
            if rows.isEmpty {
                Text("No project activity in this range.")
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, minHeight: 60)
            } else {
                table
            }
        }
        .task(id: Key(item: item, range: model.range, revision: model.revision)) {
            let query = UsageQuery(range: model.range.dayRange(today: model.today), source: item.source)
            rows = ((try? await model.provider.projects(query)) ?? []).sorted(using: sortOrder)
        }
        .onChange(of: model.unit) { _, unit in
            // Keep the primary sort following the unit when sorting by value.
            if sortOrder.first?.keyPath == \ProjectUsage.costUSD || sortOrder.first?.keyPath == \ProjectUsage.metricTokens {
                sortOrder = [unit == .cost
                    ? KeyPathComparator(\ProjectUsage.costUSD, order: .reverse)
                    : KeyPathComparator(\ProjectUsage.metricTokens, order: .reverse)]
            }
        }
    }

    private struct Key: Hashable {
        var item: SidebarItem
        var range: UsageRange
        var revision: Int
    }

    private var table: some View {
        Table(rows, sortOrder: $sortOrder) {
            TableColumn("Project", value: \.name) { row in
                Text(row.name)
                    .lineLimit(1)
                    .help(row.path)
            }
            .width(min: 120, ideal: 180)

            TableColumn("Share") { row in
                ShareBar(fraction: total > 0 ? row.amount.value(model.unit) / total : 0, tint: tint)
            }
            .width(min: 80, ideal: 140)

            TableColumn("Cost", value: \.costUSD) { row in
                Text(Fmt.usd(row.amount.costUSD))
                    .monospacedDigit()
                    .frame(maxWidth: .infinity, alignment: .trailing)
            }
            .width(min: 70, ideal: 90)

            TableColumn("Tokens", value: \.metricTokens) { row in
                Text(Fmt.tokens(Double(row.metricTokens)))
                    .monospacedDigit()
                    .frame(maxWidth: .infinity, alignment: .trailing)
            }
            .width(min: 60, ideal: 80)

            TableColumn("Sessions", value: \.sessions) { row in
                Text(row.sessions.formatted())
                    .monospacedDigit()
                    .frame(maxWidth: .infinity, alignment: .trailing)
            }
            .width(min: 60, ideal: 70)

            TableColumn("Last Active", value: \.lastActive) { row in
                Text(row.lastActive, format: .relative(presentation: .named))
                    .foregroundStyle(.secondary)
                    .help(row.lastActive.formatted(date: .abbreviated, time: .shortened))
            }
            .width(min: 90, ideal: 110)
        }
        .onChange(of: sortOrder) { _, order in rows.sort(using: order) }
        .scrollDisabled(true)
        .frame(height: CGFloat(rows.count) * 24 + 32)
        .clipShape(.rect(cornerRadius: 6))
    }
}

private struct ShareBar: View {
    let fraction: Double
    let tint: Color

    var body: some View {
        HStack(spacing: 6) {
            GeometryReader { geo in
                ZStack(alignment: .leading) {
                    Capsule().fill(.quaternary)
                    Capsule().fill(tint).frame(width: max(2, geo.size.width * fraction))
                }
            }
            .frame(height: 6)
            Text(fraction.formatted(.percent.precision(.fractionLength(0))))
                .font(.caption)
                .monospacedDigit()
                .foregroundStyle(.secondary)
                .frame(width: 34, alignment: .trailing)
        }
    }
}
