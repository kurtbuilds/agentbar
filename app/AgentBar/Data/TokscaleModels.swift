import Foundation

/// A ready-to-send tokscale submission (built by the core from this Mac's usage and the token
/// `tokscale login` saved).
struct TokscaleSubmission: Hashable, Sendable {
    var url: URL
    var token: String
    var username: String?
    var deviceID: String
    /// The JSON body of `POST /api/submit`.
    var body: Data
    var days: Int
    var totalTokens: Int
    var totalCost: Double
}

/// tokscale sign-in and the outcome of past submissions.
struct TokscaleStatus: Hashable, Sendable {
    /// `tokscale login` has saved a token on this Mac.
    var signedIn = false
    var username: String?
    var lastAttempt: Date?
    var lastSuccess: Date?
    /// The last attempt's error; `nil` after a success.
    var lastError: String?
}

/// Sends a request and returns the response (`URLSession.data(for:)` in the app; stubbed in tests).
typealias TokscalePost = @Sendable (URLRequest) async throws -> (Data, URLResponse)

/// Request building and response reading for tokscale's `POST /api/submit`, kept out of the
/// model so it can be tested without a network.
enum TokscaleAPI {
    static func request(_ s: TokscaleSubmission) -> URLRequest {
        var r = URLRequest(url: s.url, timeoutInterval: 60)
        r.httpMethod = "POST"
        r.setValue("application/json", forHTTPHeaderField: "Content-Type")
        r.setValue("Bearer \(s.token)", forHTTPHeaderField: "Authorization")
        r.setValue("AgentBar", forHTTPHeaderField: "User-Agent")
        r.httpBody = s.body
        return r
    }

    /// `nil` if the submission was accepted, else a short message for Settings.
    static func failure(response: URLResponse, body: Data) -> String? {
        guard let http = response as? HTTPURLResponse else { return "No HTTP response" }
        if (200..<300).contains(http.statusCode) { return nil }
        let json = (try? JSONSerialization.jsonObject(with: body)) as? [String: Any]
        let error = (json?["error"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let detail = (json?["details"] as? [Any])?.first.map { "\($0)" }
        switch http.statusCode {
        case 401, 403:
            return "tokscale rejected the sign-in (\(http.statusCode)). Run `tokscale login` again."
        default:
            var message = "tokscale returned \(http.statusCode)"
            if let error, !error.isEmpty { message += ": \(error)" }
            if let detail, !detail.isEmpty { message += " (\(detail))" }
            return message
        }
    }

    /// `URLSession.shared`.
    @Sendable nonisolated static func post(_ request: URLRequest) async throws -> (Data, URLResponse) {
        try await URLSession.shared.data(for: request)
    }
}
