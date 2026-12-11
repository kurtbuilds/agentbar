import Foundation
import Testing
@testable import AgentBar

@Suite("Non-finite safety")
struct SanitizingTests {
    private func gauge(fill: Double, today: Double = 1, baseline: Double? = 1) -> GaugeState {
        GaugeState(fill: fill, mode: .trailing7d, unit: .cost, today: today, baseline: baseline, baselineDays: [], day: Date())
    }

    @Test("NaN, infinities and negatives become safe values", arguments: [Double.nan, .infinity, -.infinity, -3])
    func nonFiniteFill(_ bad: Double) {
        let g = gauge(fill: bad, today: bad, baseline: bad).sanitized()
        #expect(g.fill == 0)
        #expect(g.today == 0)
        #expect(g.baseline == nil)
    }

    @Test("Finite values pass through; huge fills are capped")
    func finiteValues() {
        let g = gauge(fill: 1.25, today: 12.4, baseline: 9.92).sanitized()
        #expect(g.fill == 1.25)
        #expect(g.today == 12.4)
        #expect(g.baseline == 9.92)
        #expect(gauge(fill: 1e300).sanitized().fill == GaugeState.maxFill)
        #expect(gauge(fill: 1, baseline: 0).sanitized().baseline == nil)
    }

    @Test("Percent formatting never traps", arguments: [Double.nan, .infinity, -.infinity, 1e300, 0.834])
    func percentNeverTraps(_ v: Double) {
        #expect(!Fmt.percent(v).isEmpty)
        #expect(!GaugeText.baselineDescription(gauge(fill: v)).isEmpty)
    }

    @Test("Ring laps draw the final lap's position")
    func lapGeometry() {
        #expect(RingRenderer.lapGeometry(0.3) == (0, 0.3))
        #expect(RingRenderer.lapGeometry(1.0) == (0, 1.0))
        #expect(RingRenderer.lapGeometry(2.0) == (1, 1.0))
        let twelve = RingRenderer.lapGeometry(12.25)
        #expect(twelve.completed == 12)
        #expect(abs(twelve.final - 0.25) < 1e-9)
        #expect(RingRenderer.lapGeometry(.nan) == (0, 0))
        #expect(RingRenderer.lapGeometry(.infinity) == (0, 0))
        #expect(RingRenderer.lapGeometry(1e300).completed <= Int(GaugeState.maxFill))
    }
}

@Suite("Mock gauge follows SPEC §6")
struct MockGaugeTests {
    @Test("Overall with a year of history uses weekday mode over same-weekday past days")
    func overallWeekdayMode() async throws {
        let mock = MockUsageProvider(scenario: .normal, latency: .zero)
        let g = try await mock.gauge(unit: .cost, source: nil)
        #expect(g.mode == .weekday4w)
        #expect(g.baselineDays.count >= 2)
        let cal = Calendar.current
        for d in g.baselineDays {
            #expect(d < g.day)
            #expect(cal.mondayFirstWeekday(of: d) == cal.mondayFirstWeekday(of: g.day))
        }
    }

    @Test("A source with under 28 days of history can't use weekday mode")
    func shortHistorySource() async throws {
        let mock = MockUsageProvider(scenario: .normal, latency: .zero)
        let g = try await mock.gauge(unit: .tokens, source: .antigravity)
        #expect(g.mode != .weekday4w)
        #expect(g.unit == .tokens)
    }

    @Test("No history means time-of-day mode")
    func noHistory() async throws {
        let mock = MockUsageProvider(scenario: .firstrun, latency: .zero)
        let g = try await mock.gauge(unit: .cost, source: nil)
        #expect(g.mode == .timeOfDay)
        #expect(g.baseline == nil)
        #expect((0...1).contains(g.fill))
    }
}

@Suite("Heatmap layout")
struct HeatmapLayoutTests {
    private let calendar = DashboardModel.calendar

    private func year(_ y: Int) -> HeatmapLayout {
        let start = calendar.date(from: DateComponents(year: y, month: 1, day: 1))!
        let end = calendar.date(from: DateComponents(year: y, month: 12, day: 31))!
        var cells: [HeatmapCell] = []
        var d = start
        while d <= end {
            cells.append(HeatmapCell(day: d, amount: .zero, level: 0))
            d = calendar.date(byAdding: .day, value: 1, to: d)!
        }
        return HeatmapLayout(cells: cells, since: start, until: end, unit: .cost, calendar: calendar)
    }

    @Test("A leap year starting on Sunday needs 54 columns")
    func fiftyFourColumns() throws {
        let layout = year(2012)  // Jan 1, 2012 was a Sunday
        #expect(layout.columns == 54)
        #expect(layout.cells.count == 366)
        let first = try #require(layout.cell(col: 0, row: 6))
        #expect(calendar.component(.day, from: first.data.day) == 1)
        let last = try #require(layout.cell(col: 53, row: 0))  // Mon, Dec 31
        #expect(calendar.component(.month, from: last.data.day) == 12)
        #expect(calendar.component(.day, from: last.data.day) == 31)
    }

    @Test("Ordinary years use 53 columns, and lookups outside the grid return nil")
    func ordinaryYear() {
        let layout = year(2025)
        #expect(layout.columns == 53)
        #expect(layout.cell(col: -1, row: 0) == nil)
        #expect(layout.cell(col: 53, row: 0) == nil)
        #expect(layout.cell(col: 0, row: 7) == nil)
        // Jan 1, 2025 is a Wednesday: column 0 starts in December, so January labels column 1.
        #expect(layout.monthLabels.first?.col == 1)
        #expect(layout.monthLabels.count == 12)
    }

    @Test("Hit testing ignores non-finite and out-of-range points")
    func hitTesting() {
        let m = HeatmapMetrics(width: 800, columns: 53)
        #expect(m.position(at: CGPoint(x: CGFloat.nan, y: 20)) == nil)
        #expect(m.position(at: CGPoint(x: 10, y: 20)) == nil)  // in the gutter
        let p = m.position(at: CGPoint(x: m.leftGutter + 1, y: m.topGutter + 1))
        #expect(p?.col == 0 && p?.row == 0)
        #expect(HeatmapMetrics(width: .infinity, columns: 0).cell >= 6)
    }
}
