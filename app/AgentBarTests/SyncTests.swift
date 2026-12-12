import Foundation
import Testing
@testable import AgentBar

private let now = Date(timeIntervalSince1970: 1_797_000_000)

private func status(
    lastUpload: Date? = now.addingTimeInterval(-3600), pending: Int = 0, error: String? = nil,
    lastScan: Date? = now.addingTimeInterval(-3600), scanGap: DateInterval? = nil
) -> SyncStatus {
    SyncStatus(
        lastUpload: lastUpload, lastDownload: lastUpload, lastError: error, pendingRollups: pending,
        lastScan: lastScan, scanGap: scanGap)
}

@Suite("Sync notice conditions")
struct SyncNoticeTests {
    private func active(_ s: SyncStatus?, enabled: Bool = true, account: ICloudAccount = .available) -> [SyncNotice] {
        SyncNotice.active(status: s, enabled: enabled, account: account, now: now)
    }

    @Test("Nothing loaded, or healthy sync, shows no notices")
    func healthy() {
        #expect(active(nil).isEmpty)
        #expect(active(status()).isEmpty)
    }

    @Test("An upload goes stale after 7 days, but only with changes waiting")
    func staleThreshold() {
        let old = now.addingTimeInterval(-SyncNotice.staleUploadAfter - 60)
        #expect(active(status(lastUpload: old, pending: 0)).isEmpty)
        #expect(active(status(lastUpload: old, pending: 3)) == [.uploadStale(lastUpload: old)])
        let recent = now.addingTimeInterval(-SyncNotice.staleUploadAfter + 60)
        #expect(active(status(lastUpload: recent, pending: 3)).isEmpty)
    }

    @Test("A signed-out account is reported instead of a stale upload")
    func accountUnavailable() {
        let old = now.addingTimeInterval(-30 * 86_400)
        #expect(active(status(lastUpload: old, pending: 3), account: .noAccount) == [.iCloudUnavailable(.noAccount)])
        #expect(active(status(), account: .restricted) == [.iCloudUnavailable(.restricted)])
        // Still checking: no warning yet.
        #expect(active(status(), account: .unknown).isEmpty)
    }

    @Test("Sync off warns, and never counts as a stale upload or a missing account")
    func syncOff() {
        let old = now.addingTimeInterval(-30 * 86_400)
        #expect(active(status(lastUpload: old, pending: 3), enabled: false, account: .noAccount) == [.syncOff])
    }

    @Test("A build without iCloud shows no sync notices, only the scan gap")
    func unsupported() {
        let gap = DateInterval(start: now.addingTimeInterval(-40 * 86_400), end: now.addingTimeInterval(-1000))
        #expect(active(status(), enabled: false, account: .unsupported).isEmpty)
        #expect(active(status(scanGap: gap), account: .unsupported) == [.scanGap(gap)])
    }

    @Test("A scan gap of 25+ days warns; shorter gaps don't")
    func scanGap() {
        let long = DateInterval(start: now.addingTimeInterval(-30 * 86_400), end: now.addingTimeInterval(-60))
        let short = DateInterval(start: now.addingTimeInterval(-10 * 86_400), end: now.addingTimeInterval(-60))
        #expect(active(status(scanGap: long)) == [.scanGap(long)])
        #expect(active(status(scanGap: short)).isEmpty)
    }

    @Test("A gap still in progress has the same id as the gap recorded when the scan ends")
    func scanGapInProgress() throws {
        let last = now.addingTimeInterval(-30 * 86_400)
        let inProgress = try #require(active(status(lastScan: last)).first)
        let recorded = SyncNotice.scanGap(DateInterval(start: last, end: now.addingTimeInterval(60)))
        #expect(inProgress.id == recorded.id)
    }

    @Test("Notice ids change with the condition, so a dismissal doesn't hide a new problem")
    func idsTrackCondition() {
        #expect(SyncNotice.iCloudUnavailable(.noAccount).id != SyncNotice.iCloudUnavailable(.restricted).id)
        let a = now.addingTimeInterval(-8 * 86_400)
        #expect(SyncNotice.uploadStale(lastUpload: a).id != SyncNotice.uploadStale(lastUpload: a.addingTimeInterval(60)).id)
    }

    @Test("Several conditions show together, most urgent first")
    func ordering() {
        let gap = DateInterval(start: now.addingTimeInterval(-40 * 86_400), end: now.addingTimeInterval(-60))
        let notices = active(status(scanGap: gap), account: .noAccount)
        #expect(notices == [.iCloudUnavailable(.noAccount), .scanGap(gap)])
    }
}

@MainActor
@Suite("AppModel iCloud sync")
struct AppModelSyncTests {
    @Test("Mock scenarios produce their notices")
    func scenarioNotices() async {
        func kinds(_ scenario: MockScenario) async -> [String] {
            let defaults = UserDefaults(suiteName: "AgentBarTests-\(UUID().uuidString)")!
            defaults.set(scenario.syncEnabled, forKey: AppModel.Keys.syncEnabled)
            let model = makeModel(
                ScriptedProvider(scenario: scenario), cloud: MockCloudSync(account: scenario.iCloudAccount),
                defaults: defaults)
            await model.reloadSync()
            return model.notices.map { String($0.id.prefix { $0 != ":" }) }
        }
        #expect(await kinds(.normal) == [])
        #expect(await kinds(.syncStale) == ["stale"])
        #expect(await kinds(.iCloudOff) == ["icloud"])
        #expect(await kinds(.syncOff) == ["sync-off"])
        #expect(await kinds(.scanGap) == ["scan-gap"])
    }

    @Test("Without iCloud the account is unsupported and there are no sync notices")
    func noCloud() async {
        let model = makeModel(ScriptedProvider(scenario: .syncStale))
        await model.reloadSync()
        #expect(model.iCloudAccount == .unsupported)
        #expect(model.notices.isEmpty)
        // Nothing to sync with: these do nothing.
        await model.syncNow()
        #expect(!model.hasUnsentChanges)
    }

    @Test("A dismissed notice stays hidden across launches while its condition lasts")
    func dismissalPersists() async throws {
        let defaults = UserDefaults(suiteName: "AgentBarTests-\(UUID().uuidString)")!
        let model = makeModel(ScriptedProvider(), cloud: MockCloudSync(account: .noAccount), defaults: defaults)
        await model.reloadSync()
        let notice = try #require(model.notices.first)
        model.dismiss(notice)
        #expect(model.notices.isEmpty)

        let relaunched = makeModel(ScriptedProvider(), cloud: MockCloudSync(account: .noAccount), defaults: defaults)
        await relaunched.reloadSync()
        #expect(relaunched.notices.isEmpty)
    }

    @Test("Turning sync off and on starts and stops syncing, and brings the notice back")
    func toggleSync() async throws {
        let cloud = MockCloudSync()
        let model = makeModel(ScriptedProvider(), cloud: cloud)
        await model.start(ingest: false)
        #expect(await cloud.started)
        #expect(model.syncEnabled)

        await model.setSyncEnabled(false)
        #expect(await !cloud.started)
        #expect(model.notices == [.syncOff])
        model.dismiss(.syncOff)
        #expect(model.notices.isEmpty)

        await model.setSyncEnabled(true)
        #expect(await cloud.started)
        #expect(model.dismissedNotices.isEmpty)  // pruned once sync was back on
        await model.setSyncEnabled(false)
        #expect(model.notices == [.syncOff])
    }

    @Test("The choice persists across launches")
    func choicePersists() async {
        let defaults = UserDefaults(suiteName: "AgentBarTests-\(UUID().uuidString)")!
        let model = makeModel(ScriptedProvider(), cloud: MockCloudSync(), defaults: defaults)
        await model.setSyncEnabled(false)
        let cloud = MockCloudSync()
        let relaunched = makeModel(ScriptedProvider(), cloud: cloud, defaults: defaults)
        await relaunched.start(ingest: false)
        #expect(!relaunched.syncEnabled)
        #expect(await !cloud.started)
    }

    @Test("An ingest that adds rows queues an upload; one that adds none doesn't")
    func ingestQueuesUploads() async throws {
        let cloud = MockCloudSync()
        let provider = ScriptedProvider(scenario: .firstrun)
        let model = makeModel(provider, cloud: cloud)
        await model.start(ingest: false)
        #expect(await !cloud.started, "nothing syncs before onboarding")
        #expect(await model.completeOnboarding(enabled: [.claude: true, .codex: true], sync: true))
        #expect(await cloud.started)
        #expect(await cloud.localChanges == 1)
        await model.refresh()
        #expect(await cloud.localChanges == 1)
    }

    @Test("Onboarding without sync never starts it")
    func onboardingWithoutSync() async {
        let cloud = MockCloudSync()
        let model = makeModel(ScriptedProvider(scenario: .firstrun), cloud: cloud)
        await model.start(ingest: false)
        #expect(await model.completeOnboarding(enabled: [.claude: true], sync: false))
        #expect(await !cloud.started)
        #expect(!model.syncEnabled)
        #expect(model.notices == [.syncOff])
    }

    @Test("Sync Now goes to iCloud")
    func syncNow() async {
        let cloud = MockCloudSync()
        let model = makeModel(ScriptedProvider(), cloud: cloud)
        await model.start(ingest: false)
        await model.syncNow()
        #expect(await cloud.syncs == 1)
        #expect(!model.isSyncing)
    }

    @Test("A long scan gap is still reported after the launch ingest ends it")
    func scanGapSurvivesIngest() async throws {
        let model = makeModel(ScriptedProvider(scenario: .scanGap), cloud: MockCloudSync())
        await model.reloadSync()
        let before = try #require(model.notices.first)
        await model.refresh()
        #expect(model.sync?.scanGap != nil)
        #expect(model.notices.map(\.id) == [before.id])
    }
}

@Suite("Onboarding flow")
struct OnboardingFlowTests {
    private func sources() -> [SourceStatus] {
        SourceID.allCases.map {
            SourceStatus(
                source: $0, displayName: $0.defaultName, paths: [], fileCount: 0, firstEvent: nil, lastEvent: nil,
                detected: $0 != .antigravity, enabled: false, isNew: false, storedEvents: 0)
        }
    }

    @Test("Sources come first; undetected sources are always off")
    func sourcesStep() {
        var flow = OnboardingFlow(account: .available)
        #expect(flow.step == .sources)
        #expect(flow.canContinue == false)  // still scanning
        flow.advance()
        #expect(flow.step == .sources)

        flow.sourcesLoaded(sources())
        flow.choices[.antigravity] = true
        #expect(flow.enabledSources == [.claude: true, .codex: true, .antigravity: false])
        flow.advance()
        #expect(flow.step == .sync)
        #expect(flow.canContinue)
        flow.back()
        #expect(flow.step == .sources)
    }

    @Test("Sync is on by default unless the account clearly can't be used")
    func syncDefault() {
        #expect(OnboardingFlow(account: .available).sync)
        #expect(OnboardingFlow(account: .unknown).sync)
        #expect(OnboardingFlow(account: .temporarilyUnavailable).sync)
        #expect(!OnboardingFlow(account: .noAccount).sync)
        #expect(!OnboardingFlow(account: .restricted).sync)
        #expect(!OnboardingFlow(account: .unsupported).sync)
    }
}
