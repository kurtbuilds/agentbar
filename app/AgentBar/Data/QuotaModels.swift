import Foundation

/// What the menu bar ring shows (Settings › General › Menu bar).
enum MenuBarIndicator: String, CaseIterable, Sendable, Identifiable {
    /// Today's usage toward a usual day (the default).
    case activity
    /// The fullest subscription quota window across Claude and Codex.
    case subscription

    var id: String { rawValue }

    var title: String {
        switch self {
        case .activity: "Today's activity"
        case .subscription: "Subscription usage"
        }
    }
}

/// One rate-limit window of a subscription, e.g. Claude's 5-hour window or Codex's weekly one.
struct QuotaWindow: Hashable, Sendable, Codable {
    var source: SourceID
    /// "5-hour", "weekly", "weekly (Opus)"…
    var label: String
    /// Share of the window used: 0 = untouched, 1 = limit reached.
    var fraction: Double
    var resetsAt: Date?
}

/// The windows one provider reported, and when they were true.
struct ProviderQuota: Hashable, Sendable, Codable {
    var windows: [QuotaWindow]
    /// When the numbers were fetched (Claude) or logged (Codex).
    var asOf: Date
}

/// Why Claude's quota is or isn't current.
enum ClaudeQuotaStatus: Hashable, Sendable {
    case notChecked
    case ok
    /// No `Claude Code-credentials` Keychain item: Claude Code isn't signed in with a subscription.
    case notSignedIn
    /// Claude Code's token has expired; it refreshes it the next time it runs. AgentBar never does.
    case waitingForClaudeCode
    case failed(String)
}

/// Both providers' latest quota.
struct QuotaSnapshot: Hashable, Sendable {
    var claude: ProviderQuota?
    var codex: ProviderQuota?
    var claudeStatus: ClaudeQuotaStatus = .notChecked

    /// Every window as of `now`: a window whose reset time has passed counts as empty.
    func windows(at now: Date) -> [QuotaWindow] {
        ([claude, codex].compactMap { $0 }.flatMap(\.windows)).map { w in
            guard let reset = w.resetsAt, reset <= now else { return w }
            var fresh = w
            fresh.fraction = 0
            fresh.resetsAt = nil
            return fresh
        }
    }

    /// The window closest to its limit, or `nil` with no data at all.
    func fullest(at now: Date) -> QuotaWindow? {
        windows(at: now).max { $0.fraction < $1.fraction }
    }
}

// MARK: - Parsing

enum QuotaParsing {
    /// Parses the body of `GET https://api.anthropic.com/api/oauth/usage`.
    ///
    /// The endpoint is undocumented, so this is lenient: it prefers the `limits` array and falls
    /// back to the older `five_hour` / `seven_day*` objects. Returns `nil` if neither is there.
    static func claudeUsage(_ data: Data) -> [QuotaWindow]? {
        guard let root = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else { return nil }

        if let limits = root["limits"] as? [[String: Any]], !limits.isEmpty {
            let windows = limits.compactMap { limit -> QuotaWindow? in
                guard let percent = number(limit["percent_precise"]) ?? number(limit["percent"]) else { return nil }
                // Inactive, untouched windows (e.g. a per-model limit you haven't used) are noise.
                if limit["is_active"] as? Bool == false && percent <= 0 { return nil }
                let group = (limit["group"] as? String) ?? (limit["kind"] as? String) ?? "limit"
                var label = windowLabel(group)
                let scope = limit["scope"] as? [String: Any]
                let model = scope?["model"] as? [String: Any]
                if let name = model?["display_name"] as? String, !name.isEmpty { label += " (\(name))" }
                return QuotaWindow(source: .claude, label: label, fraction: percent / 100,
                                   resetsAt: date(limit["resets_at"]))
            }
            return windows
        }

        let legacy: [(key: String, label: String)] = [
            ("five_hour", "5-hour"), ("seven_day", "weekly"),
            ("seven_day_opus", "weekly (Opus)"), ("seven_day_sonnet", "weekly (Sonnet)"),
        ]
        var found = false
        var windows: [QuotaWindow] = []
        for (key, label) in legacy where root.keys.contains(key) {
            found = true
            guard let obj = root[key] as? [String: Any],
                  let percent = number(obj["utilization_precise"]) ?? number(obj["utilization"]) else { continue }
            windows.append(QuotaWindow(source: .claude, label: label, fraction: percent / 100,
                                       resetsAt: date(obj["resets_at"])))
        }
        return found ? windows : nil
    }

    /// Parses one Codex rollout line; returns its windows if it is a `token_count` event with
    /// non-null `rate_limits`.
    static func codexLine(_ line: Substring) -> ProviderQuota? {
        guard line.contains("\"rate_limits\":{"),
              let obj = (try? JSONSerialization.jsonObject(with: Data(line.utf8))) as? [String: Any],
              let payload = obj["payload"] as? [String: Any],
              let limits = payload["rate_limits"] as? [String: Any] else { return nil }
        let loggedAt = date(obj["timestamp"]) ?? Date()
        var windows: [QuotaWindow] = []
        for key in ["primary", "secondary"] {
            guard let w = limits[key] as? [String: Any], let used = number(w["used_percent"]) else { continue }
            let minutes = number(w["window_minutes"]).map { Int($0.rounded()) }
            var reset: Date?
            if let at = number(w["resets_at"]) {
                reset = Date(timeIntervalSince1970: at)
            } else if let inSeconds = number(w["resets_in_seconds"]) {
                reset = loggedAt.addingTimeInterval(inSeconds)
            }
            windows.append(QuotaWindow(source: .codex, label: minutes.map(minutesLabel) ?? key,
                                       fraction: used / 100, resetsAt: reset))
        }
        return windows.isEmpty ? nil : ProviderQuota(windows: windows, asOf: loggedAt)
    }

    static func minutesLabel(_ minutes: Int) -> String {
        switch minutes {
        case 10080: "weekly"
        case let m where m > 0 && m % 1440 == 0: "\(m / 1440)-day"
        case let m where m > 0 && m % 60 == 0: "\(m / 60)-hour"
        default: "\(minutes)-minute"
        }
    }

    private static func windowLabel(_ group: String) -> String {
        switch group {
        case "five_hour", "session", "5h": "5-hour"
        case "weekly", "weekly_all", "weekly_scoped", "seven_day": "weekly"
        default: group.replacingOccurrences(of: "_", with: " ")
        }
    }

    private static func number(_ any: Any?) -> Double? {
        // `is Bool` would also match the numbers 0 and 1; only a real JSON true/false is skipped.
        guard let n = any as? NSNumber, CFGetTypeID(n) != CFBooleanGetTypeID() else { return nil }
        let d = n.doubleValue
        return d.isFinite ? d : nil
    }

    /// ISO 8601 with any number of fractional digits ("…59.592383+00:00"), or none.
    static func date(_ any: Any?) -> Date? {
        guard let s = any as? String else { return nil }
        let trimmed = s.replacingOccurrences(of: #"\.\d+"#, with: "", options: .regularExpression)
        return isoFormatter.date(from: trimmed)
    }

    nonisolated(unsafe) private static let isoFormatter: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        return f
    }()
}
