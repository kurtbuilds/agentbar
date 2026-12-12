import SwiftUI

enum SettingsTab: String, Sendable {
    case general
    case sources
    case iCloud = "icloud"
    case tokscale
}

struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @AppStorage(SettingsView.tabKey) private var tab = SettingsTab.general

    /// `UserDefaults` key of the selected tab (also settable at launch: `-settingsTab icloud`).
    static let tabKey = "settingsTab"

    var body: some View {
        TabView(selection: $tab) {
            Tab("General", systemImage: "gearshape", value: SettingsTab.general) { GeneralSettings() }
            Tab("Sources", systemImage: "externaldrive.connected.to.line.below", value: SettingsTab.sources) { SourcesSettings() }
            Tab("iCloud", systemImage: "icloud", value: SettingsTab.iCloud) { SyncSettings() }
            Tab("tokscale", systemImage: "chart.bar.xaxis", value: SettingsTab.tokscale) { TokscaleSettings() }
        }
        .frame(width: 560)
        .task {
            model.loginItem.refresh()
            await model.loadSettings()
            await model.reloadSourcesAndBadges()
        }
    }

    /// Opens the Settings window on `tab`.
    @MainActor
    static func open(_ tab: SettingsTab, model: AppModel) {
        UserDefaults.standard.set(tab.rawValue, forKey: tabKey)
        model.openSettings?()
    }
}

// MARK: - General

private struct GeneralSettings: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        Form {
            MenuBarSettings()

            Section {
                Picker("Day starts at", selection: Binding(
                    get: { model.settings.rolloverHour },
                    set: { hour in Task { await model.updateSettings { $0.rolloverHour = hour } } }
                )) {
                    ForEach(0..<24, id: \.self) { hour in
                        Text(Self.hourLabel(hour)).tag(hour)
                    }
                }
            } footer: {
                Text("Usage before this hour counts toward the previous day, so late nights stay together.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Section {
                let loginItem = model.loginItem
                Toggle("Launch at login", isOn: Binding(
                    get: { loginItem.isOn },
                    set: { loginItem.setEnabled($0) }
                ))
                if loginItem.requiresApproval {
                    HStack(alignment: .firstTextBaseline) {
                        Label("Allow AgentBar in Login Items to finish turning this on.", systemImage: "exclamationmark.triangle")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                        Button("Open Login Items…") { loginItem.openSystemSettings() }
                            .controlSize(.small)
                    }
                }
                if let error = loginItem.lastError {
                    Text(error).font(.caption).foregroundStyle(.red)
                }
            }

            Section {
                Toggle("Refresh prices daily", isOn: Binding(
                    get: { model.settings.priceRefreshEnabled },
                    set: { on in Task { await model.updateSettings { $0.priceRefreshEnabled = on } } }
                ))
                LabeledContent("Last refreshed") {
                    if let last = model.settings.lastPriceRefresh {
                        Text(last, format: .relative(presentation: .named))
                    } else {
                        Text("Never")
                    }
                }
                Toggle("Show unpriced-token warnings", isOn: Binding(
                    get: { model.settings.showUnpricedWarnings },
                    set: { on in Task { await model.updateSettings { $0.showUnpricedWarnings = on } } }
                ))
            } header: {
                Text("Pricing")
            } footer: {
                Text("Prices come from a bundled models.dev table, refreshed at most once a day.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(height: 460)
    }

    static func hourLabel(_ hour: Int) -> String {
        let date = Calendar.current.date(from: DateComponents(hour: hour)) ?? .now
        return date.formatted(date: .omitted, time: .shortened)
    }
}

// MARK: - tokscale

private struct TokscaleSettings: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let status = model.tokscale
        Form {
            Section {
                Toggle("Submit usage to tokscale", isOn: Binding(
                    get: { model.settings.tokscaleSubmitEnabled },
                    set: { on in
                        Task {
                            await model.updateSettings { $0.tokscaleSubmitEnabled = on }
                            if on { await model.submitToTokscaleIfDue() }
                        }
                    }
                ))
                LabeledContent("Account") {
                    if status.signedIn {
                        Text(status.username.map { "@\($0)" } ?? "Signed in")
                    } else {
                        Text("Not signed in").foregroundStyle(.secondary)
                    }
                }
                if !status.signedIn {
                    Text("Run `tokscale login` in Terminal. AgentBar uses that sign-in and never stores the token itself.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                LabeledContent("Last submitted") {
                    if let last = status.lastSuccess {
                        Text(last, format: .relative(presentation: .named))
                    } else {
                        Text("Never")
                    }
                }
                if let error = status.lastError {
                    Label(error, systemImage: "exclamationmark.triangle")
                        .font(.caption)
                        .foregroundStyle(.red)
                        .textSelection(.enabled)
                }
                HStack {
                    if model.isSubmittingToTokscale {
                        ProgressView().controlSize(.small)
                    }
                    Spacer()
                    Button("Submit Now") { Task { await model.submitToTokscale() } }
                        .controlSize(.small)
                        .disabled(!status.signedIn || model.isSubmittingToTokscale)
                }
            } footer: {
                Text("""
                    While this is on, AgentBar sends this Mac's daily token and cost totals per tool and \
                    model to tokscale.ai every hour, for your tokscale profile. Prompts, code and project \
                    names are never sent. Other Macs' usage isn't included; each Mac submits its own. \
                    AgentBar submits as tokscale's own device on this Mac, so it replaces what \
                    `tokscale submit` sends rather than adding to it.
                    """)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(height: 360)
        .task { await model.loadTokscaleStatus() }
    }
}

// MARK: - Menu bar

private struct MenuBarSettings: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var model = model
        Section {
            Picker("Ring shows", selection: $model.menuBarIndicator) {
                ForEach(MenuBarIndicator.allCases) { Text($0.title).tag($0) }
            }
            if model.menuBarIndicator == .subscription {
                let quota = model.quota
                let now = model.minute
                QuotaRow(source: .claude, quota: quota.snapshot.claude, now: now,
                         note: QuotaText.claudeNote(quota.snapshot, now: now))
                QuotaRow(source: .codex, quota: quota.snapshot.codex, now: now,
                         note: quota.snapshot.codex == nil && quota.lastChecked != nil
                            ? "No limits in recent Codex logs" : nil)
                HStack {
                    if let checked = quota.lastChecked {
                        Text("Checked \(checked, format: .relative(presentation: .named))")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Check Now") { Task { await quota.check() } }
                        .controlSize(.small)
                        .disabled(quota.isChecking)
                }
            }
        } header: {
            Text("Menu bar")
        } footer: {
            Text(footer)
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    private var footer: String {
        switch model.menuBarIndicator {
        case .activity:
            "How far today's usage is toward a usual day."
        case .subscription:
            "How close your fullest subscription limit is to running out. Claude's limits are checked every 5 minutes using Claude Code's own sign-in, which AgentBar borrows but never stores or refreshes; macOS may ask once to allow it. Codex's come from its local logs."
        }
    }
}

private struct QuotaRow: View {
    let source: SourceID
    let quota: ProviderQuota?
    let now: Date
    let note: String?

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            SourceIcon(source: source)
                .alignmentGuide(.firstTextBaseline) { $0[VerticalAlignment.center] + 4 }
            VStack(alignment: .leading, spacing: 2) {
                Text(source.defaultName).font(.body.weight(.medium))
                let windows = QuotaSnapshot(claude: source == .claude ? quota : nil,
                                            codex: source == .codex ? quota : nil).windows(at: now)
                ForEach(Array(windows.enumerated()), id: \.offset) { _, w in
                    Text(QuotaText.line(w, now: now, includeSource: false))
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
                if let note {
                    Text(note).font(.caption).foregroundStyle(.secondary)
                } else if windows.isEmpty {
                    Text("No data yet").font(.caption).foregroundStyle(.tertiary)
                }
            }
        }
    }
}

// MARK: - Sources

private struct SourcesSettings: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        Form {
            Section {
                ForEach(model.sources) { status in
                    SourceSettingsRow(status: status)
                }
            } footer: {
                Text("Turning a source off stops scanning it and hides it everywhere. Its stored history is kept unless you delete it.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(height: 400)
    }
}

private struct SourceSettingsRow: View {
    @Environment(AppModel.self) private var model
    let status: SourceStatus

    @State private var name = ""
    @State private var confirmDelete = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 10) {
                SourceIcon(source: status.source, enabled: status.detected)
                TextField("Name", text: $name, prompt: Text(status.source.defaultName))
                    .textFieldStyle(.plain)
                    .labelsHidden()
                    .multilineTextAlignment(.leading)
                    .font(.body.weight(.medium))
                    .onSubmit { Task { await model.renameSource(status.source, to: name) } }
                    .help("Rename this source")
                Spacer()
                Toggle("Track", isOn: Binding(
                    get: { status.enabled },
                    set: { on in Task { await model.setSourceEnabled(status.source, on) } }
                ))
                .toggleStyle(.switch)
                .labelsHidden()
                .disabled(!status.detected && !status.enabled)
            }
            SourceDetails(status: status)
                .padding(.leading, 34)
            if !status.enabled && status.storedEvents > 0 {
                HStack {
                    Text("\(status.storedEvents.formatted()) events stored")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button("Delete Stored Data…", role: .destructive) { confirmDelete = true }
                        .controlSize(.small)
                }
                .padding(.leading, 34)
            }
        }
        .padding(.vertical, 4)
        .onAppear { name = status.displayName }
        .onChange(of: status.displayName) { _, new in name = new }
        .confirmationDialog(
            "Delete stored data for \(status.displayName)?",
            isPresented: $confirmDelete
        ) {
            Button("Delete Stored Data", role: .destructive) {
                Task { await model.deleteSourceData(status.source) }
            }
        } message: {
            Text("AgentBar keeps usage even after the tool deletes its logs. Data whose logs have since been deleted can't be recovered.")
        }
    }
}

/// Paths, file count and date range for a source (shared by Settings and onboarding).
struct SourceDetails: View {
    let status: SourceStatus

    var body: some View {
        if status.detected {
            VStack(alignment: .leading, spacing: 2) {
                ForEach(status.paths, id: \.self) { path in
                    Text(path)
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                }
                Text(summary)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        } else {
            Text("Not detected")
                .font(.caption)
                .foregroundStyle(.tertiary)
        }
    }

    private var summary: String {
        var parts = ["\(status.fileCount.formatted()) files"]
        if let first = status.firstEvent, let last = status.lastEvent {
            let style = Date.FormatStyle.dateTime.month(.abbreviated).day().year()
            parts.append("\(first.formatted(style)) – \(last.formatted(style))")
        }
        return parts.joined(separator: " · ")
    }
}

#Preview("Settings") {
    SettingsView()
        .environment(AppModel.preview(.newsource))
}

struct SourceIcon: View {
    let source: SourceID
    var enabled = true

    var body: some View {
        source.brandImage
            .resizable()
            .scaledToFit()
            .frame(width: 14, height: 14)
            .foregroundStyle(.white)
            .frame(width: 24, height: 24)
            .background(enabled ? source.color : Color.secondary.opacity(0.5), in: .rect(cornerRadius: 6))
    }
}
