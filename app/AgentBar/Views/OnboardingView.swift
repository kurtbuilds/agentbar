import SwiftUI

/// First-launch sheet, two steps: choose which detected sources to track, then where to keep
/// the history (SPEC §9.5, §9.6). Nothing is ingested until the last Continue. The rules live in
/// `OnboardingFlow`; this view only renders it.
struct OnboardingView: View {
    @Environment(AppModel.self) private var model
    @State private var flow = OnboardingFlow(iCloudAvailable: false)
    @State private var working = false
    /// Why finishing failed (e.g. the destination became unwritable).
    @State private var failure: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            switch flow.step {
            case .sources: sourcesStep
            case .destination: destinationStep
            }
        }
        .padding(24)
        .frame(width: 520)
        .interactiveDismissDisabled()
        .task {
            flow = OnboardingFlow(iCloudAvailable: model.iCloudAvailable)
            flow.sourcesLoaded(await model.detectSources())
            // Debug: `-AgentBarOnboardingStep destination` opens on step 2 (for screenshots).
            if UserDefaults.standard.string(forKey: "AgentBarOnboardingStep") == "destination" { flow.advance() }
        }
        // Probe each selected destination; a newer selection cancels the older probe.
        .task(id: flow.destination) {
            failure = nil
            guard flow.needsProbe, let destination = flow.destination,
                  let probe = await model.probeDestination(destination)
            else { return }
            flow.received(probe)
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

    // MARK: Step 2: archive destination

    @ViewBuilder private var destinationStep: some View {
        HStack(spacing: 14) {
            Image(systemName: "archivebox")
                .font(.system(size: 28, weight: .medium))
                .foregroundStyle(.tint)
                .frame(width: 40, height: 40)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text("Where should AgentBar keep your history?")
                    .font(.title2.weight(.semibold))
                    .fixedSize(horizontal: false, vertical: true)
                Text("Agents delete old logs. AgentBar backs up the numbers it reads, so your history survives a new Mac and your Macs share one history.")
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }

        DestinationPicker(
            selection: flow.selectedOption, iCloudAvailable: flow.iCloudAvailable, folderPath: flow.folderPath,
            disabled: working
        ) { option in
            if option == .folder {
                guard let path = FolderPanel.choose(startingAt: flow.folderPath) else { return }
                flow.select(.folder, folder: path)
            } else {
                flow.select(option)
            }
        }
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 10))

        destinationState
            .frame(minHeight: 44, alignment: .topLeading)

        HStack {
            Button("Back") { flow.back() }
                .disabled(working)
            Spacer()
            if working {
                ProgressView().controlSize(.small)
                if flow.willRestore {
                    Text("Restoring…").font(.caption).foregroundStyle(.secondary)
                }
            }
            Button("Continue") { finish() }
                .keyboardShortcut(.defaultAction)
                .disabled(!flow.canContinue || working)
        }
    }

    /// Probe progress, an unreachable destination, or the restore offer.
    @ViewBuilder private var destinationState: some View {
        if let failure {
            Label(failure, systemImage: "exclamationmark.triangle")
                .font(.callout)
                .foregroundStyle(.orange)
        } else if flow.needsProbe {
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Looking for an existing archive…").font(.callout).foregroundStyle(.secondary)
            }
        } else if let reason = flow.unavailableReason {
            Label(reason.explanation, systemImage: "exclamationmark.triangle")
                .font(.callout)
                .foregroundStyle(.orange)
        } else if let existing = flow.restoreOffer {
            VStack(alignment: .leading, spacing: 4) {
                Toggle(isOn: $flow.restore) {
                    Text("Restore history (\(existing.summary))")
                        .font(.body.weight(.medium))
                }
                .toggleStyle(.checkbox)
                Text("Found an AgentBar archive from \(existing.machines.map(\.name).formatted(.list(type: .and))). Restoring imports \(existing.events.formatted()) events before this Mac's logs are scanned. Without it, this Mac still backs up there and the history is merged later.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.leading, 20)
            }
        } else if flow.destination == nil {
            Text("Choose where to keep your history to continue.")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
    }

    private func finish() {
        guard let destination = flow.destination else { return }
        working = true
        failure = nil
        Task {
            let ok = await model.completeOnboarding(
                enabled: flow.enabledSources, destination: destination, restore: flow.willRestore)
            if !ok { failure = model.archiveActionError ?? "Couldn't use this destination." }
            working = false
        }
    }
}

#Preview("Onboarding") {
    OnboardingView()
        .environment(AppModel.preview(.firstrun))
}

#Preview("Onboarding – restore") {
    OnboardingView()
        .environment(AppModel.preview(.archiveRestore))
}
