import Foundation
import Testing
@testable import AgentBar

/// The UniFFI bindings link and round-trip through the Rust core (temp databases only).
@Suite struct CoreBindingsTests {
    let dir: URL

    init() throws {
        dir = FileManager.default.temporaryDirectory.appending(path: "AgentBarCoreTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    }

    private func open(timeZone: String = TimeZone.current.identifier) throws -> AgentBarCore {
        try AgentBarCore.open(dbPath: dir.appending(path: "agentbar.sqlite").path, timeZone: timeZone, appVersion: "test")
    }

    @Test func openQueryAndSettings() throws {
        defer { try? FileManager.default.removeItem(at: dir) }
        let core = try open()
        let summary = try core.summary(filter: CoreFilter(since: nil, until: nil, source: nil))
        #expect(summary.allTime.events == 0)
        #expect(try core.sources().count == 3)

        var settings = try core.settings()
        #expect(settings.rolloverHour == 4)
        #expect(!settings.onboardingCompleted)
        settings.rolloverHour = 6
        try core.setSettings(settings: settings)
        #expect(try core.settings().rolloverHour == 6)

        // Nothing is ingested before onboarding.
        #expect(try !core.ingest().ran)
        #expect(throws: CoreError.self) { try core.setTimeZone(timeZone: "Not/AZone") }
    }

    @Test func unreachableArchiveMapsToCoreError() throws {
        defer { try? FileManager.default.removeItem(at: dir) }
        let core = try open(timeZone: "UTC")
        let missing = dir.appending(path: "missing/AgentBar").path
        do {
            _ = try core.archivePush(root: missing, wait: true)
            Issue.record("push to a missing folder succeeded")
        } catch CoreError.DestinationUnavailable {
        }
        #expect(try !core.archiveProbe(root: missing).available)
    }
}
