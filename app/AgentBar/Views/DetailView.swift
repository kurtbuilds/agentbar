import SwiftUI

/// Scrolling detail pane. Renders `model.dashboard.snapshot`; it never queries the provider.
struct DetailView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let dashboard = model.dashboard
        Group {
            // The dashboard clears its snapshot when the selection changes; the check below is
            // belt and braces so another source's numbers can never render under this title.
            if let snapshot = dashboard.snapshot, snapshot.key.selection == model.selection {
                if snapshot.key.selection == .overall && snapshot.summary.allTime.isZero {
                    EmptyStateView()
                } else {
                    DashboardContent(snapshot: snapshot)
                }
            } else if let error = dashboard.error {
                ContentUnavailableView {
                    Label("Couldn't load usage", systemImage: "exclamationmark.triangle")
                } description: {
                    Text(error)
                } actions: {
                    Button("Try Again") { Task { await model.invalidate(.dataChanged) } }
                }
            } else {
                ProgressView()
                    .controlSize(.small)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .background(.background)
    }
}

private struct DashboardContent: View {
    @Environment(AppModel.self) private var model
    let snapshot: DashboardSnapshot

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if snapshot.source != .codex && snapshot.source != .antigravity && RetentionTip.applies(model) {
                    RetentionTip()
                }
                SummaryCards(snapshot: snapshot)
                WeekdayChart(snapshot: snapshot)
                WeeklyChart(snapshot: snapshot)
                HeatmapView(snapshot: snapshot)
                ProjectsTable(snapshot: snapshot)
            }
            .padding(20)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}

extension DashboardSnapshot {
    /// Accent for the selection: the provider color, or the app accent on Overall.
    var tint: Color { source?.color ?? .accentColor }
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

/// Renders `content` with a snapshot from a mock-backed preview model.
struct SnapshotPreview<Content: View>: View {
    @State private var model: AppModel
    let content: (DashboardSnapshot) -> Content

    init(_ scenario: MockScenario = .normal, selection: SidebarItem = .overall,
         @ViewBuilder content: @escaping (DashboardSnapshot) -> Content) {
        _model = State(initialValue: .preview(scenario, selection: selection))
        self.content = content
    }

    var body: some View {
        Group {
            if let snapshot = model.dashboard.snapshot {
                content(snapshot)
            } else {
                ProgressView()
            }
        }
        .environment(model)
        .padding()
    }
}

#Preview("Detail – Overall") {
    DetailView()
        .environment(AppModel.preview())
        .frame(width: 900, height: 900)
}

#Preview("Detail – Codex") {
    DetailView()
        .environment(AppModel.preview(selection: .source(.codex)))
        .frame(width: 900, height: 900)
}
