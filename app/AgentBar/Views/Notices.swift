import SwiftUI

/// Shown instead of the dashboard when there's no usage at all.
struct EmptyStateView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        VStack(spacing: 22) {
            ContentUnavailableView {
                Label("No usage found yet.", systemImage: "chart.bar.xaxis")
            } description: {
                Text("AgentBar picks up Claude Code, Codex and Antigravity sessions from their local logs. Use one of them, then refresh.")
            } actions: {
                HStack {
                    Button("Refresh") { Task { await model.refresh() } }
                        .disabled(model.isRefreshing)
                    Button("Settings…") { model.openSettings?() }
                }
            }
            .fixedSize(horizontal: false, vertical: true)

            VStack(spacing: 0) {
                ForEach(Array(model.sources.enumerated()), id: \.element.id) { index, status in
                    if index > 0 { Divider().padding(.leading, 46) }
                    HStack(alignment: .top, spacing: 12) {
                        SourceIcon(source: status.source, enabled: status.detected)
                        VStack(alignment: .leading, spacing: 3) {
                            Text(status.displayName).font(.body.weight(.medium))
                            SourceDetails(status: status)
                        }
                        Spacer()
                        Text(statusText(status))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    .padding(10)
                }
            }
            .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 10))
            .frame(maxWidth: 520)
        }
        .padding(30)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func statusText(_ s: SourceStatus) -> String {
        if !s.detected { return "Not detected" }
        if !s.enabled { return "Off" }
        return s.storedEvents > 0 ? "\(s.storedEvents.formatted()) events" : "No usage yet"
    }
}

/// Sidebar footer for sources that appeared after onboarding and aren't tracked yet.
struct NewSourceFooter: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let new = model.sources.filter { $0.isNew && $0.detected && !$0.enabled }
        if let first = new.first {
            VStack(alignment: .leading, spacing: 8) {
                Label {
                    Text("New source detected")
                        .font(.caption.weight(.semibold))
                } icon: {
                    Image(systemName: "sparkles").foregroundStyle(first.source.color)
                }
                Text(new.map(\.displayName).formatted(.list(type: .and)) + " isn't tracked yet.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                HStack {
                    Button("Track") {
                        Task { for s in new { await model.setSourceEnabled(s.source, true) } }
                    }
                    Button("Settings…") { model.openSettings?() }
                }
                .controlSize(.small)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.quaternary.opacity(0.6), in: .rect(cornerRadius: 10))
            .padding(10)
        }
    }
}
