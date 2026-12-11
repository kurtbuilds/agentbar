import Foundation

/// Grid positions, month labels and the position→cell map for the heatmap, computed once per data
/// load (off the main actor) instead of in `body`.
///
/// Columns are Monday-first weeks starting with the week that contains `since`. A span usually
/// needs 53 columns; a leap year that starts on a Sunday needs 54. The grid always has at least
/// 53 so partial years keep the same cell size.
struct HeatmapLayout: Sendable, Equatable {
    struct Cell: Sendable, Equatable {
        var col: Int
        var row: Int
        var data: HeatmapCell
    }

    struct MonthLabel: Sendable, Equatable {
        var col: Int
        var text: String
    }

    static let minColumns = 53

    let columns: Int
    let cells: [Cell]
    let monthLabels: [MonthLabel]
    let unit: DisplayUnit
    /// Sum of `unit` over the span, and the number of days with usage.
    let total: Double
    let activeDays: Int
    private let index: [Int: Int]

    static let empty = HeatmapLayout(cells: [], since: .distantPast, until: .distantPast, unit: .cost, calendar: .current)

    init(cells input: [HeatmapCell], since: Date, until: Date, unit: DisplayUnit, calendar: Calendar) {
        self.unit = unit
        let gridStart = calendar.dateInterval(of: .weekOfYear, for: since)?.start ?? since
        func offset(_ day: Date) -> Int? {
            calendar.dateComponents([.day], from: gridStart, to: day).day
        }

        var cells: [Cell] = []
        var index: [Int: Int] = [:]
        cells.reserveCapacity(input.count)
        for c in input {
            guard let days = offset(c.day), days >= 0 else { continue }
            let col = days / 7, row = days % 7
            index[col * 7 + row] = cells.count
            cells.append(Cell(col: col, row: row, data: c))
        }
        let lastCol = max(offset(until).map { $0 / 7 } ?? 0, cells.last?.col ?? 0)
        let columns = max(Self.minColumns, lastCol + 1)

        // A month label goes over the first column whose Monday falls in a new month. The first
        // column gets one only if it starts within the month's first week; the last two never do
        // (no room).
        var labels: [MonthLabel] = []
        var lastMonth = -1
        for col in 0..<columns {
            guard let day = calendar.date(byAdding: .day, value: col * 7, to: gridStart) else { continue }
            let month = calendar.component(.month, from: day)
            guard month != lastMonth else { continue }
            if col < columns - 2, lastMonth != -1 || calendar.component(.day, from: day) <= 7 {
                labels.append(MonthLabel(col: col, text: day.formatted(.dateTime.month(.abbreviated))))
            }
            lastMonth = month
        }

        self.columns = columns
        self.cells = cells
        self.index = index
        self.monthLabels = labels
        self.total = input.reduce(0) { $0 + $1.amount.value(unit) }
        self.activeDays = input.filter { $0.level > 0 }.count
    }

    func cell(col: Int, row: Int) -> Cell? {
        guard (0..<columns).contains(col), (0..<7).contains(row), let i = index[col * 7 + row] else { return nil }
        return cells[i]
    }
}
