import Foundation

/// The destination choices shown in onboarding and Settings → Archive, in display order.
enum DestinationOption: String, CaseIterable, Identifiable, Sendable {
    case iCloudDrive
    case folder
    case webService
    case thisMacOnly

    var id: String { rawValue }

    init(_ destination: ArchiveDestination) {
        switch destination {
        case .iCloudDrive: self = .iCloudDrive
        case .folder: self = .folder
        case .webService: self = .webService
        case .thisMacOnly: self = .thisMacOnly
        }
    }

    var title: String {
        switch self {
        case .iCloudDrive: "iCloud Drive"
        case .folder: "Choose a folder…"
        case .webService: "Web service"
        case .thisMacOnly: "Only on this Mac"
        }
    }

    var symbol: String {
        switch self {
        case .iCloudDrive: "icloud"
        case .folder: "folder"
        case .webService: "network"
        case .thisMacOnly: "desktopcomputer"
        }
    }

    /// Whether the option can be picked; the reason is shown when it can't.
    func isEnabled(iCloudAvailable: Bool) -> Bool {
        switch self {
        case .iCloudDrive: iCloudAvailable
        case .folder, .thisMacOnly: true
        case .webService: false
        }
    }

    func detail(iCloudAvailable: Bool, folderPath: String?) -> String {
        switch self {
        case .iCloudDrive:
            iCloudAvailable
                ? "Kept in iCloud Drive › AgentBar and shared by your Macs."
                : "iCloud Drive is off. Turn it on in System Settings › Apple Account › iCloud."
        case .folder:
            folderPath.map { "\(Fmt.abbreviatingHome($0)), e.g. an external disk, NAS or Dropbox." }
                ?? "An external disk, NAS, Dropbox or Syncthing folder."
        case .webService:
            "Coming later."
        case .thisMacOnly:
            "Nothing is backed up. If this Mac is lost or replaced, its history is lost too."
        }
    }
}

/// State and rules of the first-launch sheet: sources first, then the archive destination
/// (SPEC §9.5, §9.6). A value type so the flow can be tested without views.
struct OnboardingFlow: Equatable, Sendable {
    enum Step: Equatable, Sendable {
        case sources
        case destination
    }

    var step: Step = .sources
    private(set) var detected: [SourceStatus] = []
    private(set) var loadingSources = true
    var choices: [SourceID: Bool] = [:]

    let iCloudAvailable: Bool
    /// `nil` until something selectable is chosen (iCloud Drive is preselected when it's on).
    private(set) var destination: ArchiveDestination?
    /// The last folder picked, so switching away and back keeps it.
    private(set) var folderPath: String?
    /// What's at `destination`; `nil` while probing.
    private(set) var probe: ArchiveProbe?
    /// Restore the archive found at the destination (on by default when one is found).
    var restore = true

    init(iCloudAvailable: Bool) {
        self.iCloudAvailable = iCloudAvailable
        destination = iCloudAvailable ? .iCloudDrive : nil
    }

    mutating func sourcesLoaded(_ statuses: [SourceStatus]) {
        detected = statuses
        choices = Dictionary(uniqueKeysWithValues: statuses.map { ($0.source, $0.detected) })
        loadingSources = false
    }

    /// The source flags to apply: undetected sources are always off.
    var enabledSources: [SourceID: Bool] {
        var all = choices
        for s in detected where !s.detected { all[s.source] = false }
        return all
    }

    var selectedOption: DestinationOption? { destination.map(DestinationOption.init) }

    /// Picks an option. Disabled options are ignored. `.folder` needs a path: without one
    /// (the open panel was cancelled and none was picked before) nothing changes.
    mutating func select(_ option: DestinationOption, folder path: String? = nil) {
        guard option.isEnabled(iCloudAvailable: iCloudAvailable) else { return }
        let next: ArchiveDestination
        switch option {
        case .iCloudDrive: next = .iCloudDrive
        case .thisMacOnly: next = .thisMacOnly
        case .webService: return
        case .folder:
            guard let path = path ?? folderPath else { return }
            folderPath = path
            next = .folder(path: path)
        }
        guard next != destination else { return }
        destination = next
        probe = nil
        restore = true
    }

    /// Accepts a probe result only if it is for the current selection.
    mutating func received(_ result: ArchiveProbe) {
        guard result.destination == destination else { return }
        probe = result
    }

    /// Whether the selected destination needs a probe before Continue (local-only doesn't).
    var needsProbe: Bool {
        guard let destination else { return false }
        return destination != .thisMacOnly && probe == nil
    }

    /// The archive found at the destination, offered for restore.
    var restoreOffer: ExistingArchive? {
        guard let probe, probe.availability.isAvailable else { return nil }
        return probe.existing
    }

    var willRestore: Bool { restore && restoreOffer != nil }

    /// Why the selected destination can't be used, if it can't.
    var unavailableReason: ArchiveUnavailableReason? { probe?.availability.unavailableReason }

    var canContinue: Bool {
        switch step {
        case .sources: !loadingSources
        case .destination: destination != nil && !needsProbe && unavailableReason == nil
        }
    }

    mutating func advance() {
        guard step == .sources, canContinue else { return }
        step = .destination
    }

    mutating func back() { step = .sources }
}

extension Fmt {
    /// `/Users/x/Dropbox` → `~/Dropbox`.
    static func abbreviatingHome(_ path: String) -> String {
        (path as NSString).abbreviatingWithTildeInPath
    }
}
