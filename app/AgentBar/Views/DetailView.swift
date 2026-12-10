import SwiftUI

/// Scrolling detail pane for the selected sidebar item.
struct DetailView: View {
    @Environment(AppModel.self) private var model
    let item: SidebarItem

    @State private var summary: UsageSummary = .empty
    @State private var baseline: TodayBaseline?
    @State private var loaded = false

    var body: some View {
        Group {
            if loaded && item == .overall && summary.allTime.isZero {
                EmptyStateView()
            } else {
                dashboard
            }
        }
        .background(.background)
        .task(id: Key(item: item, unit: model.unit, revision: model.revision)) {
            summary = (try? await model.provider.summary(UsageQuery(source: item.source))) ?? .empty
            baseline = await TodayBaseline.load(for: item, model: model)
            loaded = true
        }
    }

    private var dashboard: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if item.source != .codex && item.source != .antigravity && RetentionTip.applies(model) {
                    RetentionTip()
                }
                SummaryCards(summary: summary, baseline: baseline)
                WeekdayChart(item: item, baseline: baseline?.baseline)
                WeeklyChart(item: item)
                HeatmapView(item: item, firstEvent: summary.firstEvent)
                ProjectsTable(item: item)
            }
            .padding(20)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private struct Key: Hashable {
        var item: SidebarItem
        var unit: DisplayUnit
        var revision: Int
    }
}

/// A titled section with a trailing accessory, used by every dashboard block.
struct DashboardSection<Accessory: View, Content: View>: View {
    let title: String
    var subtitle: String?
    @ViewBuilder var accessory: Accessory
    @ViewBuilder var content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(title).font(.headline)
                    if let subtitle {
                        Text(subtitle).font(.caption).foregroundStyle(.secondary)
                    }
                }
                Spacer()
                accessory
            }
            content
        }
        .padding(16)
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 12))
    }
}
