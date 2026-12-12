import CloudKit
import Foundation
import os
import Security

/// The core's sync bookkeeping, as `CloudSync` needs it. `RustUsageProvider`
/// conforms; record values are the FFI types themselves.
protocol SyncStore: Sendable {
    /// This Mac's machine record values (id, name, model, app version).
    @concurrent func thisMachine() async throws -> CoreMachineInfo
    /// Records of this Mac to save or delete. Repeats until each is acknowledged.
    @concurrent func pendingRollups() async throws -> [CorePendingRollup]
    /// Current values of these records of this Mac (empty groups left out).
    @concurrent func localRollups(_ names: [String]) async throws -> [CoreLocalRollup]
    @concurrent func rollupSent(_ name: String, seq: Int64) async throws
    @concurrent func rollupDeleted(_ name: String, seq: Int64) async throws
    /// Where the last download ended (`nil`: download everything).
    @concurrent func changeToken() async throws -> Data?
    /// Stores one downloaded page and the token it ends at, atomically. Returns the rollups
    /// stored or removed.
    @concurrent func applyRemote(
        rollups: [CoreRollup], machines: [CoreMachineInfo], deleted: [String], token: Data?
    ) async throws -> Int
    /// Forgets everything downloaded, including the change token.
    @concurrent func clearRemote() async throws
    /// Marks all of this Mac's history for upload again.
    @concurrent func resetSync() async throws
    @concurrent func recordSyncResult(upload: Bool, error: String?) async throws
}

/// What `AppModel` needs from iCloud sync; a seam so the model can be tested without CloudKit.
protocol CloudSyncing: Sendable {
    /// Starts syncing (idempotent) and runs a first sync.
    func start() async
    /// Stops syncing. With `forget`, also drops what was downloaded and marks this Mac's history
    /// for upload again, so turning sync back on starts clean.
    func stop(forget: Bool) async
    /// This Mac's rows changed (after an ingest): upload soon.
    func localDataChanged() async
    /// Download and upload now (launch, "Sync Now", hourly, wake, push). Throws the CloudKit
    /// error, if any.
    func syncNow() async throws
    /// Syncs, giving up after `timeout` (at quit).
    func sendPending(timeout: Duration) async
    func accountStatus() async -> ICloudAccount
}

/// iCloud sync with plain CloudKit calls.
///
/// Every Mac writes one `HourlyUsage` record per (UTC hour, source, model, project) of its own
/// usage and one `Mac` record describing itself, in the `AgentBar` zone of the user's private
/// database. Records are named by the core (`<machine>-<hour>-<hash>`), so each has exactly one
/// writer: uploads simply overwrite (`.allKeys`), with no change tags and no conflicts.
///
/// A sync is two steps, both driven by state in the core's database:
/// - **download** the zone's changes since the stored change token; each page is stored together
///   with the token it ends at.
/// - **upload** what the core reports pending (`rollup_dirty`), acknowledging each saved or
///   deleted record with the change counter it was built at.
///
/// Syncs never overlap: a sync requested while one runs makes it run once more.
actor CloudSync: CloudSyncing {
    static let containerIdentifier = "iCloud.com.kurtbuilds.AgentBar"
    static let zoneID = CKRecordZone.ID(zoneName: "AgentBar", ownerName: CKCurrentUserDefaultName)
    static let subscriptionID = "AgentBar-zone"
    static let rollupType: CKRecord.RecordType = "HourlyUsage"
    static let machineType: CKRecord.RecordType = "Mac"
    /// Records per upload request (CloudKit's limit is 400).
    static let batchSize = 300
    /// Wait after a local change before uploading, so a burst of ingests uploads once.
    static let uploadDelay: Duration = .seconds(5)

    private static let log = Logger(subsystem: "com.kurtbuilds.AgentBar", category: "sync")

    private let store: any SyncStore
    /// Remembers which iCloud account this Mac's data belongs to.
    private let accountURL: URL
    private let onRemoteChange: @Sendable () async -> Void
    private let onStatusChange: @Sendable () async -> Void

    private var started = false
    private var machine: CoreMachineInfo?
    /// The zone and its subscription exist (checked once per launch).
    private var zoneReady = false
    /// This launch has uploaded the `Mac` record.
    private var machineSent = false
    private var current: Task<Void, Error>?
    private var again = false
    private var scheduledUpload: Task<Void, Never>?
    private var accountObserver: (any NSObjectProtocol)?

    init(
        store: any SyncStore, accountURL: URL,
        onRemoteChange: @escaping @Sendable () async -> Void,
        onStatusChange: @escaping @Sendable () async -> Void
    ) {
        self.store = store
        self.accountURL = accountURL
        self.onRemoteChange = onRemoteChange
        self.onStatusChange = onStatusChange
    }

    /// Whether this build carries the iCloud container entitlement. Without it, touching
    /// `CKContainer` raises an exception, so callers check first.
    static var isEntitled: Bool {
        guard let task = SecTaskCreateFromSelf(nil),
              let value = SecTaskCopyValueForEntitlement(
                task, "com.apple.developer.icloud-container-identifiers" as CFString, nil)
        else { return false }
        return (value as? [String])?.contains(containerIdentifier) ?? false
    }

    private var container: CKContainer { CKContainer(identifier: Self.containerIdentifier) }
    private var database: CKDatabase { container.privateCloudDatabase }

    // MARK: CloudSyncing

    func start() async {
        guard !started else { return }
        do {
            machine = try await store.thisMachine()
        } catch {
            Self.log.error("can't read this Mac's id: \(error.localizedDescription)")
            return
        }
        started = true
        accountObserver = NotificationCenter.default.addObserver(
            forName: .CKAccountChanged, object: nil, queue: nil
        ) { [weak self] _ in
            Task { try? await self?.syncNow() }
        }
        Task { try? await self.syncNow() }
    }

    func stop(forget: Bool) async {
        started = false
        scheduledUpload?.cancel()
        scheduledUpload = nil
        current?.cancel()
        if let accountObserver { NotificationCenter.default.removeObserver(accountObserver) }
        accountObserver = nil
        guard forget else { return }
        try? FileManager.default.removeItem(at: accountURL)
        try? await store.clearRemote()
        try? await store.resetSync()
        zoneReady = false
        machineSent = false
        await onRemoteChange()
    }

    func localDataChanged() async {
        guard started, scheduledUpload == nil else { return }
        scheduledUpload = Task {
            try? await Task.sleep(for: Self.uploadDelay)
            self.scheduledUpload = nil
            try? await self.syncNow()
        }
    }

    func syncNow() async throws {
        guard started else { return }
        if let current {
            again = true
            try await current.value
            return
        }
        let task = Task { try await self.runSyncs() }
        current = task
        try await task.value
    }

    func sendPending(timeout: Duration) async {
        guard started else { return }
        await withTaskGroup(of: Void.self) { group in
            group.addTask { try? await self.syncNow() }
            group.addTask { try? await Task.sleep(for: timeout) }
            await group.next()
            group.cancelAll()
        }
    }

    func accountStatus() async -> ICloudAccount {
        do {
            switch try await container.accountStatus() {
            case .available: return .available
            case .noAccount: return .noAccount
            case .restricted: return .restricted
            case .temporarilyUnavailable: return .temporarilyUnavailable
            case .couldNotDetermine: return .unknown
            @unknown default: return .unknown
            }
        } catch {
            return .unknown
        }
    }

    // MARK: Sync

    /// Syncs until no further sync was requested meanwhile. Clearing `current` happens with no
    /// suspension after the last check of `again`, so no request is lost.
    private func runSyncs() async throws {
        defer { current = nil }
        repeat {
            again = false
            try await syncOnce()
        } while again && started
    }

    private func syncOnce() async throws {
        guard try await accountIsUsable() else { return }
        try await ensureZone()

        var firstError: Error?
        var downloaded = 0
        do {
            downloaded = try await download()
            try? await store.recordSyncResult(upload: false, error: nil)
        } catch {
            firstError = error
            try? await store.recordSyncResult(upload: false, error: error.localizedDescription)
        }
        do {
            if try await upload() {
                try? await store.recordSyncResult(upload: true, error: nil)
            }
        } catch {
            firstError = firstError ?? error
            try? await store.recordSyncResult(upload: true, error: error.localizedDescription)
        }
        if downloaded > 0 { await onRemoteChange() } else { await onStatusChange() }
        if let firstError { throw firstError }
    }

    /// `false` if there's no usable account (sync waits for one). A different account than the
    /// one this Mac's data was synced with starts over: the other account's data is dropped and
    /// this Mac's history is uploaded again.
    private func accountIsUsable() async throws -> Bool {
        guard try await container.accountStatus() == .available else { return false }
        let id = try await container.userRecordID().recordName
        let known = try? String(contentsOf: accountURL, encoding: .utf8)
        if known != id {
            if known != nil {
                Self.log.notice("iCloud account changed: starting over")
                try await store.clearRemote()
                try await store.resetSync()
                zoneReady = false
                machineSent = false
                await onRemoteChange()
            }
            try FileManager.default.createDirectory(
                at: accountURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            try id.write(to: accountURL, atomically: true, encoding: .utf8)
        }
        return true
    }

    /// Creates the zone and a subscription to it (both idempotent), once per launch. The
    /// subscription makes CloudKit send a silent push when another Mac changes the zone.
    private func ensureZone() async throws {
        guard !zoneReady else { return }
        _ = try await database.modifyRecordZones(saving: [CKRecordZone(zoneID: Self.zoneID)], deleting: [])
        let subscription = CKRecordZoneSubscription(zoneID: Self.zoneID, subscriptionID: Self.subscriptionID)
        let info = CKSubscription.NotificationInfo()
        info.shouldSendContentAvailable = true
        subscription.notificationInfo = info
        _ = try await database.modifySubscriptions(saving: [subscription], deleting: [])
        zoneReady = true
    }

    /// Downloads every change since the stored token. Returns how many rollups and Macs changed.
    private func download() async throws -> Int {
        var token = try await store.changeToken().flatMap(Self.decodeToken)
        let me = machine?.machineId ?? ""
        var changed = 0
        while true {
            let page: (
                modificationResultsByID: [CKRecord.ID: Result<CKDatabase.RecordZoneChange.Modification, Error>],
                deletions: [CKDatabase.RecordZoneChange.Deletion],
                changeToken: CKServerChangeToken,
                moreComing: Bool
            )
            do {
                page = try await database.recordZoneChanges(inZoneWith: Self.zoneID, since: token)
            } catch let error as CKError where error.code == .changeTokenExpired && token != nil {
                // Too old to continue from: download everything again.
                try await store.clearRemote()
                token = nil
                continue
            } catch let error as CKError where error.code == .zoneNotFound {
                try await zoneWasDeleted()
                return 1
            }
            var rollups: [CoreRollup] = []
            var machines: [CoreMachineInfo] = []
            var deleted: [String] = []
            for (_, result) in page.modificationResultsByID {
                guard case .success(let modification) = result else { continue }
                let record = modification.record
                if Self.isOwn(record.recordID.recordName, machine: me) { continue }
                switch record.recordType {
                case Self.rollupType:
                    if let rollup = Self.rollup(from: record) { rollups.append(rollup) }
                case Self.machineType:
                    if let info = Self.machineInfo(from: record) { machines.append(info) }
                default:
                    break
                }
            }
            for deletion in page.deletions where !Self.isOwn(deletion.recordID.recordName, machine: me) {
                deleted.append(deletion.recordID.recordName)
            }
            changed += try await store.applyRemote(
                rollups: rollups, machines: machines, deleted: deleted, token: Self.encodeToken(page.changeToken))
            changed += machines.count
            token = page.changeToken
            if !page.moreComing { return changed }
        }
    }

    /// The zone is gone (the user deleted AgentBar's iCloud data): drop what was downloaded and
    /// upload this Mac's history again into a new zone.
    private func zoneWasDeleted() async throws {
        Self.log.notice("zone deleted: starting over")
        try await store.clearRemote()
        try await store.resetSync()
        zoneReady = false
        machineSent = false
        again = true
    }

    /// Uploads everything pending, a batch at a time. Returns whether anything was sent.
    private func upload() async throws -> Bool {
        var sentAny = false
        while true {
            let pending = try await store.pendingRollups()
            let batch = Array(pending.prefix(Self.batchSize))
            let includeMachine = !machineSent
            if batch.isEmpty && !includeMachine { return sentAny }

            // A save whose group emptied since `pendingRollups` gets no record; the core reports
            // it as a delete next round.
            let built = try await store.localRollups(batch.filter { !$0.delete }.map(\.name))
            var records = built.map { Self.record($0.rollup) }
            var saveSeq = Dictionary(built.map { ($0.rollup.name, $0.seq) }, uniquingKeysWith: { a, _ in a })
            if includeMachine, let machine { records.append(machineRecord(machine)) }
            let deletes = batch.filter(\.delete)
            let deleteSeq = Dictionary(deletes.map { ($0.name, $0.seq) }, uniquingKeysWith: { a, _ in a })

            let (saved, removed) = try await database.modifyRecords(
                saving: records, deleting: deletes.map { recordID($0.name) },
                savePolicy: .allKeys, atomically: false)

            var progress = false
            var failure: Error?
            for (id, result) in saved {
                let name = id.recordName
                switch result {
                case .success:
                    progress = true
                    if name == machineRecordName {
                        machineSent = true
                    } else if let seq = saveSeq.removeValue(forKey: name) {
                        try await store.rollupSent(name, seq: seq)
                    }
                case .failure(let error):
                    failure = failure ?? error
                }
            }
            for (id, result) in removed {
                let name = id.recordName
                switch result {
                case .success:
                    progress = true
                    try await store.rollupDeleted(name, seq: deleteSeq[name] ?? 0)
                case .failure(let error as CKError) where error.code == .unknownItem:
                    progress = true
                    try await store.rollupDeleted(name, seq: deleteSeq[name] ?? 0)
                case .failure(let error):
                    failure = failure ?? error
                }
            }
            if let error = failure as? CKError, error.code == .zoneNotFound {
                try await zoneWasDeleted()
                return sentAny
            }
            sentAny = sentAny || progress
            // Records that keep failing stay pending (and first in line): stop until next time.
            if let failure, !progress { throw failure }
            if let failure { Self.log.error("some records weren't saved: \(failure.localizedDescription)") }
        }
    }

    // MARK: Records

    private func recordID(_ name: String) -> CKRecord.ID { CKRecord.ID(recordName: name, zoneID: Self.zoneID) }

    private var machineRecordName: String? { machine.map { "machine-\($0.machineId)" } }

    private static func isOwn(_ name: String, machine: String) -> Bool {
        name.hasPrefix("\(machine)-") || name == "machine-\(machine)"
    }

    private func machineRecord(_ m: CoreMachineInfo) -> CKRecord {
        let record = CKRecord(recordType: Self.machineType, recordID: recordID("machine-\(m.machineId)"))
        record["machine"] = m.machineId
        record["name"] = m.name
        record["hardwareModel"] = m.hardwareModel
        record["appVersion"] = m.appVersion
        record["updated"] = Int64(Date().timeIntervalSince1970 * 1000)
        return record
    }

    static func record(_ r: CoreRollup) -> CKRecord {
        let record = CKRecord(recordType: rollupType, recordID: CKRecord.ID(recordName: r.name, zoneID: zoneID))
        record["machine"] = r.machineId
        record["hour"] = r.hourMs
        record["source"] = SourceID(r.source).rawValue
        record["model"] = r.model
        record["project"] = r.project
        record["input"] = Int64(clamping: r.tokens.input)
        record["output"] = Int64(clamping: r.tokens.output)
        record["reasoning"] = Int64(clamping: r.tokens.reasoning)
        record["cacheRead"] = Int64(clamping: r.tokens.cacheRead)
        record["cacheWrite5m"] = Int64(clamping: r.tokens.cacheWrite5m)
        record["cacheWrite1h"] = Int64(clamping: r.tokens.cacheWrite1h)
        record["cost"] = r.costUsd
        record["unpricedTokens"] = Int64(clamping: r.unpricedTokens)
        record["events"] = Int64(clamping: r.events)
        return record
    }

    /// A downloaded rollup; `nil` if it's malformed or from a source this version doesn't know.
    static func rollup(from record: CKRecord) -> CoreRollup? {
        guard let machine = record["machine"] as? String,
              let hour = record["hour"] as? Int64,
              let sourceID = (record["source"] as? String).flatMap(SourceID.init(rawValue:)),
              let model = record["model"] as? String
        else { return nil }
        let n = { (key: String) in UInt64(clamping: max(0, (record[key] as? Int64) ?? 0)) }
        return CoreRollup(
            name: record.recordID.recordName, machineId: machine, hourMs: hour, source: CoreSource(sourceID),
            model: model, project: record["project"] as? String,
            tokens: CoreTokens(
                input: n("input"), output: n("output"), reasoning: n("reasoning"), cacheRead: n("cacheRead"),
                cacheWrite5m: n("cacheWrite5m"), cacheWrite1h: n("cacheWrite1h")),
            costUsd: (record["cost"] as? Double) ?? 0, unpricedTokens: n("unpricedTokens"), events: n("events"))
    }

    static func machineInfo(from record: CKRecord) -> CoreMachineInfo? {
        guard let id = record["machine"] as? String else { return nil }
        return CoreMachineInfo(
            machineId: id, name: (record["name"] as? String) ?? "",
            hardwareModel: (record["hardwareModel"] as? String) ?? "",
            appVersion: (record["appVersion"] as? String) ?? "",
            updatedMs: (record["updated"] as? Int64) ?? 0)
    }

    static func encodeToken(_ token: CKServerChangeToken) -> Data? {
        try? NSKeyedArchiver.archivedData(withRootObject: token, requiringSecureCoding: true)
    }

    static func decodeToken(_ data: Data) -> CKServerChangeToken? {
        try? NSKeyedUnarchiver.unarchivedObject(ofClass: CKServerChangeToken.self, from: data)
    }
}
