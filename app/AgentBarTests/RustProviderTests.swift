import Foundation
import SQLite3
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
        #expect(paths.iCloudDriveRoot.path.hasPrefix(dir.path))
        #expect(provider.archiveRoot(.iCloudDrive)?.path.hasPrefix(dir.path) == true)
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

    @Test func archiveStatusProbeAndBackup() async throws {
        defer { cleanUp() }
        let status = try await provider.archiveStatus()
        #expect(status.destination == .iCloudDrive)
        #expect(status.availability == .available)
        #expect(status.machines.isEmpty && status.lastPush == nil)
        let probe = try await provider.probeArchiveDestination(.iCloudDrive)
        #expect(probe.availability == .available && probe.existing == nil)
        let missing = try await provider.probeArchiveDestination(.folder(path: dir.appending(path: "nope/deeper").path))
        #expect(missing.availability == .unavailable(.folderMissing))
        await #expect(throws: ArchiveError.unsupportedDestination) {
            try await provider.setArchiveDestination(.webService)
        }
        try await provider.backUpNow()
        let after = try await provider.archiveStatus()
        #expect(after.lastPush != nil)
        // Nothing to back up yet: the backup succeeds but this Mac isn't listed (no history).
        #expect(after.machines.isEmpty && !after.hasExistingArchive)
        #expect(try await provider.probeArchiveDestination(.iCloudDrive).existing == nil)
        try await provider.setArchiveDestination(.thisMacOnly)
        #expect(try await provider.archiveStatus().availability == .notApplicable)
        await #expect(throws: ArchiveError.noArchive) { try await provider.backUpNow() }
    }

    @Test func destinationIsStoredAndSwitchingKeepsTheArchive() async throws {
        defer { cleanUp() }
        try await provider.backUpNow()
        let picked = dir.appending(path: "Picked")
        try FileManager.default.createDirectory(at: picked, withIntermediateDirectories: true)
        try await provider.setArchiveDestination(.folder(path: picked.path))
        #expect(try await provider.backUpInBackground() != nil)

        // Reopened, the provider uses the stored destination.
        let reopened = try RustUsageProvider(paths: .relocated(to: dir), timeZone: .current)
        let status = try await reopened.archiveStatus()
        #expect(status.destination == .folder(path: picked.path))
        #expect(status.location?.hasPrefix(picked.path) == true)
        #expect(status.lastPush != nil && status.machines.isEmpty)

        // A folder that can't be written: nothing changes.
        let file = dir.appending(path: "a-file")
        try Data().write(to: file)
        await #expect(throws: ArchiveError.self) {
            try await reopened.setArchiveDestination(.folder(path: file.path))
        }
        #expect(try await reopened.archiveStatus().destination == .folder(path: picked.path))

        try await reopened.setArchiveDestination(.thisMacOnly)
        #expect(try await reopened.backUpInBackground() == nil)
        let again = try RustUsageProvider(paths: .relocated(to: dir), timeZone: .current)
        #expect(try await again.archiveStatus().destination == .thisMacOnly)
    }

    /// Writes `machines/<id>/machine.json` and, for each month, a snapshot declaring `rows` rows.
    private func writeMachine(_ id: String, name: String, months: [String], rows: Int = 3) throws {
        let folder = try #require(provider.archiveRoot(.iCloudDrive)).appending(path: "machines/\(id)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let manifest = #"{"format": 1, "machine_id": "\#(id)", "name": "\#(name)", "first_push_ms": null, "last_push_ms": null}"#
        try Data(manifest.utf8).write(to: folder.appending(path: "machine.json"))
        for month in months {
            var db: OpaquePointer?
            #expect(sqlite3_open(folder.appending(path: "events-\(month).sqlite").path, &db) == SQLITE_OK)
            let sql = """
                CREATE TABLE snapshot_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                INSERT INTO snapshot_meta VALUES ('format', '1'), ('machine_id', '\(id)'),
                    ('month', '\(month)'), ('exported_ms', '0'), ('rows', '\(rows)');
                """
            #expect(sqlite3_exec(db, sql, nil, nil, nil) == SQLITE_OK)
            sqlite3_close(db)
        }
    }

    @Test func onlyMachinesWithHistoryAreListedOrOffered() async throws {
        defer { cleanUp() }
        // A Mac that has backed up history; one that only wrote machine.json (earlier versions did
        // that on every push); one whose only snapshot is empty.
        try writeMachine("aaaa", name: "Mac mini", months: ["2026-05", "2026-06"])
        try writeMachine("bbbb", name: "Restore-only Mac", months: [])
        try writeMachine("cccc", name: "Handed-off Mac", months: ["2026-04"], rows: 0)

        let probe = try await provider.probeArchiveDestination(.iCloudDrive)
        let existing = try #require(probe.existing)
        #expect(existing.machines.map(\.name) == ["Mac mini"])
        #expect(existing.events == 6)
        #expect(existing.summary.hasPrefix("1 Mac, since "))

        // Settings lists every Mac with a snapshot (it doesn't open them), never an empty folder.
        let status = try await provider.archiveStatus()
        #expect(status.machines.map(\.name) == ["Mac mini", "Handed-off Mac"])
        #expect(status.hasExistingArchive)
    }

    @Test func destinationKeysRoundTrip() {
        defer { cleanUp() }
        for d: ArchiveDestination in [.iCloudDrive, .thisMacOnly, .webService, .folder(path: "/Volumes/NAS/x")] {
            #expect(ArchiveDestination(key: d.key) == d)
        }
        #expect(ArchiveDestination(key: "folder:") == nil)
        #expect(ArchiveDestination(key: "bogus") == nil)
    }

    @Test func coreDatesMapToLocalMidnight() {
        defer { cleanUp() }
        let d = CoreDate(year: 2026, month: 3, day: 29)
        let date = Date(d)
        #expect(RustUsageProvider.calendar.startOfDay(for: date) == date)
        #expect(CoreDate(date) == d)
        #expect(CoreDate(month: "2026-11") == CoreDate(year: 2026, month: 11, day: 1))
        #expect(CoreDate(month: "garbage") == nil)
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
