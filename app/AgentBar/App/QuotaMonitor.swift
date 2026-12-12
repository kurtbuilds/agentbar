import Foundation
import Observation

/// Keeps the subscription quota current while the menu bar shows it.
///
/// Checks every 5 minutes while active (15 after a failure). Claude's last good numbers are kept
/// in `UserDefaults`, so after a relaunch, or while Claude Code's token is expired, the ring still
/// shows them (with their age in the tooltip, and windows whose reset passed shown as empty).
@MainActor
@Observable
final class QuotaMonitor {
    private(set) var snapshot = QuotaSnapshot()
    private(set) var lastChecked: Date?
    private(set) var isChecking = false

    static let interval: TimeInterval = 5 * 60
    static let failureInterval: TimeInterval = 15 * 60
    static let storedClaudeKey = "quota.claude.lastGood"

    @ObservationIgnored private let claude: ClaudeQuotaReader
    @ObservationIgnored private let codex: @Sendable () async -> ProviderQuota?
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private var loop: Task<Void, Never>?

    init(
        claude: ClaudeQuotaReader = ClaudeQuotaReader(),
        codex: @escaping @Sendable () async -> ProviderQuota? = { await CodexQuotaReader(sessionsRoot: CodexQuotaReader.defaultRoot).read() },
        defaults: UserDefaults = .standard
    ) {
        self.claude = claude
        self.codex = codex
        self.defaults = defaults
        if let data = defaults.data(forKey: Self.storedClaudeKey),
           let stored = try? JSONDecoder().decode(ProviderQuota.self, from: data) {
            snapshot.claude = stored
        }
    }

    /// Fixed numbers for `-AgentBarMock` and previews; never touches the Keychain or network.
    static func mock(now: Date = Date()) -> QuotaMonitor {
        let claude = ClaudeQuotaReader(
            readCredentials: { Data(#"{"claudeAiOauth":{"accessToken":"mock"}}"#.utf8) },
            fetch: { request in
                let body = #"{"five_hour":{"utilization":62,"resets_at":null},"seven_day":{"utilization":31,"resets_at":null}}"#
                return (Data(body.utf8), HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!)
            })
        let codex = ProviderQuota(
            windows: [QuotaWindow(source: .codex, label: "weekly", fraction: 0.18, resetsAt: now.addingTimeInterval(4 * 86400))],
            asOf: now)
        return QuotaMonitor(claude: claude, codex: { codex }, defaults: UserDefaults(suiteName: "AgentBarMockQuota") ?? .standard)
    }

    /// Starts or stops the periodic check. Starting checks right away.
    func setActive(_ active: Bool) {
        if active {
            guard loop == nil else { return }
            loop = Task { [weak self] in
                while !Task.isCancelled {
                    guard let self else { return }
                    await self.check()
                    let wait = self.snapshot.claudeStatus.isFailure ? Self.failureInterval : Self.interval
                    try? await Task.sleep(for: .seconds(wait))
                }
            }
        } else {
            loop?.cancel()
            loop = nil
        }
    }

    var isActive: Bool { loop != nil }

    /// Checks now unless the periodic check is running or the last check is recent.
    func checkIfStale() async {
        guard !isActive else { return }
        if let lastChecked, Date().timeIntervalSince(lastChecked) < Self.interval { return }
        await check()
    }

    /// Checks both providers now.
    func check() async {
        guard !isChecking else { return }
        isChecking = true
        defer { isChecking = false }

        async let codexQuota = codex()
        let outcome = await claude.read()
        let now = Date()
        switch outcome {
        case .quota(let windows):
            let quota = ProviderQuota(windows: windows, asOf: now)
            snapshot.claude = quota
            snapshot.claudeStatus = .ok
            if let data = try? JSONEncoder().encode(quota) { defaults.set(data, forKey: Self.storedClaudeKey) }
        case .notSignedIn:
            snapshot.claude = nil
            snapshot.claudeStatus = .notSignedIn
            defaults.removeObject(forKey: Self.storedClaudeKey)
        case .waitingForClaudeCode:
            snapshot.claudeStatus = .waitingForClaudeCode
        case .failed(let message):
            snapshot.claudeStatus = .failed(message)
        }
        snapshot.codex = await codexQuota
        lastChecked = now
    }
}

extension ClaudeQuotaStatus {
    var isFailure: Bool {
        if case .failed = self { return true }
        return false
    }
}
