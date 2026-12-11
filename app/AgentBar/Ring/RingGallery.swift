import SwiftUI

/// SwiftUI wrapper around the Core Graphics ring.
struct RingView: View {
    var fill: Double
    var diameter: CGFloat
    var style: RingStyle = .activity

    var body: some View {
        Image(nsImage: RingRenderer.image(fill: fill, diameter: diameter, padding: 0, style: style))
            .accessibilityLabel("\(Int((fill * 100).rounded())) percent of baseline")
    }
}

/// Debug gallery of ring states. Open it with the launch argument `-AgentBarRingGallery YES`.
struct RingGallery: View {
    static let fills: [Double] = [0, 0.37, 1.0, 1.6, 2.4]

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            row(diameter: 16, label: "Menu bar (16pt)")
            row(diameter: 64, label: "64pt")
            row(diameter: 120, label: "120pt")
        }
        .padding(24)
        .fixedSize()
    }

    private func row(diameter: CGFloat, label: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(label).font(.headline)
            HStack(alignment: .bottom, spacing: 24) {
                ForEach(Self.fills, id: \.self) { fill in
                    VStack(spacing: 6) {
                        RingView(fill: fill, diameter: diameter)
                        Text("\(Int(fill * 100))%")
                            .font(.caption)
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    }
                    .frame(minWidth: max(diameter, 48))
                }
            }
        }
    }
}

#Preview("Ring gallery") {
    RingGallery()
}
