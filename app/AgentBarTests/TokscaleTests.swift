import Foundation
import Testing
@testable import AgentBar

/// Requests a stubbed `TokscalePost` received.
actor SentRequests {
    private(set) var all: [URLRequest] = []
    func add(_ r: URLRequest) { all.append(r) }
}

@MainActor
@Suite struct TokscaleTests {
    private func model(signedIn: Bool = true) async -> (AppModel, MockUsageProvider) {
        let provider = MockUsageProvider(scenario: .normal, latency: .zero, ingestLatency: .zero)
        await provider.setTokscaleSignedIn(signedIn)
        let model = makeModel(provider)
        await model.start(ingest: false)
        await model.loadTokscaleStatus()
        return (model, provider)
    }

    private static func reply(_ status: Int, _ body: String = "{}", sent: SentRequests) -> TokscalePost {
        { request in
            await sent.add(request)
            let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!
            return (Data(body.utf8), response)
        }
    }

    @Test func offByDefaultAndNothingIsSent() async {
        let (model, _) = await model()
        #expect(!model.settings.tokscaleSubmitEnabled)
        #expect(!model.tokscaleSubmitDue())
        let sent = SentRequests()
        #expect(!(await model.submitToTokscaleIfDue(post: Self.reply(200, sent: sent))))
        #expect(await sent.all.isEmpty)
    }

    @Test func submitsWhenOnThenWaitsAnHour() async throws {
        let (model, _) = await model()
        await model.updateSettings { $0.tokscaleSubmitEnabled = true }
        #expect(model.tokscaleSubmitDue())

        let sent = SentRequests()
        #expect(await model.submitToTokscaleIfDue(post: Self.reply(200, #"{"submissionId":"s1"}"#, sent: sent)))
        let request = try #require(await sent.all.first)
        #expect(request.httpMethod == "POST")
        #expect(request.url?.path == "/api/submit")
        #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer mock-token")
        #expect(request.value(forHTTPHeaderField: "Content-Type") == "application/json")
        #expect(request.httpBody == Data(#"{"contributions":[]}"#.utf8))
        #expect(model.tokscale.lastSuccess != nil)
        #expect(model.tokscale.lastError == nil)
        #expect(!model.isSubmittingToTokscale)

        // Not again within the hour; due after it.
        #expect(!(await model.submitToTokscaleIfDue(post: Self.reply(200, sent: sent))))
        #expect(await sent.all.count == 1)
        #expect(model.tokscaleSubmitDue(now: Date().addingTimeInterval(AppModel.tokscaleSubmitInterval + 1)))
    }

    @Test func failuresAreRecordedQuietlyAndRetriedNextHour() async {
        let (model, _) = await model()
        await model.updateSettings { $0.tokscaleSubmitEnabled = true }
        let sent = SentRequests()
        let body = #"{"error":"Validation failed","details":["Future date found in contributions: 2099-01-01"]}"#
        #expect(!(await model.submitToTokscaleIfDue(post: Self.reply(400, body, sent: sent))))
        #expect(model.tokscale.lastError
            == "tokscale returned 400: Validation failed (Future date found in contributions: 2099-01-01)")
        #expect(model.tokscale.lastSuccess == nil)
        #expect(model.lastError == nil, "a background upload never raises the app's error")
        // A failed attempt still waits for the next interval.
        #expect(!model.tokscaleSubmitDue())
        #expect(model.tokscaleSubmitDue(now: Date().addingTimeInterval(AppModel.tokscaleSubmitInterval + 1)))

        // A thrown network error is recorded too, and a later success clears it.
        await model.submitToTokscale { _ in throw URLError(.notConnectedToInternet) }
        #expect(model.tokscale.lastError != nil)
        await model.submitToTokscale(post: Self.reply(201, sent: sent))
        #expect(model.tokscale.lastError == nil)
        #expect(model.tokscale.lastSuccess != nil)
    }

    @Test func signedOutSendsNothing() async {
        let (model, _) = await model(signedIn: false)
        await model.updateSettings { $0.tokscaleSubmitEnabled = true }
        #expect(!model.tokscale.signedIn)
        #expect(!model.tokscaleSubmitDue())
        let sent = SentRequests()
        #expect(!(await model.submitToTokscale(post: Self.reply(200, sent: sent))))
        #expect(await sent.all.isEmpty)
        #expect(model.tokscale.lastAttempt == nil, "nothing was attempted")
    }

    @Test func submitNowWorksWhileTheBackgroundSubmissionIsOff() async {
        let (model, _) = await model()
        let sent = SentRequests()
        #expect(await model.submitToTokscale(post: Self.reply(200, sent: sent)))
        #expect(await sent.all.count == 1)
    }

    @Test func responseMessages() {
        let url = URL(string: "https://tokscale.example/api/submit")!
        func http(_ code: Int) -> HTTPURLResponse {
            HTTPURLResponse(url: url, statusCode: code, httpVersion: nil, headerFields: nil)!
        }
        #expect(TokscaleAPI.failure(response: http(200), body: Data()) == nil)
        #expect(TokscaleAPI.failure(response: http(401), body: Data(#"{"error":"Invalid API token"}"#.utf8))
            == "tokscale rejected the sign-in (401). Run `tokscale login` again.")
        #expect(TokscaleAPI.failure(response: http(500), body: Data("<html>".utf8)) == "tokscale returned 500")
        #expect(TokscaleAPI.failure(response: URLResponse(), body: Data()) == "No HTTP response")
    }

    @Test func settingSurvivesTheCoreConversion() {
        var s = AppSettings()
        s.tokscaleSubmitEnabled = true
        #expect(AppSettings(CoreSettings(s)).tokscaleSubmitEnabled)
    }
}
