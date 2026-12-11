import CoreServices
import Foundation

/// Decides when to ingest (SPEC §2): FSEvents on the enabled sources' log folders, debounced
/// by 2 s, plus a 5-minute fallback timer. The manual Refresh and wake-from-sleep call the
/// model directly.
///
/// The debounce is trailing (2 s after the last change) but never postpones an ingest more than
/// `maxDelay` after the first change, so a session that writes continuously still shows up.
@MainActor
final class IngestScheduler {
    static let debounce: Duration = .seconds(2)
    static let maxDelay: Duration = .seconds(30)
    static let fallbackInterval: TimeInterval = 5 * 60

    private let roots: @Sendable () async -> [String]
    private let ingest: @MainActor () async -> Void
    private let watcher = FileWatcher()
    private var watched: [String] = []
    private var pending: Task<Void, Never>?
    private var firstChange: ContinuousClock.Instant?
    private var timer: Timer?

    /// - Parameters:
    ///   - roots: The folders to watch (existing roots of enabled sources).
    ///   - ingest: Runs one ingest (the model coalesces overlapping calls).
    init(roots: @escaping @Sendable () async -> [String], ingest: @escaping @MainActor () async -> Void) {
        self.roots = roots
        self.ingest = ingest
        watcher.onChange = { [weak self] in self?.changed() }
    }

    func start() {
        timer = Timer.scheduledTimer(withTimeInterval: Self.fallbackInterval, repeats: true) { [weak self] _ in
            Task { @MainActor in await self?.fire() }
        }
        Task { await updateRoots() }
    }

    func stop() {
        timer?.invalidate()
        timer = nil
        pending?.cancel()
        pending = nil
        watcher.stop()
    }

    /// Re-reads which folders to watch (after sources were turned on or off).
    func updateRoots() async {
        let next = await roots().sorted()
        guard next != watched else { return }
        watched = next
        watcher.watch(next)
    }

    private func changed() {
        let now = ContinuousClock.now
        let first = firstChange ?? now
        firstChange = first
        let deadline = min(now + Self.debounce, first + Self.maxDelay)
        pending?.cancel()
        pending = Task { [weak self] in
            try? await Task.sleep(until: deadline, clock: .continuous)
            guard !Task.isCancelled else { return }
            await self?.fire()
        }
    }

    private func fire() async {
        pending = nil
        firstChange = nil
        await ingest()
        await updateRoots()
    }
}

/// A recursive FSEvents watch on a set of folders. Events arrive on the main queue.
@MainActor
final class FileWatcher {
    var onChange: (@MainActor () -> Void)?
    private var stream: FSEventStreamRef?

    func watch(_ paths: [String]) {
        stop()
        guard !paths.isEmpty else { return }
        var context = FSEventStreamContext(
            version: 0, info: Unmanaged.passUnretained(self).toOpaque(), retain: nil, release: nil,
            copyDescription: nil)
        let callback: FSEventStreamCallback = { _, info, _, _, _, _ in
            guard let info else { return }
            let watcher = Unmanaged<FileWatcher>.fromOpaque(info).takeUnretainedValue()
            MainActor.assumeIsolated { watcher.onChange?() }
        }
        guard let stream = FSEventStreamCreate(
            nil, callback, &context, paths as CFArray, FSEventStreamEventId(kFSEventStreamEventIdSinceNow),
            0.5, FSEventStreamCreateFlags(kFSEventStreamCreateFlagNone))
        else { return }
        FSEventStreamSetDispatchQueue(stream, .main)
        FSEventStreamStart(stream)
        self.stream = stream
    }

    func stop() {
        guard let stream else { return }
        FSEventStreamStop(stream)
        FSEventStreamInvalidate(stream)
        FSEventStreamRelease(stream)
        self.stream = nil
    }

    isolated deinit { stop() }
}
