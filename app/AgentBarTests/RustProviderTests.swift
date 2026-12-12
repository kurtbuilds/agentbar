import Foundation
import Testing
@testable import AgentBar

/// `RustUsageProvider` on a relocated, temporary data directory (never the real database).
@Suite struct RustProviderTests {
    let dir: URL
    let provider: RustUsageProvider

    init() throws {
        dir = FileManager.default.temporaryDirectory.appending(path: "AgentBarProviderTests-\(UUID().uuidString)")
        provider = try RustUsageProvider(paths: .relocated(to: dir), timeZone: TimeZone(identifier: "Europe/Berlin")!)
    }

    private func cleanUp() { try? FileManager.default.removeItem(at: dir) }

    @Test func relocatedPathsStayInsideTheDirectory() {
        defer { cleanUp() }
        let paths = AppPaths.relocated(to: dir)
        #expect(paths.isRelocated)
        #expect(paths.database.path.hasPrefix(dir.path))
        #expect(FileManager.default.fileExists(atPath: paths.database.path))
    }

    @Test func emptyDatabaseQueriesAndOnboardingGate() async throws {
        defer { cleanUp() }
        let summary = try await provider.summary(UsageQuery())
        #expect(summary.allTime == .zero)
        #expect(try await provider.daily(UsageQuery()).isEmpty)
        #expect(try await provider.weekdayAverages(UsageQuery()).count == 7)
        let gauge = try await provider.gauge(unit: .tokens, source: nil)
        #expect(gauge.unit == .tokens && gauge.mode == .timeOfDay)
        #expect(try await provider.sources().map(\.source) == SourceID.allCases)
        // Nothing is ingested before onboarding.
        let report = try await provider.refresh()
        #expect(report.newEvents == 0 && report.filesScanned == 0)
    }

    @Test func settingsRoundTrip() async throws {
        defer { cleanUp() }
        var s = try await provider.settings()
        #expect(s.rolloverHour == 4 && !s.onboardingCompleted)
        s.rolloverHour = 2
        s.onboardingCompleted = true
        s.showUnpricedWarnings = false
        try await provider.updateSettings(s)
        let back = try await provider.settings()
        #expect(back.rolloverHour == 2 && back.onboardingCompleted && !back.showUnpricedWarnings)
    }

    @Test func syncStatusStartsEmpty() async throws {
        defer { cleanUp() }
        let status = try await provider.syncStatus()
        #expect(status.lastUpload == nil && status.lastDownload == nil && status.lastError == nil)
        #expect(status.pendingRollups == 0 && status.otherMacs.isEmpty)
        #expect(try await provider.pendingRollups().isEmpty)
        let me = try await provider.thisMachine()
        #expect(!me.machineId.isEmpty)
    }

    /// What `CloudSync` does with a downloaded record: other Macs' rollups join every query,
    /// and show up as a Mac in the status.
    @Test func downloadedRollupsJoinQueriesAndStatus() async throws {
        defer { cleanUp() }
        let hour = Int64(Date().timeIntervalSince1970 / 3600) * 3_600_000 - 2 * 3_600_000
        let rollup = CoreRollup(
            name: "other-\(hour)-0000000000000001", machineId: "other", hourMs: hour, source: .claude,
            model: "claude-sonnet-4-5", project: "/work/app",
            tokens: CoreTokens(input: 1_000, output: 200, reasoning: 0, cacheRead: 5_000, cacheWrite5m: 0, cacheWrite1h: 0),
            costUsd: 1.25, unpricedTokens: 0, events: 7)
        let mac = CoreMachineInfo(
            machineId: "other", name: "Mac Studio", hardwareModel: "Mac16,9", appVersion: "0.1.0", updatedMs: hour)
        #expect(try await provider.applyRemote(rollups: [rollup], machines: [mac], deleted: [], token: Data([9])) == 1)
        #expect(try await provider.changeToken() == Data([9]))

        let all = try await provider.summary(UsageQuery()).allTime
        #expect(all.events == 7)
        #expect(abs(all.costUSD - 1.25) < 1e-9)
        let status = try await provider.syncStatus()
        #expect(status.otherMacs.map(\.name) == ["Mac Studio"])
        #expect(status.otherMacs.first?.events == 7)

        // The record round-trips through CloudKit's representation unchanged.
        let record = CloudSync.record(rollup)
        #expect(CloudSync.rollup(from: record) == rollup)

        try await provider.clearRemote()
        #expect(try await provider.changeToken() == nil)
        #expect(try await provider.summary(UsageQuery()).allTime.events == 0)
        #expect(try await provider.syncStatus().otherMacs.isEmpty)
    }

    @Test func syncResultsAreRecorded() async throws {
        defer { cleanUp() }
        try await provider.recordSyncResult(upload: true, error: "Your iCloud storage is full.")
        #expect(try await provider.syncStatus().lastError == "Your iCloud storage is full.")
        try await provider.recordSyncResult(upload: true, error: nil)
        let status = try await provider.syncStatus()
        #expect(status.lastError == nil && status.lastUpload != nil)
    }

    @Test func coreDatesMapToLocalMidnight() {
        defer { cleanUp() }
        let d = CoreDate(year: 2026, month: 3, day: 29)
        let date = Date(d)
        #expect(RustUsageProvider.calendar.startOfDay(for: date) == date)
        #expect(CoreDate(date) == d)
    }
}

@MainActor
@Suite struct IngestSchedulerTests {
    @Test func fileChangesTriggerOneDebouncedIngest() async throws {
        let dir = FileManager.default.temporaryDirectory.appending(path: "AgentBarWatch-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        var ingests = 0
        let path = dir.resolvingSymlinksInPath().path
        let scheduler = IngestScheduler(roots: { [path] }, ingest: { ingests += 1 })
        await scheduler.updateRoots()
        try await Task.sleep(for: .milliseconds(300))
        for i in 0..<3 {
            try Data("line \(i)\n".utf8).write(to: dir.appending(path: "log-\(i).jsonl"))
            try await Task.sleep(for: .milliseconds(200))
        }
        #expect(ingests == 0, "debounced")
        for _ in 0..<40 where ingests == 0 { try await Task.sleep(for: .milliseconds(100)) }
        #expect(ingests == 1)
        scheduler.stop()
    }
}
