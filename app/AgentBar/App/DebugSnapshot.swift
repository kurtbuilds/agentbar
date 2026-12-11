#if DEBUG
import AppKit

/// Debug builds only: `-AgentBarSnapshot /path/name.png [-AgentBarSnapshotDelay 3]` renders the
/// app's open windows to PNGs after a delay (no Screen Recording permission needed). The first
/// window goes to the given path; others get `-2`, `-3`, … suffixes.
@MainActor
enum DebugSnapshot {
    static func scheduleIfRequested(windows: @escaping @MainActor () -> [NSWindow]) {
        let defaults = UserDefaults.standard
        guard let path = defaults.string(forKey: "AgentBarSnapshot") else { return }
        let delay = defaults.double(forKey: "AgentBarSnapshotDelay")
        Task {
            try? await Task.sleep(for: .seconds(delay > 0 ? delay : 3))
            let base = URL(fileURLWithPath: path)
            for (i, window) in windows().enumerated() {
                let url = i == 0 ? base : base.deletingPathExtension()
                    .appendingPathExtension("\(i + 1)").appendingPathExtension("png")
                write(window, to: url)
            }
        }
    }

    private static func write(_ window: NSWindow, to url: URL) {
        // The theme frame includes the titlebar and toolbar.
        guard let view = window.contentView?.superview ?? window.contentView,
              let rep = view.bitmapImageRepForCachingDisplay(in: view.bounds)
        else { return }
        view.cacheDisplay(in: view.bounds, to: rep)
        try? rep.representation(using: .png, properties: [:])?.write(to: url)
    }
}
#endif
