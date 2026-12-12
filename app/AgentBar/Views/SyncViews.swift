import AppKit
import SwiftUI

// MARK: - Window notices

/// The sync notices for the window, each dismissible until its condition changes.
struct SyncNotices: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let notices = model.notices
        if !notices.isEmpty {
            VStack(spacing: 10) {
                ForEach(notices) { notice in
                    SyncNoticeBanner(notice: notice)
                }
            }
        }
    }
}

private struct SyncNoticeBanner: View {
    @Environment(AppModel.self) private var model
    let notice: SyncNotice

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: symbol)
                .font(.title3)
                .foregroundStyle(tint)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 6) {
                Text(title)
                    .font(.callout.weight(.semibold))
                Text(message)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                actions
                    .controlSize(.small)
            }
            .accessibilityElement(children: .contain)
            Spacer(minLength: 0)
            Button {
                withAnimation { model.dismiss(notice) }
            } label: {
                Image(systemName: "xmark")
            }
            .buttonStyle(.borderless)
            .help("Hide until this changes")
            .accessibilityLabel("Dismiss")
        }
        .padding(14)
        .background(tint.opacity(0.1), in: .rect(cornerRadius: 12))
        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(tint.opacity(0.3)))
    }

    private var symbol: String {
        switch notice {
        case .iCloudUnavailable: "exclamationmark.icloud"
        case .uploadStale: "clock.badge.exclamationmark"
        case .syncOff: "desktopcomputer"
        case .scanGap: "calendar.badge.exclamationmark"
        }
    }

    private var tint: Color {
        switch notice {
        case .iCloudUnavailable, .uploadStale: .orange
        case .syncOff, .scanGap: .yellow
        }
    }

    private var title: String {
        switch notice {
        case .iCloudUnavailable:
            "Can't reach iCloud"
        case .uploadStale(let last):
            "Nothing uploaded to iCloud for \(SyncNotice.days(Date().timeIntervalSince(last))) days"
        case .syncOff:
            "Your history is only on this Mac"
        case .scanGap(let gap):
            "AgentBar hadn't scanned for \(SyncNotice.days(gap.duration)) days"
        }
    }

    private var message: String {
        switch notice {
        case .iCloudUnavailable(let account):
            return "\(account.explanation) New usage is kept on this Mac and uploaded once iCloud is available again."
        case .uploadStale(let last):
            var text = "The last successful upload was on \(last.formatted(date: .long, time: .omitted))."
            if let error = model.sync?.lastError { text += " " + error }
            return text
        case .syncOff:
            return "If this Mac is lost, wiped or replaced, its usage history goes with it. Turn on iCloud sync to keep it and to see your other Macs' usage."
        case .scanGap(let gap):
            let style = Date.FormatStyle.dateTime.month(.abbreviated).day()
            return "AgentBar wasn't running from \(gap.start.formatted(style)) to \(gap.end.formatted(style)). Claude Code deletes transcripts after 30 days by default, so some usage from that time may be missing."
        }
    }

    @ViewBuilder private var actions: some View {
        switch notice {
        case .iCloudUnavailable:
            Button("iCloud Settings…") { SettingsView.open(.iCloud, model: model) }
        case .uploadStale:
            HStack {
                Button("Sync Now") { Task { await model.syncNow() } }
                    .disabled(model.isSyncing)
                Button("iCloud Settings…") { SettingsView.open(.iCloud, model: model) }
                if model.isSyncing { ProgressView().controlSize(.mini) }
            }
        case .syncOff:
            Button("Turn On iCloud Sync") { Task { await model.setSyncEnabled(true) } }
        case .scanGap:
            EmptyView()
        }
    }
}

// MARK: - Settings → iCloud

struct SyncSettings: View {
    @Environment(AppModel.self) private var model
    @State private var confirmOff = false

    var body: some View {
        Form {
            Section {
                Toggle(isOn: Binding(
                    get: { model.syncEnabled },
                    set: { on in
                        if on { Task { await model.setSyncEnabled(true) } } else { confirmOff = true }
                    }
                )) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Sync with iCloud")
                        Text("Keeps hourly totals of your usage in your private iCloud database, so your history survives a new Mac and your Macs share one history. Prompts and output never leave this Mac.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .toggleStyle(.switch)
                .disabled(model.iCloudAccount == .unsupported)
                if model.iCloudAccount == .unsupported || (model.syncEnabled && !model.iCloudAccount.isAvailable) {
                    Label(model.iCloudAccount.explanation, systemImage: "exclamationmark.icloud")
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
            }

            if model.syncEnabled, let status = model.sync {
                statusSection(status)
                macsSection(status)
            }
        }
        .formStyle(.grouped)
        .frame(height: 560)
        .task { await model.reloadSync() }
        .confirmationDialog("Turn off iCloud sync?", isPresented: $confirmOff) {
            Button("Turn Off") { Task { await model.setSyncEnabled(false) } }
        } message: {
            Text("This Mac stops uploading its usage, and your other Macs' usage is removed from it. What's already in iCloud stays there.")
        }
    }

    private func statusSection(_ status: SyncStatus) -> some View {
        Section("Status") {
            LabeledContent("Last upload") { relative(status.lastUpload) }
            LabeledContent("Last download") { relative(status.lastDownload) }
            if status.pendingRollups > 0 {
                LabeledContent("Waiting to upload") {
                    Text(status.pendingRollups == 1 ? "1 hour of usage" : "\(status.pendingRollups.formatted()) hours of usage")
                }
            }
            if let error = model.syncActionError ?? status.lastError {
                Text(error).font(.caption).foregroundStyle(.red)
            }
            HStack {
                if model.isSyncing {
                    ProgressView().controlSize(.small)
                    Text("Syncing…").font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Sync Now") { Task { await model.syncNow() } }
                    .disabled(model.isSyncing || !model.iCloudAccount.isAvailable)
            }
        }
    }

    private func macsSection(_ status: SyncStatus) -> some View {
        Section("Other Macs") {
            if status.otherMacs.isEmpty {
                Text("No other Mac has synced yet.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            ForEach(status.otherMacs) { mac in
                HStack(spacing: 10) {
                    Image(systemName: "laptopcomputer")
                        .foregroundStyle(.secondary)
                        .frame(width: 22)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(mac.name)
                        if let range = mac.rangeText {
                            Text(range).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    Spacer()
                    if let seen = mac.lastSeen {
                        Text("Synced \(seen.formatted(.relative(presentation: .named)))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                .accessibilityElement(children: .combine)
            }
        }
    }

    @ViewBuilder private func relative(_ date: Date?) -> some View {
        if let date {
            Text(date, format: .relative(presentation: .named))
        } else {
            Text("Never")
        }
    }
}

extension SyncedMac {
    /// "May 2026 – Dec 2026".
    var rangeText: String? {
        guard let first = firstDay, let last = lastDay else { return nil }
        let style = Date.FormatStyle.dateTime.month(.abbreviated).year()
        return "\(first.formatted(style)) – \(last.formatted(style))"
    }
}

#Preview("iCloud settings") {
    SyncSettings()
        .environment(AppModel.preview(.syncStale))
        .frame(width: 560)
}

#Preview("Notices") {
    ScrollView {
        SyncNotices().padding()
    }
    .environment(AppModel.preview(.iCloudOff))
    .frame(width: 760, height: 300)
}
