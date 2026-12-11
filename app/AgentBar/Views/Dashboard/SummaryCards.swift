import SwiftUI

/// Today / This week / This month / All time.
struct SummaryCards: View {
    @Environment(AppModel.self) private var model
    let summary: UsageSummary
    let baseline: TodayBaseline?

    var body: some View {
        LazyVGrid(columns: Array(repeating: GridItem(.flexible(minimum: 130), spacing: 12), count: 4), spacing: 12) {
            SummaryCard(title: "Today", amount: summary.today, unit: model.unit) {
                if let baseline {
                    HStack(spacing: 6) {
                        RingView(fill: baseline.fill, diameter: 18)
                        Text(baseline.description)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .help(baseline.baseline.map { "Baseline: " + Fmt.value($0, model.unit) } ?? "No baseline yet")
                }
            }
            SummaryCard(title: "This Week", amount: summary.thisWeek, unit: model.unit) { EmptyView() }
            SummaryCard(title: "This Month", amount: summary.thisMonth, unit: model.unit) { EmptyView() }
            SummaryCard(title: "All Time", amount: summary.allTime, unit: model.unit) {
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
