import Foundation
import Testing
@testable import AgentBar

/// Automatic archive pushes and pulls (SPEC §4.1).
@MainActor
@Suite struct ArchiveSyncTests {
    @Test func pushesAfterIngestsThatChangeRowsAtMostEvery15Minutes() async throws {
        let provider = ScriptedProvider(scenario: .firstrun)
        let model = makeModel(provider)
        await model.start(ingest: false)
        #expect(await model.completeOnboarding(enabled: [.claude: true, .codex: true], destination: .iCloudDrive))
        // The first ingest added rows: pushed right after it.
        var calls = await provider.archiveCalls.filter { $0 != "prices" }
        #expect(calls.suffix(2) == ["refresh", "push"])
        #expect(!model.backUpPending)

        // Nothing new: no push.
        await model.refresh()
        calls = await provider.archiveCalls
        #expect(calls.last == "refresh")

        // New rows within 15 minutes: pending, pushed once the interval passed or at quit.
        try await provider.deleteSourceData(.codex)
        await model.refresh()
        #expect(await provider.archiveCalls.last == "refresh")
        #expect(model.backUpPending)
        await model.backUpIfDue(now: Date().addingTimeInterval(AppModel.autoBackUpInterval + 1))
        #expect(await provider.archiveCalls.last == "push")
        #expect(!model.backUpPending)
        await model.backUpBeforeQuit()
        #expect(await provider.archiveCalls.last == "push")
        #expect(await provider.archiveCalls.filter { $0 == "push" }.count == 2)
    }

    @Test func pushAtQuitIgnoresTheInterval() async throws {
        let provider = ScriptedProvider(scenario: .firstrun)
        let model = makeModel(provider)
        await model.start(ingest: false)
        await model.completeOnboarding(enabled: [.claude: true, .codex: true], destination: .iCloudDrive)
        try await provider.deleteSourceData(.claude)
        await model.refresh()
        #expect(model.backUpPending)
        await model.backUpBeforeQuit()
        #expect(await provider.archiveCalls.last == "push")
        #expect(!model.backUpPending)
    }

    @Test func pullsOnlyWithAnArchiveAndAfterOnboarding() async {
        let provider = ScriptedProvider(scenario: .normal)
        let model = makeModel(provider)
        await model.start(ingest: false)
        await model.syncArchive()
        #expect(await provider.archiveCalls == ["pull"])
        #expect(model.archive?.lastPull != nil)

        let local = ScriptedProvider(scenario: .localOnly)
        let localModel = makeModel(local)
        await localModel.start(ingest: false)
        await localModel.syncArchive()
        #expect(await local.archiveCalls.isEmpty)

        let fresh = ScriptedProvider(scenario: .firstrun)
        let freshModel = makeModel(fresh)
        await freshModel.start(ingest: false)
        #expect(freshModel.showOnboarding)
        await freshModel.syncArchive()
        #expect(await fresh.archiveCalls.isEmpty)
    }
}
