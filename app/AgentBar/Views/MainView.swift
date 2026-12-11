import SwiftUI

/// Placeholder main window content; the split view arrives in C3.
struct MainView: View {
    @Environment(AppModel.self) private var model
    @State private var summary: UsageSummary?

    var body: some View {
        VStack(spacing: 12) {
            Image(systemName: "chart.bar.xaxis")
                .font(.system(size: 40))
                .foregroundStyle(.secondary)
            Text("AgentBar")
                .font(.title2.bold())
            if let summary {
                Text("All time: \(summary.allTime.costUSD, format: .currency(code: "USD"))")
                    .foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task(id: model.revision) {
            summary = try? await model.provider.summary(UsageQuery())
        }
    }
}
