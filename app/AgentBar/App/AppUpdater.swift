import AppKit
import Sparkle

/// In-app updates through Sparkle, without asking the user.
///
/// Sparkle checks the feed every 6 hours and downloads a new version in the background
/// (`SUAutomaticallyUpdate` in Info.plist). By default it would install that version only when
/// the app quits, which a menu bar app rarely does. Instead, AgentBar installs and relaunches
/// as soon as none of its windows is open: the user sees the menu bar icon blink at most.
///
/// Runs only in release builds (`AgentBarUpdates` = `YES` in Info.plist, set by
/// `scripts/package-app.sh --release`). Local builds never update themselves.
@MainActor
final class AppUpdater: NSObject {
    /// Whether this build updates itself.
    static var isEnabled: Bool {
        Bundle.main.object(forInfoDictionaryKey: "AgentBarUpdates") as? String == "YES"
    }

    /// Whether installing now would interrupt the user (a window is open). Set by the app delegate.
    var isBusy: () -> Bool = { false }

    private var controller: SPUStandardUpdaterController?
    /// Installs the downloaded update and relaunches; waits here while the user is busy.
    private var pendingInstall: (() -> Void)?

    func start() {
        guard Self.isEnabled, controller == nil else { return }
        controller = SPUStandardUpdaterController(
            startingUpdater: true, updaterDelegate: self, userDriverDelegate: nil)
    }

    /// The "Check for Updates…" menu item. Shows Sparkle's standard window.
    @objc func checkForUpdates(_ sender: Any?) {
        controller?.checkForUpdates(sender)
    }

    /// Installs a downloaded update if nothing is in the way. Call when the last window closes.
    func installIfIdle() {
        guard let install = pendingInstall, !isBusy() else { return }
        pendingInstall = nil
        install()
    }

}

// Sparkle calls its delegate on the main thread; `@preconcurrency` checks that at run time.
extension AppUpdater: @preconcurrency SPUUpdaterDelegate {
    /// Sparkle downloaded an update and would install it at quit. Take over: install now if idle,
    /// otherwise when the last window closes. Quitting still installs it, as usual.
    func updater(
        _ updater: SPUUpdater, willInstallUpdateOnQuit item: SUAppcastItem,
        immediateInstallationBlock immediateInstallHandler: @escaping () -> Void
    ) -> Bool {
        pendingInstall = immediateInstallHandler
        installIfIdle()
        return true
    }
}
