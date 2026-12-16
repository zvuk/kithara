import Foundation
import Testing
@testable import Kithara

@Suite(
    "Live Stream",
    .enabled(
        if: ProcessInfo.processInfo.environment["KITHARA_PROD_LANE"] == "1",
        "Set KITHARA_PROD_LANE=1 to run tests against production streams"
    )
)
struct LiveStreamTests {

    init() throws {
        try setHostOutput(.null)
    }

    @Test("zvuk MP3 loads and reports duration")
    func zvukLoadsWithDuration() async throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let item = KitharaPlayerItem(url: "https://cdn-edge.zvq.me/track/streamhq?id=151585912")
        _ = await item.load()

        var receivedDuration: Double?
        let expectation = item.eventPublisher
            .compactMap { event -> Double? in
                if case let .durationChanged(seconds) = event { return seconds }
                if case let .error(failure) = event { Issue.record("item error: \(failure.detail)"); return nil }
                return nil
            }
            .first()
            .values

        for await duration in expectation {
            receivedDuration = duration
            break
        }

        #expect(receivedDuration != nil, "duration must be reported")
        if let dur = receivedDuration {
            #expect(dur > 30.0, "expected >30s, got \(dur)s")
        }
    }

    @Test("Zvuk 27390231 MP3 loads and reports duration")
    func zvuk27390231LoadsWithDuration() async throws {
        let player = KitharaPlayer()
        player.isMuted = true
        let item = KitharaPlayerItem(url: "https://cdn-edge.zvq.me/track/streamhq?id=27390231")
        _ = await item.load()

        var receivedDuration: Double?
        let expectation = item.eventPublisher
            .compactMap { event -> Double? in
                if case let .durationChanged(seconds) = event { return seconds }
                if case let .error(failure) = event { Issue.record("item error: \(failure.detail)"); return nil }
                return nil
            }
            .first()
            .values

        for await duration in expectation {
            receivedDuration = duration
            break
        }

        #expect(receivedDuration != nil, "duration must be reported")
        if let dur = receivedDuration {
            #expect(dur > 30.0, "expected >30s, got \(dur)s")
        }
    }
}
