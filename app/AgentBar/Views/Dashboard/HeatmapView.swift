import SwiftUI

/// GitHub-style contribution grid: week columns × 7 weekday rows, Monday first.
///
/// Positions come precomputed in `snapshot.heatmap` (`HeatmapLayout`). The cells are drawn by a
/// `Canvas` that doesn't depend on hover state; the hover highlight and bubble live in a separate
/// overlay, so moving the pointer only redraws that overlay.
struct HeatmapView: View {
    @Environment(AppModel.self) private var model
    let snapshot: DashboardSnapshot

    @State private var gridWidth: CGFloat = 800

    private var layout: HeatmapLayout { snapshot.heatmap }

    private var years: [Int] {
        let calendar = DashboardModel.calendar
        let current = calendar.component(.year, from: snapshot.key.today)
        let first = snapshot.summary.firstEvent.map { calendar.component(.year, from: $0) } ?? current
        return Array((min(first, current)...current).reversed())
    }

    var body: some View {
        @Bindable var model = model
        let metrics = HeatmapMetrics(width: gridWidth, columns: layout.columns)
        DashboardSection(title: "Activity", subtitle: subtitle) {
            Picker("Year", selection: $model.heatmapSpan) {
                Text(HeatmapSpan.trailing365.title).tag(HeatmapSpan.trailing365)
                Divider()
                ForEach(years, id: \.self) { Text(String($0)).tag(HeatmapSpan.year($0)) }
            }
            .labelsHidden()
            .fixedSize()
        } content: {
            VStack(alignment: .leading, spacing: 8) {
                ZStack(alignment: .topLeading) {
                    HeatmapCanvas(layout: layout, metrics: metrics, tint: snapshot.tint)
                    HeatmapHoverLayer(layout: layout, metrics: metrics, width: gridWidth)
                }
                .frame(height: metrics.height)
                .frame(maxWidth: .infinity, alignment: .leading)
                .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { gridWidth = $0 }
                .accessibilityElement(children: .ignore)
                .accessibilityLabel("Activity heatmap, \(snapshot.key.heatmapSpan.title)")
                .accessibilityValue(subtitle)
                .accessibilityChartDescriptor(HeatmapChartDescriptor(layout: layout, title: snapshot.key.heatmapSpan.title))
                legend
            }
        }
    }

    private var subtitle: String {
        "\(Fmt.value(layout.total, layout.unit)) across \(layout.activeDays) active days"
    }

    private var legend: some View {
        HStack(spacing: 4) {
            Spacer()
            Text("Less").font(.caption2).foregroundStyle(.secondary)
            ForEach(0..<5) { level in
                RoundedRectangle(cornerRadius: 2.5)
                    .fill(HeatmapCanvas.color(level: level, tint: snapshot.tint))
                    .frame(width: 11, height: 11)
            }
            Text("More").font(.caption2).foregroundStyle(.secondary)
        }
        .accessibilityHidden(true)
    }
}

/// Size-dependent geometry: cell size from the available width and the column count.
struct HeatmapMetrics: Equatable {
    var cell: CGFloat
    var gap: CGFloat = 3
    var leftGutter: CGFloat = 30
    var topGutter: CGFloat = 16

    init(width: CGFloat, columns: Int) {
        let usable = width.isFinite ? width - leftGutter : 0
        cell = max(6, min(16, usable / CGFloat(max(columns, 1)) - gap))
    }

    var step: CGFloat { cell + gap }
    var height: CGFloat { topGutter + 7 * step }

    func rect(col: Int, row: Int) -> CGRect {
        CGRect(x: leftGutter + CGFloat(col) * step, y: topGutter + CGFloat(row) * step, width: cell, height: cell)
    }

    /// The grid position under `point`, if any.
    func position(at point: CGPoint) -> (col: Int, row: Int)? {
        let x = (point.x - leftGutter) / step, y = (point.y - topGutter) / step
        guard x.isFinite, y.isFinite, x >= 0, y >= 0, x < 1_000, y < 7 else { return nil }
        return (Int(x), Int(y))
    }
}

/// Labels and cells. Re-renders only when the layout, size or tint change.
private struct HeatmapCanvas: View, Equatable {
    let layout: HeatmapLayout
    let metrics: HeatmapMetrics
    let tint: Color

    static func color(level: Int, tint: Color) -> Color {
        switch level {
        case ...0: Color.secondary.opacity(0.13)
        case 1: tint.opacity(0.32)
        case 2: tint.opacity(0.52)
        case 3: tint.opacity(0.76)
        default: tint
        }
    }

    var body: some View {
        Canvas { ctx, _ in
            let m = metrics
            for (row, name) in [(0, "Mon"), (2, "Wed"), (4, "Fri")] {
                let y = m.topGutter + CGFloat(row) * m.step + m.cell / 2
                ctx.draw(Text(name).font(.system(size: 9)).foregroundStyle(.secondary),
                         at: CGPoint(x: 0, y: y), anchor: .leading)
            }
            for label in layout.monthLabels {
                let x = m.leftGutter + CGFloat(label.col) * m.step
                ctx.draw(Text(label.text).font(.system(size: 9)).foregroundStyle(.secondary),
                         at: CGPoint(x: x, y: 0), anchor: .topLeading)
            }
            for c in layout.cells {
                let rect = m.rect(col: c.col, row: c.row)
                ctx.fill(Path(roundedRect: rect, cornerRadius: m.cell * 0.22),
                         with: .color(Self.color(level: c.data.level, tint: tint)))
            }
        }
        .frame(height: metrics.height)
    }
}

/// Hover tracking, the highlight ring and the date/value bubble.
private struct HeatmapHoverLayer: View {
    let layout: HeatmapLayout
    let metrics: HeatmapMetrics
    let width: CGFloat

    @State private var hovered: HeatmapLayout.Cell?
    @State private var popoverSize: CGSize = .zero

    var body: some View {
        Color.clear
            .contentShape(Rectangle())
            .onContinuousHover { phase in
                switch phase {
                case .active(let p):
                    let next = metrics.position(at: p).flatMap { layout.cell(col: $0.col, row: $0.row) }
                    if next != hovered { hovered = next }
                case .ended:
                    hovered = nil
                }
            }
            // Ring and bubble each get their own overlay and are placed by explicit offsets: in a
            // shared overlay the bubble's alignment guides moved the stack, dragging the ring off
            // its cell, and the guides themselves left the bubble pinned top-left.
            .overlay(alignment: .topLeading) {
                if let hovered {
                    let rect = metrics.rect(col: hovered.col, row: hovered.row)
                    RoundedRectangle(cornerRadius: metrics.cell * 0.3)
                        .stroke(.primary.opacity(0.8), lineWidth: 1.5)
                        .frame(width: rect.width + 2, height: rect.height + 2)
                        .offset(x: rect.minX - 1, y: rect.minY - 1)
                        .allowsHitTesting(false)
                }
            }
            .overlay(alignment: .topLeading) {
                if let hovered {
                    let rect = metrics.rect(col: hovered.col, row: hovered.row)
                    HeatmapPopover(cell: hovered.data)
                        .fixedSize()
                        .onGeometryChange(for: CGSize.self) { $0.size } action: { popoverSize = $0 }
                        // Centered over the cell, clamped to the grid, just above it.
                        .offset(x: min(max(0, rect.midX - popoverSize.width / 2), max(0, width - popoverSize.width)),
                                y: rect.minY - popoverSize.height - 6)
                        .allowsHitTesting(false)
                }
            }
            .onChange(of: layout) { hovered = nil }
    }
}

/// The hover bubble: date, $ and tokens.
private struct HeatmapPopover: View {
    let cell: HeatmapCell

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(cell.day.formatted(.dateTime.weekday(.abbreviated).month(.abbreviated).day().year()))
                .font(.caption.weight(.semibold))
            if cell.amount.isZero {
                Text("No usage").font(.caption).foregroundStyle(.secondary)
            } else {
                Text("\(Fmt.usd(cell.amount.costUSD)) · \(Fmt.tokens(Double(cell.amount.tokens.metricTokens))) tokens")
                    .font(.caption)
                    .monospacedDigit()
                if cell.amount.unpricedTokens > 0 {
                    Text("+\(Fmt.tokens(Double(cell.amount.unpricedTokens))) unpriced")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(.regularMaterial, in: .rect(cornerRadius: 7))
        .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(.separator))
        .shadow(color: .black.opacity(0.15), radius: 4, y: 2)
    }
}

/// VoiceOver / Audio Graphs: one data point per day, with the date and value.
private struct HeatmapChartDescriptor: AXChartDescriptorRepresentable {
    let layout: HeatmapLayout
    let title: String

    func makeChartDescriptor() -> AXChartDescriptor {
        let unit = layout.unit
        let days = layout.cells.map(\.data)
        let style = Date.FormatStyle.dateTime.weekday(.abbreviated).month(.abbreviated).day().year()
        let labels = days.map { $0.day.formatted(style) }
        let maxValue = days.map { $0.amount.value(unit) }.max() ?? 0
        let xAxis = AXCategoricalDataAxisDescriptor(title: "Day", categoryOrder: labels)
        let yAxis = AXNumericDataAxisDescriptor(
            title: unit == .cost ? "Cost" : "Tokens",
            range: 0...max(maxValue, 1),
            gridlinePositions: []
        ) { Fmt.value($0, unit) }
        let series = AXDataSeriesDescriptor(
            name: "Daily usage", isContinuous: false,
            dataPoints: zip(labels, days).map { label, cell in
                AXDataPoint(x: label, y: cell.amount.value(unit))
            })
        return AXChartDescriptor(
            title: "Activity, \(title)",
            summary: "\(Fmt.value(layout.total, unit)) across \(layout.activeDays) active days",
            xAxis: xAxis, yAxis: yAxis, additionalAxes: [], series: [series])
    }
}

#Preview("Heatmap") {
    SnapshotPreview { HeatmapView(snapshot: $0) }
        .frame(width: 900)
}
