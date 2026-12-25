import Combine
import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    /// A seek during a network outage must resume once connectivity returns.
    @Test("A seek during an outage still resumes once connectivity returns")
    func seekDuringOutageResumesAfterConnectivityReturns() async throws {
        try await withOutagePlayback(cacheName: "connectivity-seek") { fixture in
            let player = fixture.player
            let item = KitharaPlayerItem(
                url: try await TestServerFixture.pacedHlsMasterURL().absoluteString
            )
            let observation = RetryExhaustionObservation()
            let itemEvents = item.eventPublisher.sink { observation.record($0) }
            defer { itemEvents.cancel() }

            try player.insert(item)
            player.play()
            try await waitForOutageFact(
                description: "paced HLS playback before the outage",
                timeoutError: OutageFactTimeout.init
            ) {
                player.currentAudioItem === item
                    && player.currentRate > 0
                    && player.currentTime > 1
                    && (player.duration ?? 0) >= 180
            }

            try await TestServerFixture.setNetwork(.transportFailure)
            try await waitForOutageFact(
                description: "the download layer giving up during the outage",
                timeoutError: OutageFactTimeout.init
            ) {
                observation.sawDownloadGiveUp
            }
            // Skip underrun wait: a buried segment ends reads without draining.
            // Target far past the reader so outage bytes are uncached.
            let seekTarget = player.currentTime + 30
            // Acceptance is synchronous from the queue verdict.
            let accepted = await withCheckedContinuation { continuation in
                player.seek(to: seekTarget, tolerance: nil) { finished in
                    continuation.resume(returning: finished)
                }
            }
            try #require(accepted, "the seek was rejected while the network was down")

            try await TestServerFixture.setNetwork(.online)

            let resumeTarget = seekTarget + 1
            try await waitForOutageFact(
                description: "the track to carry on from the seek target after connectivity returned",
                timeout: .seconds(60),
                timeoutError: OutageFactTimeout.init
            ) {
                player.currentAudioItem === item && player.currentTime >= resumeTarget
            }

            #expect(player.currentAudioItem === item, "recovery replaced the current item")
            #expect(
                player.currentTime >= resumeTarget,
                "the track never advanced past the seek target after connectivity returned"
            )
            #expect(player.currentRate > 0, "recovery lost play intent")
        }
    }
}
