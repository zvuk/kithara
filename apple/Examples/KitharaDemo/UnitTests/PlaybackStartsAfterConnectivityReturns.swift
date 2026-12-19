import Combine
import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    /// An outage that begins before the first sound must not cost the track its
    /// only try to start.
    ///
    /// This is the second half of LABA-419, unlike
    /// `transient503DoesNotFailCurrentItemAndPlaybackResumes`. Nothing plays
    /// yet, so no buffer starves or underruns. The track must start when
    /// connectivity returns without re-selection.
    ///
    /// The outage is a refusing server rather than a severed transport, unlike
    /// `seekDuringOutageResumesAfterConnectivityReturns`. Both classes reach
    /// the queue the same way: a download failure after retries end. A severed
    /// transport cannot be used here. Its drained playlist body hangs silently
    /// instead of reporting a failure.
    @Test("An outage before the first sound still starts once connectivity returns")
    func outageBeforeFirstSoundStartsAfterConnectivityReturns() async throws {
        try await withOutagePlayback(cacheName: "connectivity-first-sound") { fixture in
            let player = fixture.player
            let item = KitharaPlayerItem(
                url: try await TestServerFixture.pacedHlsMasterURL().absoluteString
            )
            let observation = RetryExhaustionObservation()
            let itemEvents = item.eventPublisher.sink { observation.record($0) }
            defer { itemEvents.cancel() }

            // The network refuses before anything is asked for, so the track never
            // reaches a first byte.
            try await TestServerFixture.setNetwork(.unavailable)

            try player.insert(item)
            player.play()

            try await waitForOutageFact(
                description: "the outage reaching the player",
                timeoutError: OutageFactTimeout.init
            ) {
                observation.sawDownloadGiveUp
            }
            try #require(
                player.currentTime == 0,
                "the track produced audio during the outage, so it never needed a recovery"
            )

            try await TestServerFixture.setNetwork(.online)

            try await waitForOutageFact(
                description: "the track to start on its own after connectivity returned",
                timeout: .seconds(60),
                timeoutError: OutageFactTimeout.init
            ) {
                player.currentAudioItem === item && player.currentTime > 1
            }

            #expect(
                player.currentAudioItem === item,
                "recovery replaced the current item"
            )
            #expect(
                player.currentTime > 1,
                "the track never started after connectivity returned"
            )
            #expect(player.currentRate > 0, "the track started but carries no play intent")
        }
    }
}
