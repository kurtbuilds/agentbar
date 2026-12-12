import Foundation

/// Claude's subscription quota, read with the token Claude Code keeps in the Keychain.
///
/// AgentBar only borrows that token. It never stores a copy and never refreshes it: Claude
/// Code's refresh token is single-use, so refreshing it here would sign Claude Code out. Each
/// check re-reads the Keychain item, so a token Claude Code refreshed is picked up on the next
/// check. An expired or rejected token means "wait for Claude Code to run", not an error.
struct ClaudeQuotaReader: Sendable {
    enum Outcome: Sendable, Equatable {
        case quota([QuotaWindow])
        case notSignedIn
        case waitingForClaudeCode
        case failed(String)
    }

    static let keychainService = "Claude Code-credentials"
    static let usageURL = URL(string: "https://api.anthropic.com/api/oauth/usage")!

    var readCredentials: @Sendable () async -> Data? = { await Self.keychainItem() }
    var fetch: @Sendable (URLRequest) async throws -> (Data, URLResponse) = { try await URLSession.shared.data(for: $0) }
    var now: @Sendable () -> Date = { Date() }

    func read() async -> Outcome {
        guard let raw = await readCredentials() else { return .notSignedIn }
        guard let creds = Self.parseCredentials(raw) else { return .notSignedIn }
        // A minute of slack so a token about to expire isn't sent.
        if let expires = creds.expiresAt, expires <= now().addingTimeInterval(60) { return .waitingForClaudeCode }

        var request = URLRequest(url: Self.usageURL, timeoutInterval: 15)
        request.setValue("Bearer \(creds.accessToken)", forHTTPHeaderField: "Authorization")
        request.setValue("oauth-2025-04-20", forHTTPHeaderField: "anthropic-beta")
        request.setValue("AgentBar", forHTTPHeaderField: "User-Agent")
        do {
            let (data, response) = try await fetch(request)
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            switch status {
            case 200:
                guard let windows = QuotaParsing.claudeUsage(data) else { return .failed("Unrecognized response") }
                return .quota(windows)
            case 401, 403:
                return .waitingForClaudeCode
            case 429:
                return .failed("Rate limited")
            default:
                return .failed("HTTP \(status)")
            }
        } catch {
            return .failed(error.localizedDescription)
        }
    }

    struct Credentials: Equatable {
        var accessToken: String
        var expiresAt: Date?
    }

    /// `{"claudeAiOauth": {"accessToken": "…", "expiresAt": <ms>, …}}`
    static func parseCredentials(_ data: Data) -> Credentials? {
        guard let root = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let oauth = root["claudeAiOauth"] as? [String: Any],
              let token = oauth["accessToken"] as? String, !token.isEmpty else { return nil }
        let expires = (oauth["expiresAt"] as? NSNumber).map { Date(timeIntervalSince1970: $0.doubleValue / 1000) }
        return Credentials(accessToken: token, expiresAt: expires)
    }

    /// Reads the item through `/usr/bin/security`, the tool Claude Code itself uses, so macOS's
    /// access prompt (if any) is answered once for that tool rather than again for every build
    /// of AgentBar.
    static func keychainItem() async -> Data? {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .utility).async {
                let process = Process()
                process.executableURL = URL(fileURLWithPath: "/usr/bin/security")
                process.arguments = ["find-generic-password", "-s", keychainService, "-w"]
                let out = Pipe()
                process.standardOutput = out
                process.standardError = FileHandle.nullDevice
                do {
                    try process.run()
                } catch {
                    continuation.resume(returning: nil)
                    return
                }
                let data = out.fileHandleForReading.readDataToEndOfFile()
                process.waitUntilExit()
                continuation.resume(returning: process.terminationStatus == 0 && !data.isEmpty ? data : nil)
            }
        }
    }
}

/// Codex's subscription quota, from the `rate_limits` Codex writes into its own session logs.
/// Local files only.
struct CodexQuotaReader: Sendable {
    /// `$CODEX_HOME/sessions` (default `~/.codex/sessions`).
    var sessionsRoot: URL

    static var defaultRoot: URL {
        let home = ProcessInfo.processInfo.environment["CODEX_HOME"].map { URL(fileURLWithPath: $0) }
            ?? FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".codex")
        return home.appendingPathComponent("sessions")
    }

    /// The newest quota any recent rollout logged.
    func read() async -> ProviderQuota? {
        let root = sessionsRoot
        return await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .utility).async {
                var best: ProviderQuota?
                for file in Self.recentRollouts(in: root, limit: 6) {
                    guard let quota = Self.lastQuota(in: file) else { continue }
                    if best == nil || quota.asOf > best!.asOf { best = quota }
                }
                continuation.resume(returning: best)
            }
        }
    }

    /// The most recently modified `rollout-*.jsonl` files under `sessions/YYYY/MM/DD`, newest
    /// first, looking only at the newest day folders.
    static func recentRollouts(in root: URL, limit: Int) -> [URL] {
        let fm = FileManager.default
        func children(_ url: URL) -> [URL] {
            ((try? fm.contentsOfDirectory(at: url, includingPropertiesForKeys: nil)) ?? [])
                .sorted { $0.lastPathComponent > $1.lastPathComponent }
        }
        var files: [URL] = []
        outer: for year in children(root) {
            for month in children(year) {
                for day in children(month) {
                    files += children(day).filter {
                        $0.lastPathComponent.hasPrefix("rollout-") && $0.pathExtension == "jsonl"
                    }
                    if files.count >= limit { break outer }
                }
            }
        }
        func mtime(_ url: URL) -> Date {
            (try? url.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
        }
        return Array(files.sorted { mtime($0) > mtime($1) }.prefix(limit))
    }

    /// The last `rate_limits` line in a rollout, reading backwards from the end in growing chunks
    /// (rollouts can be many megabytes).
    static func lastQuota(in file: URL) -> ProviderQuota? {
        guard let handle = try? FileHandle(forReadingFrom: file) else { return nil }
        defer { try? handle.close() }
        guard let size = try? handle.seekToEnd(), size > 0 else { return nil }
        var chunk: UInt64 = 256 * 1024
        let maxChunk: UInt64 = 8 * 1024 * 1024
        while true {
            let start = size > chunk ? size - chunk : 0
            try? handle.seek(toOffset: start)
            guard let data = try? handle.readToEnd() else { return nil }
            let text = String(decoding: data, as: UTF8.self)
            var lines = text.split(separator: "\n", omittingEmptySubsequences: true)
            if start > 0, !lines.isEmpty { lines.removeFirst() } // likely a partial line
            for line in lines.reversed() {
                if let quota = QuotaParsing.codexLine(line) { return quota }
            }
            if start == 0 || chunk >= maxChunk { return nil }
            chunk *= 4
        }
    }
}
