import SwiftUI

#Preview("Summary cards") {
    SnapshotPreview { SummaryCards(snapshot: $0) }
        .frame(width: 800)
}

#Preview("Summary cards – Antigravity") {
    SnapshotPreview(selection: .source(.antigravity)) { SummaryCards(snapshot: $0) }
        .frame(width: 800)
}

/// Today / This week / This month / All time.
struct SummaryCards: View {
    let snapshot: DashboardSnapshot

    var body: some View {
        let summary = snapshot.summary
        let gauge = snapshot.gauge
        let unit = snapshot.unit
        LazyVGrid(columns: Array(repeating: GridItem(.flexible(minimum: 130), spacing: 12), count: 4), spacing: 12) {
            SummaryCard(title: "Today", amount: summary.today, unit: unit) {
                HStack(spacing: 6) {
                    RingView(fill: gauge.fill, diameter: 18)
                    Text(GaugeText.baselineDescription(gauge))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .help(gauge.baseline.map { "Baseline: " + Fmt.value($0, unit) } ?? "No baseline yet")
            }
            SummaryCard(title: "This Week", amount: summary.thisWeek, unit: unit) { EmptyView() }
            SummaryCard(title: "This Month", amount: summary.thisMonth, unit: unit) { EmptyView() }
            SummaryCard(title: "All Time", amount: summary.allTime, unit: unit) {
                if let first = summary.firstEvent {
                    Text("Since \(first.formatted(.dateTime.month(.abbreviated).day().year()))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
    }
}

struct SummaryCard<Accessory: View>: View {
    @Environment(AppModel.self) private var model
    let title: String
    let amount: UsageAmount
    let unit: DisplayUnit
    @ViewBuilder var accessory: Accessory

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.subheadline.weight(.medium))
                .foregroundStyle(.secondary)
            Text(primary)
                .font(.system(.title, design: .rounded).weight(.semibold))
                .monospacedDigit()
                .contentTransition(.numericText())
                .lineLimit(1)
                .minimumScaleFactor(0.6)
            Text(secondary)
                .font(.caption)
                .foregroundStyle(.secondary)
                .monospacedDigit()
                .lineLimit(1)
            Spacer(minLength: 2)
            accessory
            if amount.unpricedTokens > 0 && model.settings.showUnpricedWarnings {
                Label("Includes \(Fmt.tokens(Double(amount.unpricedTokens))) unpriced tokens", systemImage: "exclamationmark.circle")
                    .font(.caption2)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
                    .foregroundStyle(.secondary)
                    .help("Some models have no known price, so the $ figure is a lower bound.")
            }
        }
        .frame(maxWidth: .infinity, minHeight: 112, alignment: .topLeading)
        .padding(14)
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 12))
    }

    private var primary: String {
        switch unit {
        case .cost: Fmt.usd(amount.costUSD)
        case .tokens: Fmt.tokens(Double(amount.tokens.metricTokens))
        }
    }

    private var secondary: String {
        switch unit {
        case .cost:
            return "\(Fmt.tokens(Double(amount.tokens.metricTokens))) tokens"
        case .tokens:
            // Cache reads are excluded from the token metric; show them separately.
            return "\(Fmt.usd(amount.costUSD)) · \(Fmt.tokens(Double(amount.tokens.cacheRead))) cache reads"
        }
    }
}
