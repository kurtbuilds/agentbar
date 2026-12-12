import SwiftUI

struct SidebarView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var model = model
        List(selection: $model.selection) {
            Section {
                row(.overall, title: "Overall", image: Image(systemName: AppStyle.overallSymbol), tint: .secondary,
                    amount: model.todayBySource.values.reduce(.zero, +), source: nil)
            } header: {
                // The badges are today's usage only; say so above their column.
                HStack {
                    Spacer()
                    Text("Today")
                }
            }
            if !model.enabledSources.isEmpty {
                Section("Sources") {
                    ForEach(model.enabledSources) { s in
                        row(.source(s.source), title: s.displayName, image: s.source.brandImage, tint: s.source.color,
                            amount: model.todayBySource[s.source] ?? .zero, source: s.source)
                    }
                }
            }
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom) { NewSourceFooter() }
    }

    private func row(
        _ item: SidebarItem, title: String, image: Image, tint: Color, amount: UsageAmount, source: SourceID?
    ) -> some View {
        // Read the minute so the reset countdown and expired windows redraw.
        let now = model.minute
        let gauge = source.flatMap { model.gaugeBySource[$0] }
        let limit = source.flatMap { SidebarText.fullest(model.quota.snapshot.windows(at: now), for: $0) }
        let captions = source == nil ? [] : [SidebarText.baseline(gauge), SidebarText.limit(limit, now: now)]
            .compactMap { $0 }
        var help = ["Today: \(Fmt.value(amount.value(model.unit), model.unit))"]
        if let gauge { help.append(GaugeText.baselineDescription(gauge)) }
        if let limit { help.append(QuotaText.line(limit, now: now, includeSource: false)) }
        return Label {
            VStack(alignment: .leading, spacing: 1) {
                Text(title)
                ForEach(captions, id: \.self) { caption in
                    Text(caption)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                        .lineLimit(1)
                        .truncationMode(.tail)
                }
            }
        } icon: {
            image.foregroundStyle(tint)
        }
        .badge(Text(Fmt.short(amount.value(model.unit), model.unit)).monospacedDigit())
        .help(help.joined(separator: "\n"))
        .tag(item)
    }
}

#Preview("Sidebar") {
    SidebarView()
        .environment(AppModel.preview(.newsource))
        .frame(width: 220, height: 500)
}
