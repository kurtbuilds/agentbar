import Foundation
import Testing
@testable import AgentBar

@MainActor
@Suite struct PriceRefreshTests {
    private func model() async -> AppModel {
        let model = makeModel(MockUsageProvider(scenario: .normal, latency: .zero, ingestLatency: .zero))
        await model.start(ingest: false)
        return model
    }

    @Test func refreshesOncePerDayAndCaches() async throws {
        let model = await model()
        // The mock scenario last refreshed 3 hours ago.
        #expect(!model.priceRefreshDue())
        let tomorrow = Date().addingTimeInterval(25 * 3600)
        #expect(model.priceRefreshDue(now: tomorrow))

        let cache = FileManager.default.temporaryDirectory.appending(path: "AgentBarPrices-\(UUID().uuidString)/models-dev.json")
        defer { try? FileManager.default.removeItem(at: cache.deletingLastPathComponent()) }
        let fetches = Counter()
        await model.refreshPricesIfDue(now: tomorrow, cache: cache) {
            await fetches.increment()
            return Data(#"{"anthropic": {"models": {}}}"#.utf8)
        }
        #expect(await fetches.value == 1)
        #expect(FileManager.default.fileExists(atPath: cache.path))
        let last = try #require(model.settings.lastPriceRefresh)
        #expect(Date().timeIntervalSince(last) < 60)
        // Not due again right away.
        await model.refreshPricesIfDue(cache: cache) {
            await fetches.increment()
            return Data()
        }
        #expect(await fetches.value == 1)
    }

    @Test func failuresAreSilentAndDisabledSkipsTheFetch() async {
        let model = await model()
        let before = model.settings.lastPriceRefresh
        let later = Date().addingTimeInterval(48 * 3600)
        await model.refreshPricesIfDue(now: later) { throw URLError(.notConnectedToInternet) }
        await model.refreshPricesIfDue(now: later) { Data("<html>".utf8) }
        #expect(model.settings.lastPriceRefresh == before)
        #expect(model.lastError == nil)

        await model.updateSettings { $0.priceRefreshEnabled = false }
        #expect(!model.priceRefreshDue(now: later))
        let fetches = Counter()
        await model.refreshPricesIfDue(now: later) {
            await fetches.increment()
            return Data("{}".utf8)
        }
        #expect(await fetches.value == 0)
    }
}

actor Counter {
    private(set) var value = 0
    func increment() { value += 1 }
}
