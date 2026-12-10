import SwiftUI

/// The main window: sidebar (Overall + enabled sources) and a scrolling detail pane.
struct MainView: View {
    @Environment(AppModel.self) private var model
    @State private var columnVisibility = NavigationSplitViewVisibility.all
    @State private var since: Date?

    var body: some View {
        @Bindable var model = model
        NavigationSplitView(columnVisibility: $columnVisibility) {
            SidebarView()
                .navigationSplitViewColumnWidth(min: 180, ideal: 210, max: 280)
        } detail: {
            DetailView(item: model.selection)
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
        .task(id: TaskKey(selection: model.selection, revision: model.revision)) {
            since = try? await model.provider.summary(UsageQuery(source: model.selection.source)).firstEvent
        }
    }

    private struct TaskKey: Hashable {
        var selection: SidebarItem
        var revision: Int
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
