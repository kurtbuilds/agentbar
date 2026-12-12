import Foundation

/// State and rules of the first-launch sheet: sources first, then iCloud sync.
/// A value type so the flow can be tested without views.
struct OnboardingFlow: Equatable, Sendable {
    enum Step: Equatable, Sendable {
        case sources
        case sync
    }

    var step: Step = .sources
    private(set) var detected: [SourceStatus] = []
    private(set) var loadingSources = true
    var choices: [SourceID: Bool] = [:]

    /// The iCloud account when onboarding opened.
    let account: ICloudAccount
    /// Sync with iCloud: on by default unless the account clearly can't be used (an account
    /// still being checked counts as usable).
    var sync: Bool

    init(account: ICloudAccount) {
        self.account = account
        sync = Self.canSync(account)
    }

    /// Whether the sync toggle can be turned on.
    static func canSync(_ account: ICloudAccount) -> Bool {
        switch account {
        case .available, .unknown, .temporarilyUnavailable: true
        case .noAccount, .restricted, .unsupported: false
        }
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

    var canContinue: Bool {
        switch step {
        case .sources: !loadingSources
        case .sync: true
        }
    }

    mutating func advance() {
        guard step == .sources, canContinue else { return }
        step = .sync
    }

    mutating func back() { step = .sources }
}

extension Fmt {
    /// `/Users/x/Dropbox` → `~/Dropbox`.
    static func abbreviatingHome(_ path: String) -> String {
        (path as NSString).abbreviatingWithTildeInPath
    }
}
