import SwiftUI

/// Which year the heatmap shows.
enum HeatmapSpan: Hashable, Identifiable {
    case trailing365
    case year(Int)

    var id: String {
        switch self {
        case .trailing365: "trailing"
        case .year(let y): String(y)
        }
    }

    var title: String {
        switch self {
        case .trailing365: "Last 365 Days"
        case .year(let y): String(y)
        }
    }

    func dayRange(today: Date, calendar: Calendar) -> (since: Date, until: Date) {
        switch self {
        case .trailing365:
            return (calendar.date(byAdding: .day, value: -364, to: today)!, today)
        case .year(let y):
            let start = calendar.date(from: DateComponents(year: y, month: 1, day: 1))!
            let end = calendar.date(from: DateComponents(year: y, month: 12, day: 31))!
            return (start, min(end, today))
        }
    }
}

/// GitHub-style contribution grid: 53 week columns × 7 weekday rows, Monday first.
struct HeatmapView: View {
    @Environment(AppModel.self) private var model
    let item: SidebarItem
    let firstEvent: Date?

    @State private var span: HeatmapSpan = .trailing365
    @State private var cells: [HeatmapCell] = []
    @State private var hovered: HeatmapCell?
    @State private var hoverPoint: CGPoint = .zero
    @State private var gridWidth: CGFloat = 800

    private var calendar: Calendar {
        var c = Calendar(identifier: .gregorian)
        c.firstWeekday = 2  // Monday
        c.timeZone = .current
        c.locale = .current
        return c
    }

    private var tint: Color { item.source?.color ?? .accentColor }

    private var years: [Int] {
        let current = calendar.component(.year, from: model.today)
        let first = firstEvent.map { calendar.component(.year, from: $0) } ?? current
        return Array((min(first, current)...current).reversed())
    }

    var body: some View {
        DashboardSection(title: "Activity", subtitle: subtitle) {
            Picker("Year", selection: $span) {
                Text(HeatmapSpan.trailing365.title).tag(HeatmapSpan.trailing365)
                Divider()
                ForEach(years, id: \.self) { Text(String($0)).tag(HeatmapSpan.year($0)) }
            }
            .labelsHidden()
            .fixedSize()
        } content: {
            VStack(alignment: .leading, spacing: 8) {
                grid
                legend
            }
        }
        .task(id: Key(item: item, span: span, unit: model.unit, revision: model.revision)) {
            let r = span.dayRange(today: model.today, calendar: calendar)
            let query = UsageQuery(range: DayRange(since: r.since, until: r.until), source: item.source)
            cells = (try? await model.provider.heatmap(query, unit: model.unit)) ?? []
            hovered = nil
        }
    }

    private struct Key: Hashable {
        var item: SidebarItem
        var span: HeatmapSpan
        var unit: DisplayUnit
        var revision: Int
    }

    private var subtitle: String {
        let active = cells.filter { $0.level > 0 }.count
        let total = cells.reduce(0) { $0 + $1.amount.value(model.unit) }
        return "\(Fmt.value(total, model.unit)) across \(active) active days"
    }

    // MARK: Layout

    private struct Layout {
        var cell: CGFloat
        var gap: CGFloat
        var leftGutter: CGFloat = 30
        var topGutter: CGFloat = 16
        var step: CGFloat { cell + gap }
        var height: CGFloat { topGutter + 7 * step }
    }

    /// Monday of the week containing the first day of the span.
    private var gridStart: Date {
        let r = span.dayRange(today: model.today, calendar: calendar)
        return calendar.dateInterval(of: .weekOfYear, for: r.since)?.start ?? r.since
    }

    private func position(of day: Date) -> (col: Int, row: Int) {
        let days = calendar.dateComponents([.day], from: gridStart, to: day).day ?? 0
        return (days / 7, days % 7)
    }

    private func color(level: Int) -> Color {
        switch level {
        case 0: Color.secondary.opacity(0.13)
        case 1: tint.opacity(0.32)
        case 2: tint.opacity(0.52)
        case 3: tint.opacity(0.76)
        default: tint
        }
    }

    private var grid: some View {
        GeometryReader { geo in
            let layout = Self.layout(for: geo.size.width)
            let cell = layout.cell
            let byPosition = Dictionary(cells.map { (key(position(of: $0.day)), $0) }, uniquingKeysWith: { a, _ in a })

            Canvas { ctx, _ in
                // Weekday labels.
                for (row, name) in [(0, "Mon"), (2, "Wed"), (4, "Fri")] {
                    let y = layout.topGutter + CGFloat(row) * layout.step + cell / 2
                    ctx.draw(Text(name).font(.system(size: 9)).foregroundStyle(.secondary),
                             at: CGPoint(x: 0, y: y), anchor: .leading)
                }
                // Month labels where a month starts within a column.
                var lastMonth = -1
                for col in 0..<53 {
                    guard let day = calendar.date(byAdding: .day, value: col * 7, to: gridStart) else { continue }
                    let month = calendar.component(.month, from: day)
                    if month != lastMonth {
                        if col < 51, lastMonth != -1 || calendar.component(.day, from: day) <= 7 {
                            let x = layout.leftGutter + CGFloat(col) * layout.step
                            ctx.draw(Text(day.formatted(.dateTime.month(.abbreviated))).font(.system(size: 9)).foregroundStyle(.secondary),
                                     at: CGPoint(x: x, y: 0), anchor: .topLeading)
                        }
                        lastMonth = month
                    }
                }
                // Cells.
                for col in 0..<53 {
                    for row in 0..<7 {
                        guard let c = byPosition[key((col, row))] else { continue }
                        let rect = CGRect(
                            x: layout.leftGutter + CGFloat(col) * layout.step,
                            y: layout.topGutter + CGFloat(row) * layout.step,
                            width: cell, height: cell)
                        ctx.fill(Path(roundedRect: rect, cornerRadius: cell * 0.22), with: .color(color(level: c.level)))
                        if hovered?.day == c.day {
                            ctx.stroke(Path(roundedRect: rect.insetBy(dx: -1, dy: -1), cornerRadius: cell * 0.3),
                                       with: .color(.primary.opacity(0.8)), lineWidth: 1.5)
                        }
                    }
                }
            }
            .onContinuousHover { phase in
                switch phase {
                case .active(let p):
                    let col = Int((p.x - layout.leftGutter) / layout.step)
                    let row = Int((p.y - layout.topGutter) / layout.step)
                    if p.x >= layout.leftGutter, p.y >= layout.topGutter, (0..<53).contains(col), (0..<7).contains(row),
                       let c = byPosition[key((col, row))]
                    {
                        hovered = c
                        hoverPoint = CGPoint(
                            x: layout.leftGutter + CGFloat(col) * layout.step + cell / 2,
                            y: layout.topGutter + CGFloat(row) * layout.step)
                    } else {
                        hovered = nil
                    }
                case .ended:
                    hovered = nil
                }
            }
            .overlay(alignment: .topLeading) {
                if let hovered {
                    let point = hoverPoint
                    let width = geo.size.width
                    HeatmapPopover(cell: hovered, unit: model.unit)
                        .fixedSize()
                        .alignmentGuide(.leading) { d in
                            // Center over the cell, clamped to the grid.
                            let x = point.x - d.width / 2
                            return -min(max(0, x), width - d.width)
                        }
                        .alignmentGuide(.top) { d in -(point.y - d.height - 6) }
                        .allowsHitTesting(false)
                }
            }
            .frame(height: layout.height)
        }
        .frame(height: Self.layout(for: gridWidth).height)
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { gridWidth = $0 }
    }

    private static func layout(for width: CGFloat) -> Layout {
        let gap: CGFloat = 3
        return Layout(cell: max(6, min(16, (width - 30) / 53 - gap)), gap: gap)
    }

    private func key(_ p: (col: Int, row: Int)) -> Int { p.col * 7 + p.row }

    private var legend: some View {
        HStack(spacing: 4) {
            Spacer()
            Text("Less").font(.caption2).foregroundStyle(.secondary)
            ForEach(0..<5) { level in
                RoundedRectangle(cornerRadius: 2.5)
                    .fill(color(level: level))
                    .frame(width: 11, height: 11)
            }
            Text("More").font(.caption2).foregroundStyle(.secondary)
        }
    }
}

/// The hover bubble: date, $ and tokens.
private struct HeatmapPopover: View {
    let cell: HeatmapCell
    let unit: DisplayUnit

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
