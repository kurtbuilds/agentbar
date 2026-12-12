import AppKit
import os
import SwiftUI

private let activationLog = Logger(subsystem: "com.kurtbuilds.AgentBar", category: "activation")

/// Entry point. AgentBar is an `LSUIElement` app: it lives in the menu bar and only shows a
/// Dock icon (`.regular` activation policy) while one of its windows is open.
@main
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    private static var shared: AppDelegate?

    static func main() {
        let app = NSApplication.shared
        // As a unit-test host, run a bare app: no status item, timers or login item.
        if ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil {
            app.run()
            return
        }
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
    /// FSEvents + 5-minute ingest triggers; only with the real core.
    private var scheduler: IngestScheduler?
    private var priceTimer: Timer?
    private var tokscaleTimer: Timer?
    private var syncTimer: Timer?
    private let rustProvider: RustUsageProvider?
    let updater = AppUpdater()

    override init() {
        // The real core by default; `-AgentBarMock <scenario>` (or AGENTBAR_MOCK) for fake data.
        let mockRequested = ProcessInfo.processInfo.environment["AGENTBAR_MOCK"] != nil
            || UserDefaults.standard.string(forKey: "AgentBarMock") != nil
        var openError: String?
        var rust: RustUsageProvider?
        if !mockRequested {
            do { rust = try RustUsageProvider() } catch { openError = error.localizedDescription }
        }
        rustProvider = rust
        if let rust {
            let link = ModelLink()
            let cloud = Self.makeCloudSync(rust, link: link)
            model = AppModel(provider: rust, cloud: cloud)
            link.model = model
        } else {
            // Mock data, or nothing at all if the database couldn't be opened.
            let scenario = mockRequested ? MockScenario.fromEnvironment() : .empty
            model = AppModel(
                provider: MockUsageProvider(scenario: scenario),
                cloud: mockRequested ? MockCloudSync(account: scenario.iCloudAccount) : nil,
                quota: mockRequested ? .mock() : nil)
        }
        super.init()
        if let openError { model.reportError("Couldn't open the AgentBar database: \(openError)") }
    }

    /// Lets `CloudSync` reach the model, which is created after it.
    @MainActor private final class ModelLink: Sendable {
        weak var model: AppModel?
    }

    /// iCloud sync over the real core, if this build can use iCloud: it needs the iCloud
    /// entitlement (ad-hoc and test builds have none), and a development run with a relocated
    /// data folder stays away from the real iCloud unless `-AgentBarCloudKit YES` asks for it.
    private static func makeCloudSync(_ rust: RustUsageProvider, link: ModelLink) -> CloudSync? {
        let paths = AppPaths.current
        guard CloudSync.isEntitled,
              !paths.isRelocated || UserDefaults.standard.bool(forKey: "AgentBarCloudKit")
        else { return nil }
        return CloudSync(
            store: rust, accountURL: paths.dataDirectory.appending(path: "icloud-account"),
            onRemoteChange: { await link.model?.cloudDidChange(data: true) },
            onStatusChange: { await link.model?.cloudDidChange(data: false) })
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
        // CloudKit delivers other Macs' changes as push notifications.
        if CloudSync.isEntitled { NSApp.registerForRemoteNotifications() }
        observeGauge()
        model.openSettings = { [weak self] in self?.showSettings(nil) }
        model.loginItem.registerOnFirstLaunch()
        handleTerminationSignal()
        updater.isBusy = { [weak self] in self?.hasOpenWindow(excluding: nil) ?? false }
        updater.start()

        // Redraw once a minute: time-of-day mode advances, and a new logical day reloads everything.
        minuteTimer = Timer.scheduledTimer(withTimeInterval: 60, repeats: true) { [weak self] _ in
            Task { @MainActor in await self?.model.minuteTick() }
        }

        NotificationCenter.default.addObserver(
            self, selector: #selector(windowWillClose(_:)), name: NSWindow.willCloseNotification, object: nil)
        NotificationCenter.default.addObserver(
            self, selector: #selector(appDidBecomeActive(_:)), name: NSApplication.didBecomeActiveNotification, object: nil)
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(systemDidWake(_:)), name: NSWorkspace.didWakeNotification, object: nil)
        NotificationCenter.default.addObserver(
            self, selector: #selector(timeZoneDidChange(_:)), name: .NSSystemTimeZoneDidChange, object: nil)

        if let rust = rustProvider {
            scheduler = IngestScheduler(
                roots: { await rust.watchRoots() }, ingest: { [weak self] in await self?.model.refresh() })
            observeEnabledSources()
        }

        let defaults = UserDefaults.standard
        if ProcessInfo.processInfo.environment["AGENTBAR_OPEN_WINDOW"] == "1" || defaults.bool(forKey: "AgentBarOpenWindow") {
            showMainWindow(nil)
        }
        if defaults.bool(forKey: "AgentBarOpenSettings") {
            showSettings(nil)
        }
        if defaults.bool(forKey: "AgentBarRingGallery") {
            showRingGallery()
        }
        #if DEBUG
        DebugSnapshot.scheduleIfRequested { [weak self] in
            guard let self else { return [] }
            return [mainWindow, mainWindow?.attachedSheet, settingsWindow, galleryWindow]
                .compactMap { $0 }.filter(\.isVisible)
        }
        #endif

        Task {
            // Show stored data first, then ingest. On first launch nothing is ingested until the
            // user picks sources in the onboarding sheet.
            await model.start(ingest: false)
            if model.showOnboarding {
                showMainWindow(nil)
            } else {
                // `start` began syncing (other Macs' changes download on their own); now this
                // Mac's logs.
                await model.refresh()
            }
            scheduler?.start()
            startSyncTimer()
            if rustProvider != nil {
                await startPriceRefresh()
                await startTokscaleSubmission()
            }
        }
    }

    private var terminationSignal: DispatchSourceSignal?
    private var receivedSIGTERM = false

    /// `SIGTERM` (`kill <pid>`, `pkill`) quits like the Quit menu item, through AppKit's normal
    /// termination, instead of killing the process on the spot. It also gives scripts a way to
    /// quit one specific instance by PID.
    ///
    /// A process sent `SIGTERM` is expected to exit soon: a second `SIGTERM`, or the first one
    /// not having quit the app within a few seconds, ends it the default way.
    private func handleTerminationSignal() {
        signal(SIGTERM, SIG_IGN)
        let source = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
        source.setEventHandler { [weak self] in
            MainActor.assumeIsolated { self?.terminationSignalReceived() }
        }
        source.resume()
        terminationSignal = source
    }

    private func terminationSignalReceived() {
        guard !receivedSIGTERM else { return Self.dieFromSIGTERM() }
        receivedSIGTERM = true
        DispatchQueue.global().asyncAfter(deadline: .now() + 5) {
            Self.dieFromSIGTERM()
        }
        quit(nil)
    }

    /// Restores the default `SIGTERM` action and re-raises it: the process ends at once.
    private nonisolated static func dieFromSIGTERM() {
        signal(SIGTERM, SIG_DFL)
        kill(getpid(), SIGTERM)
    }

    /// Syncs hourly, as a fallback for missed iCloud push notifications.
    private func startSyncTimer() {
        syncTimer = Timer.scheduledTimer(withTimeInterval: 3600, repeats: true) { [weak self] _ in
            Task { @MainActor in await self?.model.syncNow() }
        }
    }

    /// models.dev prices: checked now and hourly; the refresh itself runs at most once a day.
    private func startPriceRefresh() async {
        await refreshPricesIfDue()
        priceTimer = Timer.scheduledTimer(withTimeInterval: 3600, repeats: true) { [weak self] _ in
            Task { @MainActor in await self?.refreshPricesIfDue() }
        }
    }

    private func refreshPricesIfDue() async {
        await model.refreshPricesIfDue(cache: AppPaths.current.modelsDevCache, fetch: AppModel.fetchModelsDev)
    }

    /// tokscale: checked now and every 10 minutes; a submission runs at most hourly, and only
    /// while it's turned on in Settings and `tokscale login` has signed this Mac in.
    private func startTokscaleSubmission() async {
        await model.submitToTokscaleIfDue()
        tokscaleTimer = Timer.scheduledTimer(withTimeInterval: 600, repeats: true) { [weak self] _ in
            Task { @MainActor in await self?.model.submitToTokscaleIfDue() }
        }
    }

    /// Watches the enabled sources' folders again whenever the set of enabled sources changes.
    private func observeEnabledSources() {
        withObservationTracking {
            _ = model.enabledSources.map(\.source)
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self else { return }
                await self.scheduler?.updateRoots()
                self.observeEnabledSources()
            }
        }
    }

    @objc private func timeZoneDidChange(_ note: Notification) {
        NSTimeZone.resetSystemTimeZone()
        rustProvider?.setTimeZone(.current)
        Task { await model.invalidate(.settingsChanged) }
    }

    @objc private func appDidBecomeActive(_ note: Notification) {
        // The user may have changed Login Items in System Settings.
        model.loginItem.refresh()
    }

    /// CloudKit's silent push: another Mac changed the zone.
    func application(_ application: NSApplication, didReceiveRemoteNotification userInfo: [String: Any]) {
        Task { await model.syncNow() }
    }

    @objc private func systemDidWake(_ note: Notification) {
        Task {
            await model.refresh()
            await model.syncNow()
        }
        if model.quota.isActive { Task { await model.quota.check() } }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag { showMainWindow(nil) }
        return true
    }

    // MARK: - Status item

    private func setUpStatusItem() {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        guard let button = statusItem.button else { return }
        button.image = MenuBarIcon.image(fill: 0)
        button.imagePosition = .imageOnly
        button.target = self
        button.action = #selector(statusItemClicked(_:))
        // Right click opens the menu on mouse-down, like system status items. Left click opens
        // the window on mouse-up: on mouse-down the menu bar is still tracking the click, and
        // macOS can drop the activation, leaving the window behind the frontmost app.
        button.sendAction(on: [.leftMouseUp, .rightMouseDown])
        button.toolTip = "AgentBar"
    }

    /// Re-renders the ring and tooltip whenever the gauge, quota or indicator mode changes.
    private func observeGauge() {
        withObservationTracking {
            updateStatusItem()
        } onChange: { [weak self] in
            Task { @MainActor in self?.observeGauge() }
        }
    }

    private func updateStatusItem() {
        guard let button = statusItem?.button else { return }
        let tooltip: String
        switch model.menuBarIndicator {
        case .activity:
            let gauge = model.gauge
            button.image = MenuBarIcon.image(fill: gauge?.fill ?? 0)
            tooltip = GaugeText.tooltip(gauge)
        case .subscription:
            let snapshot = model.quota.snapshot
            // Read the minute so a window whose reset passes redraws as empty (minuteTick).
            let now = model.minute
            button.image = MenuBarIcon.quotaImage(snapshot.fullest(at: now))
            tooltip = QuotaText.tooltip(snapshot, now: now)
        }
        button.toolTip = tooltip
        button.setAccessibilityLabel("AgentBar: " + tooltip)
    }

    /// Left click opens the AgentBar window; right click (or Control-click) shows the menu.
    @objc private func statusItemClicked(_ sender: NSStatusBarButton) {
        let event = NSApp.currentEvent
        let wantsMenu = event?.type == .rightMouseDown || event?.modifierFlags.contains(.control) == true
        guard wantsMenu else { return showMainWindow(nil) }
        let menu = statusMenu()
        menu.delegate = self
        statusMenuOpen = menu
        // Show the last numbers at once; fresh ones update the open menu as they arrive.
        model.reloadSourceGauges()
        Task { await model.quota.checkIfStale() }
        observeStatusMenu()
        menu.popUp(positioning: nil, at: NSPoint(x: 0, y: sender.bounds.height + 4), in: sender)
    }

    /// The status item's menu while it is open.
    private var statusMenuOpen: NSMenu?
    private var agentItems: [SourceID: NSMenuItem] = [:]

    private func statusMenu() -> NSMenu {
        let menu = NSMenu()
        menu.autoenablesItems = false
        menu.addItem(withTitle: "Open AgentBar", action: #selector(showMainWindow(_:)), keyEquivalent: "").target = self
        menu.addItem(.separator())
        agentItems = [:]
        let sources = model.enabledSources
        if sources.isEmpty {
            let none = menu.addItem(withTitle: "No agents enabled", action: nil, keyEquivalent: "")
            none.isEnabled = false
        }
        for status in sources {
            let item = NSMenuItem(title: status.displayName, action: #selector(openSource(_:)), keyEquivalent: "")
            item.target = self
            item.representedObject = status.source.rawValue
            agentItems[status.source] = item
            menu.addItem(item)
        }
        updateAgentItems()
        menu.addItem(.separator())
        // No ⌘Q shown here: ⌘Q only closes the windows (closeToMenuBar).
        menu.addItem(withTitle: "Quit AgentBar", action: #selector(quit(_:)), keyEquivalent: "").target = self
        return menu
    }

    /// Re-renders the agent rows whenever their gauges or the quota change while the menu is open.
    private func observeStatusMenu() {
        guard statusMenuOpen != nil else { return }
        withObservationTracking {
            updateAgentItems()
        } onChange: { [weak self] in
            Task { @MainActor in self?.observeStatusMenu() }
        }
    }

    private func updateAgentItems() {
        let now = Date()
        let windows = model.quota.snapshot.windows(at: now)
        let gauges = model.gaugeBySource
        for (source, item) in agentItems {
            let name = model.displayName(source)
            let limit = windows.filter { $0.source == source }.max { $0.fraction < $1.fraction }
            let detail = StatusMenuText.detail(gauge: gauges[source], limit: limit, now: now)
            item.attributedTitle = StatusMenuText.title(name: name, detail: detail)
            item.toolTip = StatusMenuText.tooltip(gauge: gauges[source], limit: limit, now: now)
        }
    }

    /// An agent row: open the window with that agent selected.
    @objc private func openSource(_ sender: NSMenuItem) {
        if let raw = sender.representedObject as? String, let source = SourceID(rawValue: raw) {
            model.selection = .source(source)
        }
        showMainWindow(nil)
    }

    // MARK: - Actions

    @objc func showMainWindow(_ sender: Any?) {
        let window = mainWindow ?? makeMainWindow()
        mainWindow = window
        model.dashboard.isActive = true
        // The sidebar shows each source's subscription limits.
        Task { await model.quota.checkIfStale() }
        present(window)
    }

    @objc func showSettings(_ sender: Any?) {
        let window = settingsWindow ?? makeSettingsWindow()
        settingsWindow = window
        present(window)
    }

    /// Quit AgentBar (the status item menu's Quit and `SIGTERM`).
    ///
    /// - AppKit refuses `terminate(_:)` while a window has a sheet attached, so the onboarding
    ///   sheet would make the app unquittable: end any sheet first.
    /// - The menu bar icon is removed first, so it is gone the moment Quit is chosen and never
    ///   depends on the system cleaning up after the process.
    /// - `terminate(_:)` is called right here, not scheduled for later: nothing delays or
    ///   vetoes termination (there is no `applicationShouldTerminate`), and a scheduled call
    ///   only runs once the run loop wakes up again, which for an idle menu bar app can be the
    ///   next click on its icon. Only a sheet that was just ended gets one more main-queue
    ///   turn to detach (`DispatchQueue.main.async` wakes the run loop).
    ///
    /// Quitting doesn't wait for iCloud: unsent usage stays marked in the database and is
    /// uploaded at the next launch.
    @objc func quit(_ sender: Any?) {
        removeStatusItem()
        var endedSheet = false
        for window in NSApp.windows {
            if let sheet = window.attachedSheet {
                window.endSheet(sheet)
                endedSheet = true
            }
        }
        if endedSheet {
            DispatchQueue.main.async { NSApp.terminate(nil) }
        } else {
            NSApp.terminate(nil)
        }
    }

    /// Any other way the app terminates (logout, an update's relaunch, an Apple event).
    func applicationWillTerminate(_ notification: Notification) {
        removeStatusItem()
    }

    private func removeStatusItem() {
        guard let item = statusItem else { return }
        NSStatusBar.system.removeStatusItem(item)
        statusItem = nil
    }

    /// ⌘Q: close every AgentBar window. The last one closing drops the app back to the menu
    /// bar (`windowWillClose`); it keeps running. Quit from the status item's menu really quits.
    @objc func closeToMenuBar(_ sender: Any?) {
        for window in [mainWindow, settingsWindow, galleryWindow].compactMap({ $0 })
        where window.isVisible || window.isMiniaturized {
            window.close()
        }
    }

    @objc func refreshNow(_ sender: Any?) {
        Task { await model.refresh() }
    }

    /// Shows `window` in front of other apps and makes it key.
    ///
    /// A status item click does not activate the app, so we have to take focus ourselves, and
    /// two things get in the way:
    ///
    /// - `NSApp.activate()` is only a *request*: macOS grants it when the frontmost app has
    ///   yielded, which it has not when the user clicks our menu bar icon. Use
    ///   `activate(ignoringOtherApps:)`, which takes focus outright.
    /// - Switching from `.accessory` to `.regular` settles asynchronously (it round-trips
    ///   through the Dock), and an activation sent before it settles is dropped. So don't
    ///   assume one call worked: retry until `NSApp.isActive` says it did.
    private func present(_ window: NSWindow) {
        NSApp.setActivationPolicy(.regular)
        if window.isMiniaturized { window.deminiaturize(nil) }
        window.makeKeyAndOrderFront(nil)
        window.orderFrontRegardless()
        presentGeneration += 1
        activate(for: window, generation: presentGeneration, attemptsLeft: 10)
    }

    /// Bumped by each `present`, so an older retry loop stops when a newer one starts.
    private var presentGeneration = 0

    /// Activates the app for `window`, checking back every 50 ms until it is frontmost.
    private func activate(for window: NSWindow, generation: Int, attemptsLeft: Int) {
        guard generation == presentGeneration, window.isVisible else { return }
        if NSApp.isActive {
            window.makeKeyAndOrderFront(nil)
            return
        }
        guard attemptsLeft > 0 else {
            activationLog.error("Could not activate AgentBar to show \(window.title, privacy: .public)")
            return
        }
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.05) { [weak self] in
            self?.activate(for: window, generation: generation, attemptsLeft: attemptsLeft - 1)
        }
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
        if closing === mainWindow { model.dashboard.isActive = false }
        guard !hasOpenWindow(excluding: closing) else { return }
        // Defer so AppKit finishes closing before the Dock icon goes away, and check again then:
        // another window may have opened (or been restored) in the meantime.
        DispatchQueue.main.async { [weak self] in
            // By now the closed window reports itself as not visible, so check all of them
            // (the same window may even have been reopened).
            guard let self, !self.hasOpenWindow(excluding: nil) else { return }
            NSApp.setActivationPolicy(.accessory)
            self.updater.installIfIdle()
        }
    }

    /// Whether any of our windows other than `excluded` is open. A minimized window counts:
    /// it lives in the Dock, so the Dock icon must stay.
    private func hasOpenWindow(excluding excluded: NSWindow?) -> Bool {
        [mainWindow, settingsWindow, galleryWindow].compactMap { $0 }.contains {
            $0 !== excluded && ($0.isVisible || $0.isMiniaturized)
        }
    }
}

extension AppDelegate: NSMenuDelegate {
    func menuDidClose(_ menu: NSMenu) {
        guard menu === statusMenuOpen else { return }
        statusMenuOpen = nil
        agentItems = [:]
    }
}
