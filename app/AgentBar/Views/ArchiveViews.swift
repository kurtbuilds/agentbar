import AppKit
import SwiftUI

// MARK: - Destination picker (onboarding and Settings → Archive)

/// Radio-style list of archive destinations. Selecting "Choose a folder…" is reported like any
/// other option; the caller runs the open panel.
struct DestinationPicker: View {
    let selection: DestinationOption?
    let iCloudAvailable: Bool
    let folderPath: String?
    var disabled = false
    let onSelect: (DestinationOption) -> Void

    var body: some View {
        VStack(spacing: 0) {
            ForEach(Array(DestinationOption.allCases.enumerated()), id: \.element) { index, option in
                if index > 0 { Divider().padding(.leading, 66) }
                row(option)
            }
        }
    }

    private func row(_ option: DestinationOption) -> some View {
        let enabled = option.isEnabled(iCloudAvailable: iCloudAvailable) && !disabled
        let selected = selection == option
        let detail = option.detail(iCloudAvailable: iCloudAvailable, folderPath: folderPath)
        return Button {
            onSelect(option)
        } label: {
            HStack(alignment: .center, spacing: 12) {
                Image(systemName: selected ? "largecircle.fill.circle" : "circle")
                    .foregroundStyle(selected ? Color.accentColor : .secondary)
                    .font(.body)
                Image(systemName: option.symbol)
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(enabled ? Color.accentColor : .secondary)
                    .frame(width: 24)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(option.title).font(.body.weight(.medium))
                        if option == .iCloudDrive && iCloudAvailable {
                            Text("Recommended")
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 1)
                                .background(.tint.opacity(0.15), in: .capsule)
                                .foregroundStyle(.tint)
                        }
                    }
                    Text(detail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .multilineTextAlignment(.leading)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .contentShape(.rect)
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
        .opacity(option.isEnabled(iCloudAvailable: iCloudAvailable) ? 1 : 0.55)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(option == .iCloudDrive && iCloudAvailable ? "iCloud Drive, recommended" : option.title)
        .accessibilityValue(detail)
        .accessibilityAddTraits(selected ? [.isButton, .isSelected] : .isButton)
    }
}

/// The folder open panel. Picking a folder doesn't write to it; the core does on the next push.
@MainActor
enum FolderPanel {
    static func choose(startingAt path: String?) -> String? {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.canCreateDirectories = true
        panel.prompt = "Choose"
        panel.message = "Choose where AgentBar keeps its archive. It creates an AgentBar folder inside."
        if let path { panel.directoryURL = URL(fileURLWithPath: path, isDirectory: true) }
        return panel.runModal() == .OK ? panel.url?.path : nil
    }
}

/// Reveals an archive location in Finder: the folder itself if it exists, else its nearest
/// existing parent. Read-only.
@MainActor
func revealInFinder(_ path: String) {
    let fm = FileManager.default
    var url = URL(fileURLWithPath: path, isDirectory: true)
    if fm.fileExists(atPath: url.path) {
        NSWorkspace.shared.activateFileViewerSelecting([url])
        return
    }
    while url.pathComponents.count > 1 && !fm.fileExists(atPath: url.path) {
        url.deleteLastPathComponent()
    }
    NSWorkspace.shared.open(url)
}

extension ExistingArchive {
    /// "2 Macs, since May 2026".
    var summary: String {
        var parts = [machines.count == 1 ? "1 Mac" : "\(machines.count) Macs"]
        if let first = firstDay { parts.append("since " + first.formatted(.dateTime.month(.wide).year())) }
        return parts.joined(separator: ", ")
    }
}

extension ArchiveMachine {
    /// "May 2026 – Dec 2026".
    var rangeText: String? {
        guard let first = firstDay, let last = lastDay else { return nil }
        let style = Date.FormatStyle.dateTime.month(.abbreviated).year()
        return "\(first.formatted(style)) – \(last.formatted(style))"
    }
}

// MARK: - Window notices

/// The archive notices for the window (SPEC §9.6), each dismissible until its condition changes.
struct ArchiveNotices: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let notices = model.notices
        if !notices.isEmpty {
            VStack(spacing: 10) {
                ForEach(notices) { notice in
                    ArchiveNoticeBanner(notice: notice)
                }
            }
        }
    }
}

private struct ArchiveNoticeBanner: View {
    @Environment(AppModel.self) private var model
    let notice: ArchiveNotice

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

    private var destinationTitle: String { model.archive?.destination.title ?? "the archive" }

    private var symbol: String {
        switch notice {
        case .destinationUnavailable(.iCloudDrive, _): "exclamationmark.icloud"
        case .destinationUnavailable: "externaldrive.badge.exclamationmark"
        case .backupStale: "clock.badge.exclamationmark"
        case .localOnly: "desktopcomputer"
        case .scanGap: "calendar.badge.exclamationmark"
        }
    }

    private var tint: Color {
        switch notice {
        case .destinationUnavailable, .backupStale: .orange
        case .localOnly, .scanGap: .yellow
        }
    }

    private var title: String {
        switch notice {
        case .destinationUnavailable(let destination, _):
            "Can't reach \(destination.title)"
        case .backupStale(let lastPush):
            "No backup for \(ArchiveNotice.days(Date().timeIntervalSince(lastPush))) days"
        case .localOnly:
            "Your history is only on this Mac"
        case .scanGap(let gap):
            "AgentBar hadn't scanned for \(ArchiveNotice.days(gap.duration)) days"
        }
    }

    private var message: String {
        switch notice {
        case .destinationUnavailable(let destination, let reason):
            return "\(reason.explanation) New usage is kept on this Mac and backed up once \(destination.title) is reachable again."
        case .backupStale(let lastPush):
            var text = "The last successful backup to \(destinationTitle) was on \(lastPush.formatted(date: .long, time: .omitted))."
            if let error = model.archive?.lastError { text += " " + error }
            return text
        case .localOnly:
            return "If this Mac is lost, wiped or replaced, its usage history goes with it. Back up to iCloud Drive or a folder to keep it."
        case .scanGap(let gap):
            let style = Date.FormatStyle.dateTime.month(.abbreviated).day()
            return "AgentBar wasn't running from \(gap.start.formatted(style)) to \(gap.end.formatted(style)). Claude Code deletes transcripts after 30 days by default, so some usage from that time may be missing."
        }
    }

    @ViewBuilder private var actions: some View {
        switch notice {
        case .destinationUnavailable:
            Button("Archive Settings…") { SettingsView.open(.archive, model: model) }
        case .backupStale:
            HStack {
                Button("Back Up Now") { Task { await model.backUpNow() } }
                    .disabled(model.archiveActivity != nil)
                Button("Archive Settings…") { SettingsView.open(.archive, model: model) }
                if model.archiveActivity == .backingUp { ProgressView().controlSize(.mini) }
            }
        case .localOnly:
            Button("Choose a Destination…") { SettingsView.open(.archive, model: model) }
        case .scanGap:
            EmptyView()
        }
    }
}

// MARK: - Settings → Archive

struct ArchiveSettings: View {
    @Environment(AppModel.self) private var model
    @State private var pending: ArchiveDestination?
    @State private var folderPath: String?

    var body: some View {
        let status = model.archive
        Form {
            Section {
                DestinationPicker(
                    selection: status.flatMap { DestinationOption($0.destination) },
                    iCloudAvailable: model.iCloudAvailable,
                    folderPath: folderPath,
                    disabled: model.archiveActivity != nil || status == nil,
                    onSelect: choose)
                .padding(.horizontal, -10)
            } header: {
                Text("Keep history in")
            } footer: {
                Text("Changing the destination copies the existing archive files to the new place first. An archive already there is merged with this one.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            if let status, status.destination != .thisMacOnly {
                statusSection(status)
                machinesSection(status)
            }
        }
        .formStyle(.grouped)
        .frame(height: 680)
        .task { await model.reloadArchive() }
        .onChange(of: model.archive?.destination, initial: true) { _, destination in
            if case .folder(let path) = destination { folderPath = path }
        }
        .confirmationDialog(
            pending.map(confirmTitle) ?? "",
            isPresented: Binding(get: { pending != nil }, set: { if !$0 { pending = nil } })
        ) {
            if let pending {
                Button(pending == .thisMacOnly ? "Keep Only on This Mac" : "Move Archive") {
                    Task { await model.setArchiveDestination(pending) }
                }
            }
        } message: {
            if let pending { Text(confirmMessage(pending)) }
        }
    }

    private func statusSection(_ status: ArchiveStatus) -> some View {
        Section("Status") {
            if let location = status.location {
                LabeledContent("Location") {
                    HStack(spacing: 8) {
                        Text(status.destination == .iCloudDrive ? "iCloud Drive › AgentBar" : Fmt.abbreviatingHome(location))
                            .help(location)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                        Button("Show in Finder") { revealInFinder(location) }
                            .controlSize(.small)
                    }
                }
            }
            LabeledContent("Last backup") {
                if let last = status.lastPush {
                    Text(last, format: .relative(presentation: .named))
                } else {
                    Text("Never")
                }
            }
            if let reason = status.effectiveAvailability(iCloudAvailable: model.iCloudAvailable).unavailableReason {
                Label(reason.explanation, systemImage: "exclamationmark.triangle")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            if let error = model.archiveActionError ?? status.lastError {
                Text(error).font(.caption).foregroundStyle(.red)
            }
            if status.filesNotDownloaded > 0 {
                Label(ArchiveStatus.stillDownloadingText(status.filesNotDownloaded), systemImage: "icloud.and.arrow.down")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if status.filesAwaitingCopy > 0 {
                Label(
                    ArchiveStatus.stillDownloadingText(status.filesAwaitingCopy)
                        + " AgentBar copies them here once they arrive; the old archive is left as it is.",
                    systemImage: "icloud.and.arrow.down"
                )
                .font(.caption)
                .foregroundStyle(.orange)
            }
            HStack {
                if let activity = model.archiveActivity {
                    ProgressView().controlSize(.small)
                    Text(activityText(activity)).font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Back Up Now") { Task { await model.backUpNow() } }
                    .disabled(model.archiveActivity != nil
                        || !status.effectiveAvailability(iCloudAvailable: model.iCloudAvailable).isAvailable)
            }
        }
    }

    private func machinesSection(_ status: ArchiveStatus) -> some View {
        Section("Macs in the archive") {
            if status.machines.isEmpty {
                Text("No Mac has backed up here yet.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            ForEach(status.machines) { machine in
                HStack(spacing: 10) {
                    Image(systemName: "laptopcomputer")
                        .foregroundStyle(.secondary)
                        .frame(width: 22)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(machine.isThisMac ? "\(machine.name) (this Mac)" : machine.name)
                        if let range = machine.rangeText {
                            Text(range).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    Spacer()
                    if let last = machine.lastPush {
                        Text("Backed up \(last.formatted(.relative(presentation: .named)))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                .accessibilityElement(children: .combine)
            }
        }
    }

    private func choose(_ option: DestinationOption) {
        let next: ArchiveDestination
        switch option {
        case .iCloudDrive: next = .iCloudDrive
        case .thisMacOnly: next = .thisMacOnly
        case .folder:
            guard let path = FolderPanel.choose(startingAt: folderPath) else { return }
            folderPath = path
            next = .folder(path: path)
        }
        guard next != model.archive?.destination else { return }
        pending = next
    }

    private func confirmTitle(_ destination: ArchiveDestination) -> String {
        destination == .thisMacOnly ? "Stop backing up?" : "Move the archive to \(destination.title)?"
    }

    private func confirmMessage(_ destination: ArchiveDestination) -> String {
        let current = model.archive?.destination.title ?? "the current destination"
        if destination == .thisMacOnly {
            return "History will be kept only on this Mac. The archive in \(current) stays where it is but stops updating."
        }
        if model.archive?.destination == .thisMacOnly {
            return "AgentBar backs up this Mac's history to \(destination.title). An archive already there is merged."
        }
        var message = "AgentBar copies the existing archive files from \(current) to \(destination.title) first, then backs up there."
        if model.archive?.destination == .iCloudDrive, let waiting = model.archive?.filesNotDownloaded, waiting > 0 {
            message += "\n\n" + ArchiveStatus.stillDownloadingText(waiting)
                + " AgentBar waits up to a minute for them. Any that haven't arrived are copied later, and nothing is removed from iCloud Drive."
        }
        return message
    }

    private func activityText(_ activity: ArchiveActivity) -> String {
        switch activity {
        case .switching:
            if let n = model.archiveDownloadsRemaining, n > 0 {
                n == 1 ? "Downloading 1 file from iCloud…" : "Downloading \(n) files from iCloud…"
            } else {
                "Copying archive…"
            }
        case .backingUp: "Backing up…"
        case .restoring: "Restoring…"
        }
    }
}

#Preview("Archive settings") {
    ArchiveSettings()
        .environment(AppModel.preview(.archiveStale))
        .frame(width: 560)
}

#Preview("Notices") {
    ScrollView {
        ArchiveNotices().padding()
    }
    .environment(AppModel.preview(.archiveUnavailable))
    .frame(width: 760, height: 300)
}
