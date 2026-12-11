import Foundation
import Testing
@testable import AgentBar

private let day: TimeInterval = 86_400

private func status(
    _ destination: ArchiveDestination = .iCloudDrive,
    availability: ArchiveAvailability = .available,
    lastPush: Date? = Date().addingTimeInterval(-3600),
    lastScan: Date? = Date().addingTimeInterval(-3600),
    scanGap: DateInterval? = nil
) -> ArchiveStatus {
    ArchiveStatus(
        destination: destination, location: nil, availability: availability, lastPush: lastPush, lastPull: nil,
        lastError: nil, machines: [], hasExistingArchive: false, lastScan: lastScan, scanGap: scanGap)
}

@Suite("Archive notice conditions")
struct ArchiveNoticeTests {
    let now = Date()

    @Test("Nothing loaded, or a healthy archive, shows no notices")
    func healthy() {
        #expect(ArchiveNotice.active(status: nil, iCloudAvailable: true, now: now).isEmpty)
        #expect(ArchiveNotice.active(status: status(), iCloudAvailable: true, now: now).isEmpty)
    }

    @Test("A backup goes stale after 7 days")
    func staleThreshold() {
        let fresh = status(lastPush: now.addingTimeInterval(-7 * day + 60))
        #expect(ArchiveNotice.active(status: fresh, iCloudAvailable: true, now: now).isEmpty)
        let last = now.addingTimeInterval(-7 * day - 60)
        #expect(ArchiveNotice.active(status: status(lastPush: last), iCloudAvailable: true, now: now)
            == [.backupStale(lastPush: last)])
    }

    @Test("iCloud Drive off makes the destination unavailable, even if the core says otherwise")
    func iCloudOff() {
        let s = status(lastPush: now.addingTimeInterval(-20 * day))
        let notices = ArchiveNotice.active(status: s, iCloudAvailable: false, now: now)
        // The unavailable notice explains the stale backup; no second banner.
        #expect(notices == [.destinationUnavailable(.iCloudDrive, .iCloudDriveOff)])
        // iCloud being off doesn't matter for a folder destination.
        let folder = status(.folder(path: "/Volumes/Backup"))
        #expect(ArchiveNotice.active(status: folder, iCloudAvailable: false, now: now).isEmpty)
    }

    @Test("A missing or read-only folder is reported with its reason")
    func folderUnavailable() {
        let missing = status(.folder(path: "/Volumes/Backup"), availability: .unavailable(.folderMissing))
        #expect(ArchiveNotice.active(status: missing, iCloudAvailable: true, now: now)
            == [.destinationUnavailable(.folder(path: "/Volumes/Backup"), .folderMissing)])
        let readOnly = status(.folder(path: "/Volumes/Backup"), availability: .unavailable(.readOnly))
        #expect(ArchiveNotice.active(status: readOnly, iCloudAvailable: true, now: now)
            == [.destinationUnavailable(.folder(path: "/Volumes/Backup"), .readOnly)])
    }

    @Test("Only on this Mac warns, and never counts as a stale backup")
    func localOnly() {
        let s = status(.thisMacOnly, availability: .notApplicable, lastPush: nil)
        #expect(ArchiveNotice.active(status: s, iCloudAvailable: false, now: now) == [.localOnly])
    }

    @Test("A scan gap of 25+ days warns; shorter gaps don't")
    func scanGap() {
        let short = DateInterval(start: now.addingTimeInterval(-30 * day), duration: 24 * day)
        #expect(ArchiveNotice.active(status: status(scanGap: short), iCloudAvailable: true, now: now).isEmpty)
        let long = DateInterval(start: now.addingTimeInterval(-30 * day), duration: 26 * day)
        #expect(ArchiveNotice.active(status: status(scanGap: long), iCloudAvailable: true, now: now) == [.scanGap(long)])
    }

    @Test("A gap still in progress has the same id as the gap recorded when the scan ends")
    func scanGapInProgress() throws {
        let lastScan = now.addingTimeInterval(-30 * day)
        let before = ArchiveNotice.active(status: status(lastScan: lastScan), iCloudAvailable: true, now: now)
        let pending = try #require(before.first)
        guard case .scanGap = pending else { Issue.record("expected a scan gap, got \(pending)"); return }

        let recorded = status(lastScan: now, scanGap: DateInterval(start: lastScan, end: now.addingTimeInterval(60)))
        let after = ArchiveNotice.active(status: recorded, iCloudAvailable: true, now: now.addingTimeInterval(60))
        #expect(after.map(\.id) == [pending.id])
    }

    @Test("Notice ids change with the condition, so a dismissal doesn't hide a new problem")
    func idsTrackCondition() {
        let a = ArchiveNotice.backupStale(lastPush: now.addingTimeInterval(-8 * day))
        let b = ArchiveNotice.backupStale(lastPush: now.addingTimeInterval(-9 * day))
        #expect(a.id != b.id)
        #expect(ArchiveNotice.destinationUnavailable(.iCloudDrive, .iCloudDriveOff).id
            != ArchiveNotice.destinationUnavailable(.folder(path: "/x"), .folderMissing).id)
        #expect(ArchiveNotice.destinationUnavailable(.folder(path: "/x"), .folderMissing).id
            != ArchiveNotice.destinationUnavailable(.folder(path: "/x"), .readOnly).id)
    }

    @Test("Several conditions show together, most urgent first")
    func ordering() {
        let s = status(
            .folder(path: "/x"), availability: .unavailable(.folderMissing),
            lastScan: now.addingTimeInterval(-40 * day))
        let kinds = ArchiveNotice.active(status: s, iCloudAvailable: true, now: now).map(\.id)
        #expect(kinds.count == 2)
        #expect(kinds.first?.hasPrefix("unavailable:") == true)
        #expect(kinds.last?.hasPrefix("scan-gap:") == true)
    }
}

@MainActor
@Suite("AppModel archive destination and notices")
struct AppModelArchiveTests {
    @Test("Mock scenarios produce their notices")
    func scenarioNotices() async {
        func kinds(_ scenario: MockScenario, iCloud: Bool = true) async -> [String] {
            let model = makeModel(ScriptedProvider(scenario: scenario, iCloud: .fixed(iCloud)), iCloud: .fixed(iCloud))
            await model.reloadArchive()
            return model.notices.map { String($0.id.prefix { $0 != ":" }) }
        }
        #expect(await kinds(.normal) == [])
        #expect(await kinds(.archiveStale) == ["stale"])
        #expect(await kinds(.archiveUnavailable, iCloud: false) == ["unavailable"])
        #expect(await kinds(.localOnly) == ["local-only"])
        #expect(await kinds(.archiveGap) == ["scan-gap"])
    }

    @Test("A dismissed notice stays hidden across launches while its condition lasts")
    func dismissalPersists() async throws {
        let defaults = UserDefaults(suiteName: "AgentBarTests-\(UUID().uuidString)")!
        let model = makeModel(ScriptedProvider(scenario: .localOnly), defaults: defaults)
        await model.reloadArchive()
        let notice = try #require(model.notices.first)
        model.dismiss(notice)
        #expect(model.notices.isEmpty)

        let relaunched = makeModel(ScriptedProvider(scenario: .localOnly), defaults: defaults)
        await relaunched.reloadArchive()
        #expect(relaunched.notices.isEmpty)
    }

    @Test("A dismissed notice comes back once its condition ends and recurs")
    func dismissalResetsWhenConditionChanges() async throws {
        let model = makeModel(ScriptedProvider(scenario: .localOnly))
        await model.reloadArchive()
        model.dismiss(try #require(model.notices.first))
        #expect(model.notices.isEmpty)

        #expect(await model.setArchiveDestination(.iCloudDrive))
        #expect(model.archive?.destination == .iCloudDrive)
        #expect(model.dismissedNotices.isEmpty)  // pruned

        #expect(await model.setArchiveDestination(.thisMacOnly))
        #expect(model.notices == [.localOnly])
    }

    @Test("Back Up Now clears a stale backup and its error")
    func backUpClearsStale() async throws {
        let provider = ScriptedProvider(scenario: .archiveStale)
        let model = makeModel(provider)
        await model.reloadArchive()
        #expect(model.archive?.lastError != nil)
        let before = try #require(model.archive?.lastPush)

        await model.backUpNow()
        let after = try #require(model.archive?.lastPush)
        #expect(after > before)
        #expect(model.archive?.lastError == nil)
        #expect(model.archiveActionError == nil)
        #expect(model.archiveActivity == nil)
        #expect(model.notices.isEmpty)
        #expect(await provider.archiveCalls == ["push"])
    }

    @Test("Backing up to an unreachable destination fails and records the error")
    func backUpUnavailable() async throws {
        let model = makeModel(ScriptedProvider(scenario: .archiveUnavailable, iCloud: .fixed(false)), iCloud: .fixed(false))
        await model.reloadArchive()
        let lastPush = model.archive?.lastPush
        await model.backUpNow()
        #expect(model.archiveActionError != nil)
        #expect(model.archive?.lastPush == lastPush)
        #expect(model.archive?.lastError != nil)
        #expect(model.notices.map(\.id) == [ArchiveNotice.destinationUnavailable(.iCloudDrive, .iCloudDriveOff).id])
    }

    @Test("The web service can't be chosen yet; the destination stays put")
    func webServiceRejected() async {
        let model = makeModel(ScriptedProvider())
        await model.reloadArchive()
        #expect(await model.setArchiveDestination(.webService) == false)
        #expect(model.archiveActionError != nil)
        #expect(model.archive?.destination == .iCloudDrive)
    }

    @Test("Switching to a folder carries the existing archive over and backs up there")
    func switchToFolderCopies() async throws {
        let folder = FileManager.default.temporaryDirectory.appending(path: "AgentBarTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }

        let model = makeModel(ScriptedProvider())
        await model.reloadArchive()
        let machines = try #require(model.archive?.machines.map(\.id))
        #expect(machines.count == 2)

        #expect(await model.setArchiveDestination(.folder(path: folder.path)))
        let status = try #require(model.archive)
        #expect(status.destination == .folder(path: folder.path))
        #expect(status.availability == .available)
        #expect(Set(status.machines.map(\.id)) == Set(machines))
        #expect(try #require(status.lastPush).timeIntervalSinceNow > -60)
        #expect(model.notices.isEmpty)
    }

    @Test("Switching to a missing folder fails and keeps the old destination")
    func switchToMissingFolder() async {
        let model = makeModel(ScriptedProvider())
        await model.reloadArchive()
        let missing = "/Volumes/AgentBarTests-\(UUID().uuidString)"
        #expect(await model.setArchiveDestination(.folder(path: missing)) == false)
        #expect(model.archive?.destination == .iCloudDrive)
        #expect(model.archiveActionError != nil)
    }

    @Test("A long scan gap is still reported after the launch ingest ends it")
    func scanGapSurvivesIngest() async throws {
        let model = makeModel(ScriptedProvider(scenario: .archiveGap))
        await model.reloadArchive()
        let before = try #require(model.notices.first)
        await model.refresh()
        #expect(model.archive?.scanGap != nil)
        #expect(model.notices.map(\.id) == [before.id])
    }

    @Test("Onboarding restores the archive before the first scan of local logs")
    func onboardingRestoresFirst() async throws {
        let provider = ScriptedProvider(scenario: .archiveRestore)
        let model = makeModel(provider)
        model.dashboard.isActive = true
        await model.start(ingest: false)
        #expect(model.showOnboarding)

        let probe = try #require(await model.probeDestination(.iCloudDrive))
        let existing = try #require(probe.existing)
        #expect(existing.machines.count == 2)
        #expect(existing.events > 0)

        let ok = await model.completeOnboarding(
            enabled: [.claude: true, .codex: true, .antigravity: false], destination: .iCloudDrive, restore: true)
        #expect(ok)
        #expect(model.showOnboarding == false)
        let calls = await provider.archiveCalls
        #expect(calls.firstIndex(of: "pull")! < calls.firstIndex(of: "refresh")!)
        await model.dashboard.waitUntilLoaded()
        #expect(model.dashboard.snapshot?.summary.allTime.isZero == false)
        #expect(model.archive?.lastPull != nil)
    }

    @Test("Onboarding with Only on this Mac sets it and shows the warning")
    func onboardingLocalOnly() async throws {
        let provider = ScriptedProvider(scenario: .firstrun)
        let model = makeModel(provider)
        await model.start(ingest: false)
        #expect(await model.completeOnboarding(enabled: [.claude: true], destination: .thisMacOnly))
        #expect(model.archive?.destination == .thisMacOnly)
        #expect(model.notices == [.localOnly])
        #expect(await provider.archiveCalls.contains("pull") == false)
    }

    @Test("Onboarding to an iCloud Drive that's off fails and stays open")
    func onboardingUnavailableDestination() async {
        let provider = ScriptedProvider(scenario: .firstrun, iCloud: .fixed(false))
        let model = makeModel(provider, iCloud: .fixed(false))
        await model.start(ingest: false)
        // Moving away from the default first, so the switch back actually happens.
        #expect(await model.setArchiveDestination(.thisMacOnly))
        #expect(await model.completeOnboarding(enabled: [.claude: true], destination: .iCloudDrive) == false)
        #expect(model.showOnboarding)
        #expect(model.settings.onboardingCompleted == false)
        #expect(await provider.refreshCount == 0)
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
        var flow = OnboardingFlow(iCloudAvailable: true)
        #expect(flow.step == .sources)
        #expect(flow.canContinue == false)  // still scanning
        flow.advance()
        #expect(flow.step == .sources)

        flow.sourcesLoaded(sources())
        flow.choices[.antigravity] = true
        #expect(flow.enabledSources == [.claude: true, .codex: true, .antigravity: false])
        flow.advance()
        #expect(flow.step == .destination)
        flow.back()
        #expect(flow.step == .sources)
    }

    @Test("iCloud Drive is preselected when it's on, and needs a probe before Continue")
    func iCloudPreselected() {
        var flow = OnboardingFlow(iCloudAvailable: true)
        flow.sourcesLoaded(sources())
        flow.advance()
        #expect(flow.destination == .iCloudDrive)
        #expect(flow.needsProbe)
        #expect(flow.canContinue == false)
        flow.received(ArchiveProbe(destination: .iCloudDrive, availability: .available))
        #expect(flow.canContinue)
        #expect(flow.restoreOffer == nil)
        #expect(flow.willRestore == false)
    }

    @Test("Onboarding offers iCloud Drive, a folder and this Mac only; not the web service yet")
    func offeredOptions() {
        #expect(DestinationOption.allCases == [.iCloudDrive, .folder, .thisMacOnly])
        #expect(DestinationOption(.webService) == nil)
    }

    @Test("With iCloud Drive off nothing is preselected and iCloud can't be picked")
    func iCloudOff() {
        var flow = OnboardingFlow(iCloudAvailable: false)
        flow.sourcesLoaded(sources())
        flow.advance()
        #expect(flow.destination == nil)
        #expect(flow.canContinue == false)
        flow.select(.iCloudDrive)
        #expect(flow.destination == nil)
        flow.select(.thisMacOnly)
        #expect(flow.destination == .thisMacOnly)
        #expect(flow.needsProbe == false)
        #expect(flow.canContinue)
    }

    @Test("A folder needs a path; the last one is remembered")
    func folderSelection() {
        var flow = OnboardingFlow(iCloudAvailable: true)
        flow.select(.folder)  // open panel cancelled, nothing picked before
        #expect(flow.destination == .iCloudDrive)
        flow.select(.folder, folder: "/Volumes/Backup")
        #expect(flow.destination == .folder(path: "/Volumes/Backup"))
        flow.select(.iCloudDrive)
        flow.select(.folder)  // cancelled again: reuse the previous pick
        #expect(flow.destination == .folder(path: "/Volumes/Backup"))
        #expect(flow.selectedOption == .folder)
    }

    @Test("A probe for an earlier selection is ignored")
    func staleProbeIgnored() {
        var flow = OnboardingFlow(iCloudAvailable: true)
        flow.select(.folder, folder: "/Volumes/Backup")
        flow.received(ArchiveProbe(destination: .iCloudDrive, availability: .available))
        #expect(flow.probe == nil)
        #expect(flow.needsProbe)
    }

    @Test("An existing archive is offered for restore, on by default; changing destination resets it")
    func restoreOffer() {
        var flow = OnboardingFlow(iCloudAvailable: true)
        let existing = ExistingArchive(
            machines: [ArchiveMachine(id: "m1", name: "Mac mini", isThisMac: false)], firstDay: Date(), events: 1_200)
        flow.received(ArchiveProbe(destination: .iCloudDrive, availability: .available, existing: existing))
        #expect(flow.restoreOffer == existing)
        #expect(flow.willRestore)
        flow.restore = false
        #expect(flow.willRestore == false)

        flow.select(.thisMacOnly)
        #expect(flow.restoreOffer == nil)
        #expect(flow.restore)
        #expect(flow.willRestore == false)
    }

    @Test("An unreachable destination blocks Continue and offers no restore")
    func unreachable() {
        var flow = OnboardingFlow(iCloudAvailable: true)
        flow.sourcesLoaded(sources())
        flow.advance()
        flow.select(.folder, folder: "/Volumes/Gone")
        let existing = ExistingArchive(machines: [], firstDay: nil, events: 0)
        flow.received(ArchiveProbe(
            destination: .folder(path: "/Volumes/Gone"), availability: .unavailable(.folderMissing), existing: existing))
        #expect(flow.unavailableReason == .folderMissing)
        #expect(flow.restoreOffer == nil)
        #expect(flow.canContinue == false)
    }
}
