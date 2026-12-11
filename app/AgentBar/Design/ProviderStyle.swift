import AppKit
import SwiftUI

/// The single place that defines how each provider looks.
extension SourceID {
    /// Provider accent color. Tuned to read on both light and dark backgrounds.
    var color: Color { Color(nsColor: nsColor) }

    var nsColor: NSColor {
        switch self {
        // Warm orange.
        case .claude: NSColor(srgbRed: 0.85, green: 0.47, blue: 0.30, alpha: 1)
        // Neutral teal.
        case .codex: NSColor(srgbRed: 0.24, green: 0.60, blue: 0.58, alpha: 1)
        // Blue.
        case .antigravity: NSColor(srgbRed: 0.27, green: 0.50, blue: 0.96, alpha: 1)
        }
    }

    /// SF Symbol used in the sidebar, settings and onboarding.
    var symbol: String {
        switch self {
        case .claude: "sparkle"
        case .codex: "terminal"
        case .antigravity: "atom"
        }
    }
}

enum AppStyle {
    static let overallSymbol = "square.stack.3d.up"
}
