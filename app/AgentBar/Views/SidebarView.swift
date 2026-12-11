import SwiftUI

struct SidebarView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var model = model
        List(selection: $model.selection) {
            row(.overall, title: "Overall", symbol: AppStyle.overallSymbol, tint: .secondary,
                amount: model.todayBySource.values.reduce(.zero, +))
            if !model.enabledSources.isEmpty {
                Section("Sources") {
                    ForEach(model.enabledSources) { s in
                        row(.source(s.source), title: s.displayName, symbol: s.source.symbol, tint: s.source.color,
                            amount: model.todayBySource[s.source] ?? .zero)
                    }
                }
            }
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom) { NewSourceFooter() }
    }

    private func row(_ item: SidebarItem, title: String, symbol: String, tint: Color, amount: UsageAmount) -> some View {
        Label {
            Text(title)
        } icon: {
            Image(systemName: symbol).foregroundStyle(tint)
        }
        .badge(Text(Fmt.short(amount.value(model.unit), model.unit)).monospacedDigit())
        .help("Today: \(Fmt.value(amount.value(model.unit), model.unit))")
        .tag(item)
    }
}

#Preview("Sidebar") {
    SidebarView()
        .environment(AppModel.preview(.newsource))
        .frame(width: 220, height: 500)
}
