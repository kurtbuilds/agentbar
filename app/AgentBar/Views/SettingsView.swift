import SwiftUI

/// Placeholder settings; filled in by C6.
struct SettingsView: View {
    var body: some View {
        Form {
            Text("Settings will live here.")
                .foregroundStyle(.secondary)
        }
        .formStyle(.grouped)
        .frame(width: 460, height: 200)
    }
}
