import SwiftUI

/// First-launch sheet, two steps: choose which detected sources to track, then whether to sync
/// with iCloud. Nothing is ingested until the last Continue. The rules live in
/// `OnboardingFlow`; this view only renders it.
struct OnboardingView: View {
    @Environment(AppModel.self) private var model
    @State private var flow = OnboardingFlow(account: .unknown)
    @State private var working = false

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            switch flow.step {
            case .sources: sourcesStep
            case .sync: syncStep
            }
        }
        .padding(24)
        .frame(width: 520)
        .interactiveDismissDisabled()
        .task {
            await model.reloadSync()
            flow = OnboardingFlow(account: model.iCloudAccount)
            flow.sourcesLoaded(await model.detectSources())
            // Debug: `-AgentBarOnboardingStep sync` opens on step 2 (for screenshots).
            if UserDefaults.standard.string(forKey: "AgentBarOnboardingStep") == "sync" { flow.advance() }
        }
    }

    // MARK: Step 1: sources

    @ViewBuilder private var sourcesStep: some View {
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
            if flow.loadingSources {
                ProgressView("Looking for agent logs…")
                    .frame(maxWidth: .infinity, minHeight: 160)
            } else {
                ForEach(Array(flow.detected.enumerated()), id: \.element.id) { index, status in
                    if index > 0 { Divider().padding(.leading, 48) }
                    row(status)
                }
            }
        }
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 10))

        if !flow.loadingSources && !flow.detected.contains(where: \.detected) {
            Label("No agent logs were found. You can turn sources on later in Settings.", systemImage: "info.circle")
                .font(.callout)
                .foregroundStyle(.secondary)
        }

        HStack {
            Text("You can change this anytime in Settings.")
                .font(.caption)
                .foregroundStyle(.secondary)
            Spacer()
            Button("Continue") { flow.advance() }
                .keyboardShortcut(.defaultAction)
                .disabled(!flow.canContinue)
        }
    }

    private func row(_ status: SourceStatus) -> some View {
        HStack(alignment: .center, spacing: 12) {
            SourceIcon(source: status.source, enabled: status.detected)
            VStack(alignment: .leading, spacing: 2) {
                Text(status.displayName)
                    .font(.body.weight(.medium))
                    .foregroundStyle(status.detected ? .primary : .secondary)
                Text(rowCaption(status))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Toggle(status.displayName, isOn: Binding(
                get: { flow.choices[status.source] ?? false },
                set: { flow.choices[status.source] = $0 }
            ))
            .toggleStyle(.switch)
            .labelsHidden()
            .disabled(!status.detected)
        }
        .padding(12)
        .opacity(status.detected ? 1 : 0.6)
    }

    /// What the user needs to decide: is the agent here, and how much history does it have.
    /// Log locations and file counts live in Settings.
    private func rowCaption(_ status: SourceStatus) -> String {
        guard status.detected else { return "Not found on this Mac" }
        guard let first = status.firstEvent else { return "Found on this Mac" }
        return "History since \(first.formatted(.dateTime.month(.abbreviated).day().year()))"
    }

    // MARK: Step 2: iCloud sync

    @ViewBuilder private var syncStep: some View {
        HStack(spacing: 14) {
            Image(systemName: "icloud")
                .font(.system(size: 28, weight: .medium))
                .foregroundStyle(.tint)
                .frame(width: 40, height: 40)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text("Keep your history in iCloud?")
                    .font(.title2.weight(.semibold))
                    .fixedSize(horizontal: false, vertical: true)
                Text("Agents delete old logs. AgentBar can keep hourly totals of the usage it reads in your private iCloud database, so your history survives a new Mac and your Macs share one history.")
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }

        VStack(alignment: .leading, spacing: 6) {
            Toggle(isOn: $flow.sync) {
                Text("Sync with iCloud").font(.body.weight(.medium))
            }
            .toggleStyle(.switch)
            .disabled(!OnboardingFlow.canSync(flow.account) || working)
            Text(syncCaption)
                .font(.caption)
                .foregroundStyle(OnboardingFlow.canSync(flow.account) ? Color.secondary : Color.orange)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 10))

        HStack {
            Button("Back") { flow.back() }
                .disabled(working)
            Spacer()
            if working { ProgressView().controlSize(.small) }
            Button("Continue") { finish() }
                .keyboardShortcut(.defaultAction)
                .disabled(!flow.canContinue || working)
        }
    }

    private var syncCaption: String {
        guard OnboardingFlow.canSync(flow.account) else { return flow.account.explanation }
        return flow.sync
            ? "Usage your other Macs already synced shows up here too. Prompts and output never leave this Mac."
            : "Your history stays only on this Mac. You can turn on iCloud sync later in Settings."
    }

    private func finish() {
        working = true
        Task {
            await model.completeOnboarding(enabled: flow.enabledSources, sync: flow.sync)
            working = false
        }
    }
}

#Preview("Onboarding") {
    OnboardingView()
        .environment(AppModel.preview(.firstrun))
}

#Preview("Onboarding – signed out of iCloud") {
    OnboardingView()
        .environment(AppModel.preview(.iCloudOff))
}
