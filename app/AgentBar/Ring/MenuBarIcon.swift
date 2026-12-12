import AppKit

/// The status item's icon: a monochrome template ring, so the system tints it black or white
/// like other menu bar icons.
///
/// It shows one thing: how far today's usage is toward a usual day.
/// - A faint full circle (the track) with a solid arc from 12 o'clock, clockwise, for 0–100%.
/// - At 100% the ring is closed.
/// - Over 100% the ring stays closed and a solid dot appears in the middle.
/// In subscription mode the same ring shows the fullest quota window, and the dot means that
/// window's limit was reached.
/// Exact numbers are in the tooltip. The in-app rings keep the colored, lapping `RingRenderer`.
enum MenuBarIcon {
    static let trackAlpha: CGFloat = 0.3

    static func image(fill rawFill: Double, dot: Bool? = nil, diameter: CGFloat = 16, padding: CGFloat = 1) -> NSImage {
        let fill = rawFill.isFinite ? max(0, rawFill) : 0
        let dot = dot ?? (fill > 1.005)
        let side = diameter + padding * 2
        let image = NSImage(size: NSSize(width: side, height: side), flipped: false) { rect in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }
            draw(in: ctx, rect: rect.insetBy(dx: padding, dy: padding), fill: fill, dot: dot)
            return true
        }
        image.isTemplate = true
        return image
    }

    private static func draw(in ctx: CGContext, rect: CGRect, fill: Double, dot showDot: Bool) {
        let diameter = min(rect.width, rect.height)
        let lw = max(1.5, diameter * 0.16)
        let center = CGPoint(x: rect.midX, y: rect.midY)
        let radius = (diameter - lw) / 2

        ctx.setLineWidth(lw)
        ctx.setLineCap(.round)

        // Track.
        ctx.setStrokeColor(CGColor(gray: 0, alpha: trackAlpha))
        ctx.addArc(center: center, radius: radius, startAngle: 0, endAngle: .pi * 2, clockwise: false)
        ctx.strokePath()

        ctx.setStrokeColor(CGColor(gray: 0, alpha: 1))
        if fill >= 1 {
            ctx.addArc(center: center, radius: radius, startAngle: 0, endAngle: .pi * 2, clockwise: false)
            ctx.strokePath()
        } else if fill > 0.005 {
            let start = CGFloat.pi / 2
            ctx.addArc(center: center, radius: radius, startAngle: start,
                       endAngle: start - CGFloat(fill) * 2 * .pi, clockwise: true)
            ctx.strokePath()
        }

        if showDot {
            let dot = diameter * 0.28
            ctx.setFillColor(CGColor(gray: 0, alpha: 1))
            ctx.fillEllipse(in: CGRect(x: center.x - dot / 2, y: center.y - dot / 2, width: dot, height: dot))
        }
    }
}

extension MenuBarIcon {
    /// The subscription-mode icon: the fullest window's share, with the dot once a limit is hit.
    static func quotaImage(_ fullest: QuotaWindow?) -> NSImage {
        let fill = fullest?.fraction ?? 0
        return image(fill: min(fill, 1), dot: fill >= 0.995)
    }
}
