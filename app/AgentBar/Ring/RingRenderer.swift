import AppKit

/// An sRGB color as plain numbers, so ring styles are trivially `Sendable`.
struct RGBA: Sendable, Hashable {
    var r: Double, g: Double, b: Double, a: Double = 1

    func mix(_ other: RGBA, _ t: Double) -> RGBA {
        RGBA(r: r + (other.r - r) * t, g: g + (other.g - g) * t, b: b + (other.b - b) * t, a: a + (other.a - a) * t)
    }

    /// Multiplies the color channels, keeping alpha.
    func shaded(_ factor: Double) -> RGBA { RGBA(r: r * factor, g: g * factor, b: b * factor, a: a) }

    func alpha(_ a: Double) -> RGBA { RGBA(r: r, g: g, b: b, a: a) }

    var cgColor: CGColor { CGColor(srgbRed: r, green: g, blue: b, alpha: a) }
}

/// Colors of the Activity-style ring.
struct RingStyle: Sendable, Hashable {
    /// Color at the start of the arc (12 o'clock).
    var start: RGBA
    /// Color at the leading end of the arc.
    var end: RGBA
    var trackOpacity: Double = 0.3
    /// Brightness multiplier for the start of each additional lap.
    var lapShade: Double = 0.62

    /// Apple Watch "Move"-like red-to-pink.
    static let activity = RingStyle(
        start: RGBA(r: 0.92, g: 0.05, b: 0.26),
        end: RGBA(r: 1.00, g: 0.33, b: 0.60))
}

/// Draws the ring with Core Graphics. Used for the status item (about 16pt) and at larger sizes
/// in the app (the Today card and the debug gallery).
enum RingRenderer {
    /// A resolution-independent image; it's redrawn for each backing scale, so it's crisp at @2x.
    static func image(fill: Double, diameter: CGFloat = 16, padding: CGFloat = 1, style: RingStyle = .activity) -> NSImage {
        let side = diameter + padding * 2
        let image = NSImage(size: NSSize(width: side, height: side), flipped: false) { rect in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }
            draw(in: ctx, rect: rect.insetBy(dx: padding, dy: padding), fill: fill, style: style)
            return true
        }
        image.isTemplate = false
        return image
    }

    /// Line width proportional to the ring size (about 3.2pt at 16pt).
    static func lineWidth(for diameter: CGFloat) -> CGFloat { max(1.5, diameter * 0.2) }

    static func draw(in ctx: CGContext, rect: CGRect, fill rawFill: Double, style: RingStyle) {
        let fill = rawFill.isFinite ? max(0, rawFill) : 0
        let diameter = min(rect.width, rect.height)
        let lw = lineWidth(for: diameter)
        let center = CGPoint(x: rect.midX, y: rect.midY)
        let radius = (diameter - lw) / 2

        ctx.saveGState()
        defer { ctx.restoreGState() }
        ctx.setLineWidth(lw)

        // Track.
        ctx.setStrokeColor(style.end.alpha(style.trackOpacity).cgColor)
        ctx.addArc(center: center, radius: radius, startAngle: 0, endAngle: .pi * 2, clockwise: false)
        ctx.strokePath()

        guard fill > 0.0005 else { return }

        let laps = lapGeometry(fill)
        let deviceScale = ctx.userSpaceToDeviceSpaceTransform.a
        // Each extra lap is drawn over the previous one, starting darker and brightening to the
        // same end color, with its end cap casting a shadow forward. Only the top two laps are
        // visible, so only they are drawn: a full lap beneath, then the final (partial) lap.
        if laps.completed >= 1 {
            let start = laps.completed == 1 ? style.start : style.start.shaded(style.lapShade)
            drawArc(ctx, center: center, radius: radius, lineWidth: lw, span: 1, from: start, to: style.end)
            drawEndCapShadow(ctx, center: center, radius: radius, lineWidth: lw, at: laps.final, deviceScale: deviceScale)
        }
        let finalStart = laps.completed == 0 ? style.start : style.start.shaded(style.lapShade)
        drawArc(ctx, center: center, radius: radius, lineWidth: lw, span: laps.final, from: finalStart, to: style.end)
    }

    /// Splits a fill into fully completed laps beneath the top one and the top lap's span
    /// (0, 1]. 2.4 → (2, 0.4); 2.0 → (1, 1.0); 0.3 → (0, 0.3). Any number of laps draws as the
    /// final lap's position, so 12.25 shows a quarter lap over a full one, not a full ring.
    static func lapGeometry(_ fill: Double) -> (completed: Int, final: Double) {
        let f = min(fill.isFinite ? max(fill, 0) : 0, GaugeState.maxFill)
        guard f > 0 else { return (0, 0) }
        var whole = f.rounded(.down)
        var final = f - whole
        if final < 0.0005 {
            whole -= 1
            final = 1
        }
        return (Int(whole), final)
    }

    /// Angle (radians, CG's counter-clockwise convention) of a progress value, starting at 12 o'clock
    /// and going clockwise.
    private static func angle(_ progress: Double) -> CGFloat { .pi / 2 - CGFloat(progress) * 2 * .pi }

    private static func point(_ center: CGPoint, _ radius: CGFloat, _ progress: Double) -> CGPoint {
        let a = angle(progress)
        return CGPoint(x: center.x + cos(a) * radius, y: center.y + sin(a) * radius)
    }

    /// A gradient arc built from short butt-capped segments, with round caps at both ends.
    private static func drawArc(
        _ ctx: CGContext, center: CGPoint, radius: CGFloat, lineWidth: CGFloat, span: Double,
        from: RGBA, to: RGBA
    ) {
        let segments = max(4, Int(180 * span))
        ctx.setLineCap(.butt)
        for i in 0..<segments {
            let p0 = span * Double(i) / Double(segments)
            // Overlap slightly so anti-aliased seams don't show.
            let p1 = min(span, span * Double(i + 1) / Double(segments) + 0.002)
            let t = (Double(i) + 0.5) / Double(segments)
            ctx.setStrokeColor(from.mix(to, t).cgColor)
            ctx.addArc(center: center, radius: radius, startAngle: angle(p0), endAngle: angle(p1), clockwise: true)
            ctx.strokePath()
        }
        let capRadius = lineWidth / 2
        ctx.setFillColor(from.cgColor)
        ctx.fillEllipse(in: CGRect(origin: point(center, radius, 0), size: .zero).insetBy(dx: -capRadius, dy: -capRadius))
        ctx.setFillColor(to.cgColor)
        ctx.fillEllipse(in: CGRect(origin: point(center, radius, span), size: .zero).insetBy(dx: -capRadius, dy: -capRadius))
    }

    /// The shadow the leading end of an overlapping lap casts onto the lap beneath, like Activity.
    private static func drawEndCapShadow(
        _ ctx: CGContext, center: CGPoint, radius: CGFloat, lineWidth: CGFloat, at progress: Double, deviceScale: CGFloat
    ) {
        let capRadius = lineWidth / 2
        let p = point(center, radius, progress)
        // Unit tangent in the direction of travel (clockwise).
        let a = angle(progress)
        let tangent = CGPoint(x: sin(a), y: -cos(a))

        ctx.saveGState()
        // Keep the shadow on the ring itself.
        ctx.addArc(center: center, radius: radius + capRadius, startAngle: 0, endAngle: .pi * 2, clockwise: false)
        ctx.addArc(center: center, radius: radius - capRadius, startAngle: 0, endAngle: .pi * 2, clockwise: false)
        ctx.clip(using: .evenOdd)
        // Shadow offsets and blur are in device space.
        let offset = CGSize(width: tangent.x * lineWidth * 0.3 * deviceScale, height: tangent.y * lineWidth * 0.3 * deviceScale)
        ctx.setShadow(offset: offset, blur: lineWidth * 0.5 * deviceScale, color: CGColor(gray: 0, alpha: 0.9))
        ctx.setFillColor(CGColor(gray: 0, alpha: 1))
        ctx.fillEllipse(in: CGRect(origin: p, size: .zero).insetBy(dx: -capRadius, dy: -capRadius))
        ctx.restoreGState()
    }
}
