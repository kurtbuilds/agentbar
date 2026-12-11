import Foundation
import Testing
import os
@testable import AgentBar

/// Moving the archive away from iCloud Drive while other Macs' files are still `.icloud`
/// placeholders ("Optimize Mac Storage"). No real iCloud: placeholders are stand-in files in a
/// relocated data directory, and downloads go through an injected `ICloudDownloads`.
@Suite struct ICloudPlaceholderProviderTests {
    let dir: URL
    let paths: AppPaths
    let otherMac: URL
    let snapshot = "events-2026-01.sqlite"

    init() throws {
        dir = FileManager.default.temporaryDirectory.appending(path: "AgentBarPlaceholderTests-\(UUID().uuidString)")
        paths = .relocated(to: dir)
        otherMac = paths.iCloudDriveRoot.appending(path: "AgentBar/machines/other-mac", directoryHint: .isDirectory)
    }

    private func cleanUp() { try? FileManager.default.removeItem(at: dir) }

    private var placeholder: URL { otherMac.appending(path: ".\(snapshot).icloud") }
    private var real: URL { otherMac.appending(path: snapshot) }

    /// Another Mac's snapshot in the (stand-in) iCloud archive, evicted to a placeholder.
    private func evict() throws {
        try FileManager.default.createDirectory(at: otherMac, withIntermediateDirectories: true)
        try Data("plist".utf8).write(to: placeholder)
    }

    /// What iCloud does when the download finishes.
    @Sendable private func materialize() {
        try? Data("snapshot".utf8).write(to: real)
        try? FileManager.default.removeItem(at: placeholder)
    }

    /// A provider on iCloud Drive (chosen, so a move copies from it) with one evicted file.
    private func provider(_ downloads: ICloudDownloads) async throws -> RustUsageProvider {
        let provider = try RustUsageProvider(paths: paths, timeZone: .current, downloads: downloads)
        try await provider.setArchiveDestination(.iCloudDrive)
        try evict()
        return provider
    }

    private func picked() throws -> URL {
        let picked = dir.appending(path: "Picked")
        try FileManager.default.createDirectory(at: picked, withIntermediateDirectories: true)
        return picked
    }

    @Test func placeholdersThatDownloadDuringTheWaitAreCopied() async throws {
        defer { cleanUp() }
        let requested = OSAllocatedUnfairLock(initialState: [String]())
        let downloads = ICloudDownloads(request: { [self] list in
            requested.withLock { $0 += list }
            materialize()
            return true
        }, timeout: .seconds(10), pollInterval: .milliseconds(20))
        let provider = try await provider(downloads)
        #expect(try await provider.archiveStatus().filesNotDownloaded == 1)

        let picked = try picked()
        let progress = OSAllocatedUnfairLock(initialState: [Int]())
        let report = try await provider.setArchiveDestination(.folder(path: picked.path)) { n in
            progress.withLock { $0.append(n) }
        }
        #expect(report.awaitingDownload == 0)
        #expect(requested.withLock { $0 } == [real.path])
        #expect(progress.withLock { $0 }.first == 1)
        #expect(progress.withLock { $0 }.last == 0)
        let copied = picked.appending(path: "AgentBar/machines/other-mac/\(snapshot)")
        #expect(FileManager.default.fileExists(atPath: copied.path))
        #expect(try await provider.archiveStatus().filesAwaitingCopy == 0)
    }

    @Test func placeholdersStillMissingAreRememberedAndCopiedByALaterPull() async throws {
        defer { cleanUp() }
        let downloads = ICloudDownloads(request: { _ in true }, timeout: .milliseconds(150), pollInterval: .milliseconds(30))
        let provider = try await provider(downloads)
        let picked = try picked()

        let report = try await provider.setArchiveDestination(.folder(path: picked.path))
        #expect(report.awaitingDownload == 1)
        let status = try await provider.archiveStatus()
        #expect(status.destination == .folder(path: picked.path))
        #expect(status.filesAwaitingCopy == 1)
        // Never removed from the old destination.
        #expect(FileManager.default.fileExists(atPath: placeholder.path))
        try await provider.pullArchive()
        #expect(try await provider.archiveStatus().filesAwaitingCopy == 1)

        // iCloud finishes later: the next pull copies it.
        materialize()
        try await provider.pullArchive()
        #expect(try await provider.archiveStatus().filesAwaitingCopy == 0)
        let copied = picked.appending(path: "AgentBar/machines/other-mac/\(snapshot)")
        #expect(FileManager.default.fileExists(atPath: copied.path))
        #expect(FileManager.default.fileExists(atPath: real.path))
    }

    @Test func noWaitWhenTheFilesCantBeDownloaded() async throws {
        defer { cleanUp() }
        // A relocated run's system downloader: the stand-in folder isn't in iCloud.
        let provider = try await provider(.system(paths))
        let start = ContinuousClock.now
        let report = try await provider.setArchiveDestination(.folder(path: try picked().path))
        #expect(ContinuousClock.now - start < .seconds(5))
        #expect(report.awaitingDownload == 1)
    }
}

@MainActor
@Suite("AppModel: iCloud placeholders when moving the archive")
struct ICloudPlaceholderModelTests {
    @Test("Files still downloading are reported after the move and cleared once copied")
    func awaitingCopyIsSurfaced() async throws {
        let folder = FileManager.default.temporaryDirectory.appending(path: "AgentBarTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let provider = ScriptedProvider()
        await provider.base.setICloudPlaceholders(3)
        let model = makeModel(provider)
        await model.reloadArchive()
        #expect(model.archive?.filesNotDownloaded == 3)

        #expect(await model.setArchiveDestination(.folder(path: folder.path)))
        #expect(model.archive?.destination == .folder(path: folder.path))
        #expect(model.archive?.filesAwaitingCopy == 3)
        #expect(model.archiveDownloadsRemaining == nil)
        #expect(model.archiveActivity == nil)

        // Still downloading: a pull doesn't clear it.
        await model.syncArchive()
        #expect(model.archive?.filesAwaitingCopy == 3)
        await provider.base.finishICloudDownloads()
        await model.syncArchive()
        #expect(model.archive?.filesAwaitingCopy == 0)
    }

    @Test("Moving back to iCloud Drive ends the wait: the files are there")
    func movingBackClearsIt() async throws {
        let folder = FileManager.default.temporaryDirectory.appending(path: "AgentBarTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let provider = ScriptedProvider()
        await provider.base.setICloudPlaceholders(2)
        let model = makeModel(provider)
        await model.reloadArchive()
        #expect(await model.setArchiveDestination(.folder(path: folder.path)))
        #expect(model.archive?.filesAwaitingCopy == 2)
        #expect(await model.setArchiveDestination(.iCloudDrive))
        #expect(model.archive?.filesAwaitingCopy == 0)
    }

    @Test("The message counts files from other Macs")
    func message() {
        #expect(ArchiveStatus.stillDownloadingText(1) == "1 file from another Mac is still downloading from iCloud.")
        #expect(ArchiveStatus.stillDownloadingText(4) == "4 files from other Macs are still downloading from iCloud.")
    }
}
