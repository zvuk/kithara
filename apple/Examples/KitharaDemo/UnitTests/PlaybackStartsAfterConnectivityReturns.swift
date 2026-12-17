import Combine
import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    /// An outage that begins before the first sound must not cost the track its
    /// only attempt to start.
    ///
    /// This is the second half of LABA-419 and a different path from
    /// `transient503DoesNotFailCurrentItemAndPlaybackResumes`: nothing is
    /// playing yet, so there is no buffer to starve and no underrun to end. The
    /// track has to begin on its own once connectivity returns, without the user
    /// selecting it again.
    ///
    /// The outage is a refusing server rather than a severed transport, unlike
    /// `seekDuringOutageResumesAfterConnectivityReturns`. What buries the track
    /// here is the load failing at all, and both classes reach the queue the same
    /// way - as a failure the download layer itself reported and gave up on. A
    /// severed transport cannot be used on this path: the playlist body is
    /// drained by its consumer, so the outage surfaces as a hang nobody reports
    /// instead of a failure.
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
