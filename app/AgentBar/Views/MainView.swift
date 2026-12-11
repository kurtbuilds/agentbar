import SwiftUI

/// The main window: sidebar (Overall + enabled sources) and a scrolling detail pane.
struct MainView: View {
    @Environment(AppModel.self) private var model
    @State private var columnVisibility = NavigationSplitViewVisibility.all

    var body: some View {
        @Bindable var model = model
        NavigationSplitView(columnVisibility: $columnVisibility) {
            SidebarView()
                .navigationSplitViewColumnWidth(min: 180, ideal: 210, max: 280)
        } detail: {
            DetailView()
        }
        .navigationTitle(model.title(for: model.selection))
        .navigationSubtitle(subtitle)
        .toolbar {
            ToolbarItem(placement: .navigation) {
                Button {
                    withAnimation {
                        columnVisibility = columnVisibility == .detailOnly ? .all : .detailOnly
                    }
                } label: {
                    Label("Toggle Sidebar", systemImage: "sidebar.left")
                }
                .help("Show or hide the sidebar")
            }
            MainToolbar()
        }
        .sheet(isPresented: $model.showOnboarding) { OnboardingView() }
    }

    /// First event of the selection, from the dashboard snapshot (only if it's for this selection).
    private var since: Date? {
        guard let s = model.dashboard.snapshot, s.key.selection == model.selection else { return nil }
        return s.summary.firstEvent
    }

    /// e.g. "Since May 2026" or "3 sources · since Oct 2025".
    private var subtitle: String {
        let sinceText = since.map { "since " + $0.formatted(.dateTime.month(.abbreviated).year()) }
        var parts: [String] = []
        if model.selection == .overall {
            let n = model.enabledSources.count
            parts.append(n == 1 ? "1 source" : "\(n) sources")
        }
        if let sinceText { parts.append(sinceText) }
        let text = parts.joined(separator: " · ")
        return text.prefix(1).uppercased() + text.dropFirst()
    }
}

struct MainToolbar: ToolbarContent {
    @Environment(AppModel.self) private var model

    var body: some ToolbarContent {
        @Bindable var model = model
        ToolbarItem(placement: .primaryAction) {
            Picker("Unit", selection: $model.unit) {
                Text("$").tag(DisplayUnit.cost)
                Text("Tokens").tag(DisplayUnit.tokens)
            }
            .pickerStyle(.segmented)
            .help("Show estimated API cost or tokens everywhere")
        }
        ToolbarItem(placement: .primaryAction) {
            Menu {
                Picker("Range", selection: $model.range) {
                    ForEach(UsageRange.allCases) { Text($0.title).tag($0) }
                }
                .pickerStyle(.inline)
            } label: {
                Label(model.range.title, systemImage: "calendar")
                    .labelStyle(.titleAndIcon)
            }
            .help("Range for the day-of-week chart and projects")
        }
        ToolbarItem(placement: .primaryAction) {
            Button {
                Task { await model.refresh() }
            } label: {
                if model.isRefreshing {
                    ProgressView().controlSize(.small)
                } else {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
            }
            .disabled(model.isRefreshing)
            .help("Scan logs for new usage")
        }
    }
}

#Preview("Main window") {
    MainView()
        .environment(AppModel.preview())
        .frame(width: 1040, height: 760)
}

#Preview("Main window – Codex") {
    MainView()
        .environment(AppModel.preview(selection: .source(.codex)))
        .frame(width: 1040, height: 760)
}

#Preview("Main window – empty") {
    MainView()
        .environment(AppModel.preview(.empty))
        .frame(width: 1040, height: 760)
}
