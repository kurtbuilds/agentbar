import AppKit
import SwiftUI

/// Entry point. AgentBar is an `LSUIElement` app: it lives in the menu bar and only shows a
/// Dock icon (`.regular` activation policy) while one of its windows is open.
@main
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    private static var shared: AppDelegate?

    static func main() {
        let app = NSApplication.shared
        let delegate = AppDelegate()
        shared = delegate
        app.delegate = delegate
        app.run()
    }

    let model: AppModel
    private var statusItem: NSStatusItem!
    private var mainWindow: NSWindow?
    private var settingsWindow: NSWindow?
    private var galleryWindow: NSWindow?
    private var minuteTimer: Timer?

    override init() {
        let scenario = MockScenario.fromEnvironment()
        model = AppModel(provider: MockUsageProvider(scenario: scenario), mockScenario: scenario)
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)
        NSApp.mainMenu = MainMenu.build(target: self)
        // Debug: force an appearance for screenshots (`-AgentBarAppearance light|dark`).
        switch UserDefaults.standard.string(forKey: "AgentBarAppearance") {
        case "light": NSApp.appearance = NSAppearance(named: .aqua)
        case "dark": NSApp.appearance = NSAppearance(named: .darkAqua)
        default: break
        }
        setUpStatusItem()
        observeGauge()
        model.openSettings = { [weak self] in self?.showSettings(nil) }
        Task { await model.reload() }
        // Redraw once a minute: time-of-day mode advances and the logical day rolls over.
        minuteTimer = Timer.scheduledTimer(withTimeInterval: 60, repeats: true) { [weak self] _ in
            Task { @MainActor in await self?.model.reloadGauge() }
        }

        NotificationCenter.default.addObserver(
            self, selector: #selector(windowWillClose(_:)), name: NSWindow.willCloseNotification, object: nil)

        if model.showOnboarding  // first launch: show the source opt-in sheet
            || ProcessInfo.processInfo.environment["AGENTBAR_OPEN_WINDOW"] == "1"
            || UserDefaults.standard.bool(forKey: "AgentBarOpenWindow")
        {
            showMainWindow(nil)
        }
        if UserDefaults.standard.bool(forKey: "AgentBarOpenSettings") {
            showSettings(nil)
        }
        if UserDefaults.standard.bool(forKey: "AgentBarRingGallery") {
            showRingGallery()
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag { showMainWindow(nil) }
        return true
    }

    // MARK: - Status item

    private func setUpStatusItem() {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        guard let button = statusItem.button else { return }
        button.image = RingRenderer.image(fill: 0)
        button.imagePosition = .imageOnly
        button.target = self
        button.action = #selector(statusItemClicked(_:))
        button.sendAction(on: [.leftMouseUp, .rightMouseUp])
        button.toolTip = "AgentBar"
    }

    /// Re-renders the ring and tooltip whenever the gauge changes.
    private func observeGauge() {
        withObservationTracking {
            updateStatusItem()
        } onChange: { [weak self] in
            Task { @MainActor in self?.observeGauge() }
        }
    }

    private func updateStatusItem() {
        guard let button = statusItem?.button else { return }
        let gauge = model.gauge
        button.image = RingRenderer.image(fill: gauge?.fill ?? 0)
        button.toolTip = GaugeText.tooltip(gauge)
        button.setAccessibilityLabel("AgentBar: " + GaugeText.tooltip(gauge))
    }

    @objc private func statusItemClicked(_ sender: NSStatusBarButton) {
        let event = NSApp.currentEvent
        let isRightClick = event?.type == .rightMouseUp || event?.modifierFlags.contains(.control) == true
        if isRightClick {
            let menu = statusMenu()
            menu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.height + 4), in: sender)
        } else {
            showMainWindow(nil)
        }
    }

    private func statusMenu() -> NSMenu {
        let menu = NSMenu()
        menu.addItem(withTitle: "Open AgentBar", action: #selector(showMainWindow(_:)), keyEquivalent: "").target = self
        let refresh = menu.addItem(withTitle: model.isRefreshing ? "Refreshing…" : "Refresh Now", action: #selector(refreshNow(_:)), keyEquivalent: "")
        refresh.target = self
        refresh.isEnabled = !model.isRefreshing
        menu.addItem(.separator())
        menu.addItem(withTitle: "Settings…", action: #selector(showSettings(_:)), keyEquivalent: ",").target = self
        menu.addItem(.separator())
        menu.addItem(withTitle: "Quit AgentBar", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        return menu
    }

    // MARK: - Actions

    @objc func showMainWindow(_ sender: Any?) {
        let window = mainWindow ?? makeMainWindow()
        mainWindow = window
        present(window)
    }

    @objc func showSettings(_ sender: Any?) {
        let window = settingsWindow ?? makeSettingsWindow()
        settingsWindow = window
        present(window)
    }

    @objc func refreshNow(_ sender: Any?) {
        Task { await model.refresh() }
    }

    private func present(_ window: NSWindow) {
        NSApp.setActivationPolicy(.regular)
        window.makeKeyAndOrderFront(nil)
        NSApp.activate()
    }

    // MARK: - Windows

    private func makeMainWindow() -> NSWindow {
        let hosting = NSHostingController(rootView: MainView().environment(model))
        hosting.sceneBridgingOptions = [.toolbars, .title]
        // Don't let SwiftUI's ideal size drive the window; the user (and autosave) own its frame.
        hosting.sizingOptions = []
        let window = NSWindow(contentViewController: hosting)
        window.styleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
        window.title = "AgentBar"
        window.isReleasedWhenClosed = false
        window.toolbarStyle = .unified
        window.contentMinSize = NSSize(width: 860, height: 560)
        window.setContentSize(NSSize(width: 1040, height: 760))
        window.center()
        window.setFrameAutosaveName("MainWindow")
        // Debug: `-AgentBarWindowSize 1100x1600` for full-page screenshots.
        if let spec = UserDefaults.standard.string(forKey: "AgentBarWindowSize") {
            let parts = spec.split(separator: "x").compactMap { Double($0) }
            if parts.count == 2 {
                window.setFrame(NSRect(x: 40, y: 0, width: parts[0], height: parts[1]), display: true)
            }
        }
        return window
    }

    private func showRingGallery() {
        let window = galleryWindow ?? NSWindow(contentViewController: NSHostingController(rootView: RingGallery()))
        window.title = "Ring Gallery"
        window.isReleasedWhenClosed = false
        galleryWindow = window
        present(window)
    }

    private func makeSettingsWindow() -> NSWindow {
        let hosting = NSHostingController(rootView: SettingsView().environment(model))
        hosting.sizingOptions = [.preferredContentSize]
        let window = NSWindow(contentViewController: hosting)
        window.styleMask = [.titled, .closable]
        window.title = "Settings"
        window.isReleasedWhenClosed = false
        window.center()
        window.setFrameAutosaveName("SettingsWindow")
        return window
    }

    /// Drops back to menu-bar-only once the last of our windows closes.
    @objc private func windowWillClose(_ note: Notification) {
        guard let closing = note.object as? NSWindow else { return }
        let ours = [mainWindow, settingsWindow, galleryWindow].compactMap { $0 }
        guard ours.contains(closing) else { return }
        let stillOpen = ours.contains { $0 !== closing && $0.isVisible }
        if !stillOpen {
            // Defer so AppKit finishes closing before the Dock icon goes away.
            DispatchQueue.main.async {
                NSApp.setActivationPolicy(.accessory)
            }
        }
    }
}
