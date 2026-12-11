import Foundation
import Observation
import ServiceManagement

/// Launch at login (SPEC §9.2: via `SMAppService.mainApp`, on by default).
///
/// `SMAppService.mainApp.status` is the single source of truth: the user can change it in
/// System Settings → General → Login Items at any time, so nothing else stores the flag.
@MainActor
@Observable
final class LoginItemController {
    private(set) var status: SMAppService.Status
    private(set) var lastError: String?

    @ObservationIgnored private let registersOnFirstLaunch: Bool

    static let didRegisterKey = "didRegisterLoginItemOnFirstLaunch"

    /// - Parameter registersOnFirstLaunch: Whether `registerOnFirstLaunch` may register at all.
    ///   Debug builds only do so with `-AgentBarRegisterLoginItem YES`, so running a dev build
    ///   doesn't add it to the developer's login items.
    init(registersOnFirstLaunch: Bool? = nil) {
        status = SMAppService.mainApp.status
        #if DEBUG
        let allowed = registersOnFirstLaunch ?? UserDefaults.standard.bool(forKey: "AgentBarRegisterLoginItem")
        #else
        let allowed = registersOnFirstLaunch ?? true
        #endif
        // A development run on a relocated data directory never becomes a login item.
        self.registersOnFirstLaunch = allowed && !AppPaths.current.isRelocated
    }

    /// On, or registered but waiting for the user's approval.
    var isOn: Bool { status == .enabled || status == .requiresApproval }
    var requiresApproval: Bool { status == .requiresApproval }

    func refresh() {
        status = SMAppService.mainApp.status
    }

    func setEnabled(_ on: Bool) {
        do {
            if on { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
            lastError = nil
        } catch {
            lastError = error.localizedDescription
        }
        refresh()
    }

    /// On by default: registers once, on the first launch. After that the user's choice stands.
    func registerOnFirstLaunch(defaults: UserDefaults = .standard) {
        guard registersOnFirstLaunch, !defaults.bool(forKey: Self.didRegisterKey) else { return }
        defaults.set(true, forKey: Self.didRegisterKey)
        if status != .enabled { setEnabled(true) }
    }

    /// Opens System Settings → General → Login Items (to approve or remove AgentBar).
    func openSystemSettings() {
        SMAppService.openSystemSettingsLoginItems()
    }
}
