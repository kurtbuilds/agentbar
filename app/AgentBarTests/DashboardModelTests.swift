import Foundation
import Testing
@testable import AgentBar

@MainActor
@Suite("DashboardModel cancellation and staleness")
struct DashboardModelTests {
    @Test("A slow, superseded load never overwrites the newer selection")
    func supersededLoadIsDropped() async throws {
        // A frozen clock: today's partial-day amounts scale with the time of day, so comparing
        // two summaries taken 400 ms apart needs a fixed "now".
        let provider = ScriptedProvider(clock: TestClock())
        await provider.setDelay(.milliseconds(400), for: nil)  // Overall is slow
        let dashboard = DashboardModel(provider: provider)
        dashboard.isActive = true

        dashboard.request(dashboardKey(.overall))
        dashboard.request(dashboardKey(.source(.codex)))
        await dashboard.waitUntilLoaded()

        #expect(dashboard.snapshot?.key.selection == .source(.codex))
        let codex = try await provider.base.summary(UsageQuery(source: .codex))
        #expect(dashboard.snapshot?.summary.allTime == codex.allTime)

        // Outlive the Overall delay: its result must not land.
        try await Task.sleep(for: .milliseconds(500))
        #expect(dashboard.snapshot?.key.selection == .source(.codex))
        #expect(dashboard.snapshot?.summary.allTime == codex.allTime)
        // And it was actually cancelled, not just ignored.
        #expect(await provider.cancelledQueries.contains(nil))
    }

    @Test("Changing the selection clears the previous source's numbers at once")
    func selectionChangeClearsSnapshot() async throws {
        let provider = ScriptedProvider()
        let dashboard = DashboardModel(provider: provider)
        dashboard.isActive = true
        dashboard.request(dashboardKey(.overall))
        await dashboard.waitUntilLoaded()
        #expect(dashboard.snapshot?.key.selection == .overall)

        await provider.setDelay(.milliseconds(150), for: .claude)
        dashboard.request(dashboardKey(.source(.claude)))
        #expect(dashboard.snapshot == nil)
        #expect(dashboard.isLoading)

        await dashboard.waitUntilLoaded()
        #expect(dashboard.snapshot?.key.selection == .source(.claude))
        #expect(dashboard.isLoading == false)
    }

    @Test("A unit change keeps the old snapshot, tagged with its own unit, until the new one lands")
    func unitChangeKeepsConsistentSnapshot() async throws {
        let provider = ScriptedProvider()
        let dashboard = DashboardModel(provider: provider)
        dashboard.isActive = true
        dashboard.request(dashboardKey(.overall, unit: .cost))
        await dashboard.waitUntilLoaded()

        await provider.setDelay(.milliseconds(100), for: nil)
        dashboard.request(dashboardKey(.overall, unit: .tokens))
        #expect(dashboard.snapshot?.key.unit == .cost)
        #expect(dashboard.snapshot?.gauge.unit == .cost)
        #expect(dashboard.snapshot?.heatmap.unit == .cost)

        await dashboard.waitUntilLoaded()
        #expect(dashboard.snapshot?.key.unit == .tokens)
        #expect(dashboard.snapshot?.gauge.unit == .tokens)
        #expect(dashboard.snapshot?.heatmap.unit == .tokens)
    }

    @Test("Rapid key changes end on the last key")
    func rapidChangesSettleOnLastKey() async throws {
        let provider = ScriptedProvider()
        await provider.setDelay(.milliseconds(30), for: nil)
        await provider.setDelay(.milliseconds(60), for: .claude)
        await provider.setDelay(.milliseconds(10), for: .codex)
        let dashboard = DashboardModel(provider: provider)
        dashboard.isActive = true
        let sequence: [SidebarItem] = [.overall, .source(.claude), .source(.codex), .overall, .source(.claude)]
        for item in sequence {
            dashboard.request(dashboardKey(item))
            try await Task.sleep(for: .milliseconds(5))
        }
        await dashboard.waitUntilLoaded()
        try await Task.sleep(for: .milliseconds(150))
        #expect(dashboard.snapshot?.key.selection == .source(.claude))
    }

    @Test("Requests made while inactive load when the window opens")
    func inactiveDefersLoading() async throws {
        let provider = ScriptedProvider()
        let dashboard = DashboardModel(provider: provider)
        dashboard.request(dashboardKey(.overall))
        await dashboard.waitUntilLoaded()
        #expect(dashboard.snapshot == nil)
        dashboard.isActive = true
        await dashboard.waitUntilLoaded()
        #expect(dashboard.snapshot?.key.selection == .overall)
    }

    @Test("The mock provider propagates cancellation instead of swallowing it")
    func mockPropagatesCancellation() async throws {
        let mock = MockUsageProvider(scenario: .normal, latency: .seconds(5))
        let task = Task { try await mock.summary(UsageQuery()) }
        task.cancel()
        await #expect(throws: CancellationError.self) { try await task.value }
    }
}

@MainActor
@Suite("AppModel refresh, gauge and settings lifecycle")
struct AppModelLifecycleTests {
    @Test("Refreshes requested during an ingest coalesce into exactly one more pass")
    func refreshCoalesces() async throws {
        let provider = ScriptedProvider()
        await provider.setRefreshDelay(.milliseconds(100))
        let model = makeModel(provider)

        let first = Task { await model.refresh() }
        await Task.yield()
        let second = Task { await model.refresh() }
        let third = Task { await model.refresh() }
        await first.value
        await second.value
        await third.value
        #expect(await provider.refreshCount == 2)
        #expect(model.isRefreshing == false)

        await model.refresh()
        #expect(await provider.refreshCount == 3)
    }

    @Test("Enabling a source mid-ingest is picked up by another pass")
    func enableDuringIngestIsNotLost() async throws {
        let provider = ScriptedProvider(scenario: .newsource)
        await provider.setRefreshDelay(.milliseconds(80))
        let model = makeModel(provider)
        await model.start(ingest: false)
        #expect(model.todayBySource[.antigravity] == nil)

        let ingest = Task { await model.refresh() }
        await Task.yield()
        await model.setSourceEnabled(.antigravity, true)
        await ingest.value

        #expect(await provider.refreshCount == 2)
        #expect(model.enabledSources.contains { $0.source == .antigravity })
        #expect(model.todayBySource[.antigravity] != nil)
    }

    @Test("The Overall gauge entering the model is sanitized")
    func gaugeIsSanitized() async throws {
        let provider = ScriptedProvider()
        await provider.setPoisonGauge(true)
        let model = makeModel(provider)
        await model.reloadGauge()
        let gauge = try #require(model.gauge)
        #expect(gauge.fill == 0)
        #expect(gauge.today == 0)
        #expect(gauge.baseline == nil)
        _ = GaugeText.tooltip(gauge)  // must not trap
    }

    @Test("Gauge results are tagged with their unit; a toggle mid-load wins")
    func gaugeFollowsLatestUnit() async throws {
        let provider = ScriptedProvider()
        await provider.setDelay(.milliseconds(80), for: nil)
        let model = makeModel(provider)
        model.unit = .cost
        let load = Task { await model.reloadGauge() }
        await Task.yield()
        model.unit = .tokens
        await load.value
        await model.reloadGauge()
        #expect(model.gauge?.unit == .tokens)
    }

    @Test("A new logical day invalidates everything, not just the gauge")
    func dayChangeInvalidatesEverything() async throws {
        let clock = TestClock()
        let provider = ScriptedProvider(clock: clock)
        let model = makeModel(provider)
        model.dashboard.isActive = true
        await model.start(ingest: false)
        await model.dashboard.waitUntilLoaded()
        let day = try #require(model.gauge?.day)

        await model.minuteTick()
        #expect(model.lastInvalidation != .dayChanged)

        clock.advance(days: 1)
        await model.minuteTick()
        await model.dashboard.waitUntilLoaded()
        #expect(model.lastInvalidation == .dayChanged)
        #expect(model.gauge?.day != day)
        #expect(model.dashboard.snapshot?.key.today == model.gauge?.day)
    }

    @Test("Settings writes run in order")
    func settingsWritesAreSerialized() async throws {
        let provider = ScriptedProvider()
        let model = makeModel(provider)
        await model.loadSettings()
        var tasks: [Task<Void, Never>] = []
        for flag in [false, true, false, true] {
            tasks.append(Task { await model.updateSettings { $0.showUnpricedWarnings = flag } })
        }
        for t in tasks { await t.value }
        let writes = await provider.settingsWrites.map(\.showUnpricedWarnings)
        #expect(writes == [false, true, false, true])
        #expect(model.settings.showUnpricedWarnings == true)
    }

    @Test("A failed settings write rolls the local value back")
    func failedWriteRollsBack() async throws {
        let provider = ScriptedProvider()
        let model = makeModel(provider)
        await model.loadSettings()
        #expect(model.settings.priceRefreshEnabled)

        await provider.setFailSettingsWrites(true)
        let write = Task { await model.updateSettings { $0.priceRefreshEnabled = false } }
        await Task.yield()
        #expect(model.settings.priceRefreshEnabled == false)  // optimistic
        await write.value
        #expect(model.settings.priceRefreshEnabled == true)  // rolled back
        #expect(model.lastError != nil)
    }

    @Test("Onboarding state comes from the provider's settings")
    func onboardingFromProvider() async throws {
        let firstRun = makeModel(ScriptedProvider(scenario: .firstrun))
        await firstRun.start(ingest: false)
        #expect(firstRun.showOnboarding)

        await firstRun.completeOnboarding(enabled: [.claude: true, .codex: true])
        #expect(firstRun.showOnboarding == false)
        #expect(firstRun.settings.onboardingCompleted)

        let returning = makeModel(ScriptedProvider(scenario: .normal))
        await returning.start(ingest: false)
        #expect(returning.showOnboarding == false)
    }
}
