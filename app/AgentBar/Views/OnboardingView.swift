import SwiftUI

/// First-launch sheet: choose which detected sources to track. Nothing is ingested until Continue.
struct OnboardingView: View {
    @Environment(AppModel.self) private var model
    @State private var detected: [SourceStatus] = []
    @State private var choices: [SourceID: Bool] = [:]
    @State private var loading = true
    @State private var working = false

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            HStack(spacing: 14) {
                RingView(fill: 0.72, diameter: 40)
                    .accessibilityHidden(true)  // decorative
                VStack(alignment: .leading, spacing: 3) {
                    Text("Welcome to AgentBar")
                        .font(.title2.weight(.semibold))
                    Text("Choose which coding agents to track. AgentBar reads their local logs only. It stores numbers, never prompts or output.")
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            VStack(spacing: 0) {
                if loading {
                    ProgressView("Looking for agent logs…")
                        .frame(maxWidth: .infinity, minHeight: 160)
                } else {
                    ForEach(Array(detected.enumerated()), id: \.element.id) { index, status in
                        if index > 0 { Divider().padding(.leading, 48) }
                        row(status)
                    }
                }
            }
            .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 10))

            if !loading && !detected.contains(where: \.detected) {
                Label("No agent logs were found. You can turn sources on later in Settings.", systemImage: "info.circle")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }

            HStack {
                Text("You can change this anytime in Settings.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                if working { ProgressView().controlSize(.small) }
                Button("Continue") {
                    working = true
                    Task {
                        var all = choices
                        for s in detected where !s.detected { all[s.source] = false }
                        await model.completeOnboarding(enabled: all)
                        working = false
                    }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(loading || working)
            }
        }
        .padding(24)
        .frame(width: 520)
        .interactiveDismissDisabled()
        .task {
            detected = await model.detectSources()
            choices = Dictionary(uniqueKeysWithValues: detected.map { ($0.source, $0.detected) })
            loading = false
        }
    }

    private func row(_ status: SourceStatus) -> some View {
        HStack(alignment: .top, spacing: 12) {
            SourceIcon(source: status.source, enabled: status.detected)
            VStack(alignment: .leading, spacing: 4) {
                Text(status.displayName)
                    .font(.body.weight(.medium))
                    .foregroundStyle(status.detected ? .primary : .secondary)
                SourceDetails(status: status)
            }
            Spacer()
            Toggle(status.displayName, isOn: Binding(
                get: { choices[status.source] ?? false },
                set: { choices[status.source] = $0 }
            ))
            .toggleStyle(.switch)
            .labelsHidden()
            .disabled(!status.detected)
        }
        .padding(12)
        .opacity(status.detected ? 1 : 0.6)
    }
}

#Preview("Onboarding") {
    OnboardingView()
        .environment(AppModel.preview(.firstrun))
}
