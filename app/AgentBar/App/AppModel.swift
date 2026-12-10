import Foundation
import Observation

/// App-wide state shared by the status item and every window.
@MainActor
@Observable
final class AppModel {
    let provider: any UsageProvider
    let mockScenario: MockScenario

    /// Global `$ | Tokens` toggle; persisted.
    var unit: DisplayUnit {
        didSet {
            UserDefaults.standard.set(unit.rawValue, forKey: Keys.unit)
            Task { await reloadGauge() }
        }
    }

    private(set) var gauge: GaugeState?
    private(set) var sources: [SourceStatus] = []
    private(set) var isRefreshing = false
    private(set) var lastRefresh: Date?
    private(set) var lastError: String?
    /// Bumped whenever underlying data may have changed; views reload on change.
    private(set) var revision = 0

    enum Keys {
        static let unit = "displayUnit"
    }

    init(provider: any UsageProvider, mockScenario: MockScenario = .normal) {
        self.provider = provider
        self.mockScenario = mockScenario
        self.unit = UserDefaults.standard.string(forKey: Keys.unit).flatMap(DisplayUnit.init(rawValue:)) ?? .cost
    }

    var enabledSources: [SourceStatus] { sources.filter(\.enabled) }

    func displayName(_ source: SourceID) -> String {
        sources.first { $0.source == source }?.displayName ?? source.defaultName
    }

    /// Runs an incremental ingest, then reloads everything.
    func refresh() async {
        guard !isRefreshing else { return }
        isRefreshing = true
        defer { isRefreshing = false }
        do {
            try await provider.refresh()
            lastRefresh = Date()
            lastError = nil
        } catch {
            lastError = error.localizedDescription
        }
        await reload()
    }

    /// Reloads cached state without ingesting.
    func reload() async {
        await reloadSources()
        await reloadGauge()
        revision += 1
    }

    func reloadGauge() async {
        do { gauge = try await provider.gauge(unit: unit) } catch { lastError = error.localizedDescription }
    }

    func reloadSources() async {
        do { sources = try await provider.sources() } catch { lastError = error.localizedDescription }
    }
}
