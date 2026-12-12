import Foundation
import Testing
@testable import AgentBar

struct QuotaParsingTests {
    @Test func claudeLimitsArray() throws {
        let body = #"""
        {"five_hour": null,
         "seven_day": {"utilization": 2.0, "resets_at": "2026-12-18T23:59:59.592383+00:00"},
         "limits": [
           {"kind": "weekly_all", "group": "weekly", "percent": 2, "percent_precise": 1.6,
            "resets_at": "2026-12-18T23:59:59.592383+00:00", "scope": null, "is_active": true},
           {"kind": "weekly_scoped", "group": "weekly", "percent": 0, "percent_precise": 0.0,
            "resets_at": "2026-12-19T00:00:00+00:00", "is_active": false,
            "scope": {"model": {"id": null, "display_name": "Fable"}}},
           {"kind": "five_hour", "group": "five_hour", "percent": 40, "is_active": true,
            "resets_at": "2026-12-12T03:00:00Z",
            "scope": {"model": {"display_name": "Opus"}}}
         ]}
        """#
        let windows = try #require(QuotaParsing.claudeUsage(Data(body.utf8)))
        #expect(windows.map(\.label) == ["weekly", "5-hour (Opus)"], "inactive 0% windows are dropped")
        #expect(abs(windows[0].fraction - 0.016) < 1e-9)
        #expect(windows[0].resetsAt == Date(timeIntervalSince1970: 1_797_638_399))
        #expect(windows[1].resetsAt == Date(timeIntervalSince1970: 1_797_044_400))
    }

    @Test func claudeLegacyShape() throws {
        let body = #"{"five_hour":{"utilization":62,"resets_at":null},"seven_day":{"utilization":31.5,"resets_at":"2026-12-18T00:00:00+00:00"},"seven_day_opus":null}"#
        let windows = try #require(QuotaParsing.claudeUsage(Data(body.utf8)))
        #expect(windows.map(\.label) == ["5-hour", "weekly"])
        #expect(abs(windows[0].fraction - 0.62) < 1e-9)
        #expect(windows[0].resetsAt == nil)
    }

    @Test func claudeUnrecognized() {
        #expect(QuotaParsing.claudeUsage(Data(#"{"error":"nope"}"#.utf8)) == nil)
        #expect(QuotaParsing.claudeUsage(Data("not json".utf8)) == nil)
    }

    @Test func codexLine() throws {
        let line = #"{"timestamp":"2026-12-11T22:05:50.123Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":12.5,"window_minutes":300,"resets_at":1797631732},"secondary":{"used_percent":40,"window_minutes":10080,"resets_in_seconds":3600},"plan_type":"pro"}}}"#
        let quota = try #require(QuotaParsing.codexLine(Substring(line)))
        #expect(quota.windows.map(\.label) == ["5-hour", "weekly"])
        #expect(abs(quota.windows[0].fraction - 0.125) < 1e-9)
        #expect(quota.windows[0].resetsAt == Date(timeIntervalSince1970: 1_797_631_732))
        #expect(quota.windows[1].resetsAt == quota.asOf.addingTimeInterval(3600))
        #expect(QuotaParsing.codexLine(#"{"payload":{"type":"token_count","rate_limits":null}}"#) == nil)
        // 0 and 1 are numbers, not booleans.
        let one = #"{"timestamp":"2026-12-11T22:00:00Z","payload":{"rate_limits":{"primary":{"used_percent":1.0,"window_minutes":10080},"secondary":{"used_percent":0,"window_minutes":300}}}}"#
        #expect(QuotaParsing.codexLine(Substring(one))?.windows.map(\.fraction) == [0.01, 0])
    }

    @Test func codexReadsNewestLineFromTail() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString).appendingPathComponent("2026/12/11")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let filler = String(repeating: #"{"type":"response_item","payload":{"text":"xxxxxxxxxxxxxxxxxxxxxxxx"}}"# + "\n", count: 8000)
        func limits(_ p: Int) -> String {
            #"{"timestamp":"2026-12-11T22:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":"# + "\(p)" + #","window_minutes":10080,"resets_at":1797631732}}}}"# + "\n"
        }
        let file = dir.appendingPathComponent("rollout-2026-12-11T14-00-00-a.jsonl")
        try (limits(5) + filler + limits(9) + filler).write(to: file, atomically: true, encoding: .utf8)
        let root = dir.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        #expect(CodexQuotaReader.recentRollouts(in: root, limit: 6).map(\.lastPathComponent) == [file.lastPathComponent])
        let quota = try #require(CodexQuotaReader.lastQuota(in: file))
        #expect(abs((quota.windows.first?.fraction ?? 0) - 0.09) < 1e-9)
    }

    @Test func minutesLabel() {
        #expect(QuotaParsing.minutesLabel(300) == "5-hour")
        #expect(QuotaParsing.minutesLabel(10080) == "weekly")
        #expect(QuotaParsing.minutesLabel(1440) == "1-day")
        #expect(QuotaParsing.minutesLabel(45) == "45-minute")
    }
}

struct QuotaSnapshotTests {
    @Test func expiredWindowsCountAsEmptyAndFullestWins() {
        let now = Date(timeIntervalSince1970: 1_000_000)
        let snapshot = QuotaSnapshot(
            claude: ProviderQuota(windows: [
                QuotaWindow(source: .claude, label: "5-hour", fraction: 0.9, resetsAt: now.addingTimeInterval(-1)),
                QuotaWindow(source: .claude, label: "weekly", fraction: 0.3, resetsAt: now.addingTimeInterval(3600)),
            ], asOf: now),
            codex: ProviderQuota(windows: [
                QuotaWindow(source: .codex, label: "weekly", fraction: 0.5, resetsAt: nil),
            ], asOf: now))
        let windows = snapshot.windows(at: now)
        #expect(windows[0].fraction == 0, "a window past its reset is empty")
        #expect(windows[0].resetsAt == nil)
        #expect(snapshot.fullest(at: now)?.source == .codex)
        #expect(QuotaSnapshot().fullest(at: now) == nil)
    }

    @Test func tooltipNotes() {
        let now = Date()
        var snapshot = QuotaSnapshot(claudeStatus: .notSignedIn)
        #expect(QuotaText.tooltip(snapshot, now: now).contains("No subscription usage yet"))
        #expect(QuotaText.tooltip(snapshot, now: now).contains("sign in to Claude Code"))
        snapshot.claude = ProviderQuota(windows: [QuotaWindow(source: .claude, label: "weekly", fraction: 0.42, resetsAt: nil)], asOf: now)
        snapshot.claudeStatus = .waitingForClaudeCode
        let text = QuotaText.tooltip(snapshot, now: now)
        #expect(text.hasPrefix("Claude Code weekly 42%"), Comment(rawValue: text))
        #expect(text.contains("updates after Claude Code next runs"), Comment(rawValue: text))
    }
}

struct ClaudeQuotaReaderTests {
    private func response(_ status: Int, _ body: String = "{}") -> @Sendable (URLRequest) async throws -> (Data, URLResponse) {
        { request in (Data(body.utf8), HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!) }
    }

    private func creds(expiresIn seconds: TimeInterval?) -> Data {
        let exp = seconds.map { #","expiresAt":\#(Int((Date().timeIntervalSince1970 + $0) * 1000))"# } ?? ""
        return Data(#"{"claudeAiOauth":{"accessToken":"tok"\#(exp)}}"#.utf8)
    }

    @Test func noKeychainItemIsNotSignedIn() async {
        let reader = ClaudeQuotaReader(readCredentials: { nil }, fetch: response(200))
        let outcome = await reader.read()
        #expect(outcome == .notSignedIn)
    }

    @Test func expiredTokenIsNeverSent() async {
        let data = creds(expiresIn: -10)
        let reader = ClaudeQuotaReader(readCredentials: { data }, fetch: { _ in
            Issue.record("an expired token must not be sent")
            throw URLError(.badURL)
        })
        let outcome = await reader.read()
        #expect(outcome == .waitingForClaudeCode)
    }

    @Test func rejectedTokenWaitsForClaudeCode() async {
        let data = creds(expiresIn: 3600)
        let outcome = await ClaudeQuotaReader(readCredentials: { data }, fetch: response(401)).read()
        #expect(outcome == .waitingForClaudeCode)
    }

    @Test func sendsBearerAndParses() async {
        let data = creds(expiresIn: 3600)
        let reader = ClaudeQuotaReader(readCredentials: { data }, fetch: { request in
            #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer tok")
            #expect(request.url == ClaudeQuotaReader.usageURL)
            let body = #"{"seven_day":{"utilization":10,"resets_at":null}}"#
            return (Data(body.utf8), HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!)
        })
        let outcome = await reader.read()
        #expect(outcome == .quota([QuotaWindow(source: .claude, label: "weekly", fraction: 0.1, resetsAt: nil)]))
    }

    @Test @MainActor func monitorKeepsLastGoodNumbersWhileWaiting() async {
        let defaults = UserDefaults(suiteName: "QuotaTests-\(UUID().uuidString)")!
        let good = creds(expiresIn: 3600)
        let ok = ClaudeQuotaReader(readCredentials: { good }, fetch: response(200, #"{"seven_day":{"utilization":20}}"#))
        let monitor = QuotaMonitor(claude: ok, codex: { nil }, defaults: defaults)
        await monitor.check()
        #expect(abs((monitor.snapshot.claude?.windows.first?.fraction ?? 0) - 0.2) < 1e-9)

        // Relaunch with an expired token: the stored numbers are still shown.
        let expired = creds(expiresIn: -10)
        let waiting = ClaudeQuotaReader(readCredentials: { expired }, fetch: response(500))
        let relaunched = QuotaMonitor(claude: waiting, codex: { nil }, defaults: defaults)
        await relaunched.check()
        #expect(relaunched.snapshot.claudeStatus == .waitingForClaudeCode)
        #expect(abs((relaunched.snapshot.claude?.windows.first?.fraction ?? 0) - 0.2) < 1e-9)
    }
}

struct SidebarTextTests {
    private let now = Date(timeIntervalSince1970: 1_800_000_000)

    private func gauge(_ fill: Double, mode: BaselineMode = .weekday4w) -> GaugeState {
        GaugeState(fill: fill, mode: mode, unit: .cost, today: 5, baseline: mode == .timeOfDay ? nil : 6,
                   baselineDays: [], day: now)
    }

    @Test func baselineShowsPercentOfUsual() {
        #expect(SidebarText.baseline(gauge(0.83)) == "83% of usual")
        #expect(SidebarText.baseline(gauge(0.5, mode: .timeOfDay)) == "No history yet")
        #expect(SidebarText.baseline(nil) == nil)
    }

    @Test func limitShowsUsageAndCountdown() {
        let w = QuotaWindow(source: .claude, label: "5-hour", fraction: 0.42,
                            resetsAt: now.addingTimeInterval(2 * 3600 + 10 * 60))
        #expect(SidebarText.limit(w, now: now) == "5-hour limit 42% · resets in 2h 10m")
        var noReset = w
        noReset.label = "weekly"
        noReset.resetsAt = nil
        #expect(SidebarText.limit(noReset, now: now) == "Weekly limit 42%")
        #expect(SidebarText.limit(nil, now: now) == nil)
    }

    @Test func fullestPicksTheSourcesHighestWindow() {
        let windows = [
            QuotaWindow(source: .claude, label: "5-hour", fraction: 0.2, resetsAt: nil),
            QuotaWindow(source: .claude, label: "weekly", fraction: 0.6, resetsAt: nil),
            QuotaWindow(source: .codex, label: "weekly", fraction: 0.9, resetsAt: nil),
        ]
        #expect(SidebarText.fullest(windows, for: .claude)?.label == "weekly")
        #expect(SidebarText.fullest(windows, for: .antigravity) == nil)
    }
}
