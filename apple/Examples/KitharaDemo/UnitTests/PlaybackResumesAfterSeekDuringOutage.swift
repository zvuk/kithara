import Combine
import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    /// A seek taken while the network is down must not strand playback once
    /// connectivity returns.
    ///
    /// This is the scenario `transient503DoesNotFailCurrentItemAndPlaybackResumes`
    /// does not reach: it never seeks, and it takes the network down as a
    /// reachable server answering `503`. On a device the outage is a transport
    /// failure and the user does seek - which is what leaves the track sitting at
    /// a position whose bytes were written off while the radio was away.
    ///
    /// Seeking past the drained buffer guarantees the target is not already
    /// cached, so recovery has to fetch for it rather than replay.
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
            // Deliberately not waiting for an underrun as well. A buried segment
            // ends the read rather than starving it, so on broken code the buffer
            // never drains and a precondition resting on that reports a missing
            // underrun instead of the defect - the trap would go red for the wrong
            // reason. Giving up on a request already proves the outage arrived.
            //
            // Far past the reader, so the target's bytes are ones the outage was
            // in a position to write off rather than anything already cached.
            let seekTarget = player.currentTime + 30
            // Acceptance is reported synchronously from the queue's own verdict,
            // not when the seek lands, so this resumes even with the radio away.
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
