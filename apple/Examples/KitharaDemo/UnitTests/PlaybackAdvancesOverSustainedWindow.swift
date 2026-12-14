import AVFAudio
import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    /// The lane's control, mirroring `lane_smoke.rs` on the Rust side: it
    /// distinguishes "the framework cannot play at all" from "this trap's bug
    /// reproduced". Several traps assert that playback keeps advancing after
    /// some event; none of those verdicts mean anything while this one is red.
    @Test("Playback keeps advancing over a sustained window")
    func playbackAdvancesOverSustainedWindow() async throws {
        let audioSession = AVAudioSession.sharedInstance()
        try audioSession.setCategory(.playback)
        try audioSession.setActive(true)

        try await withPlaybackFixture(
            cacheName: "sustained-playback",
            prepare: { _ in
                KitharaPlayerItem(
                    url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
                )
            }
        ) { fixture, item in
            let player = fixture.player

            try player.insert(item)
            player.play()
            try await waitForFact(
                "playback to start",
                timeout: .seconds(30),
                timeoutError: SustainedPlaybackTimeout.init
            ) {
                player.currentTime > 0.1
            }

            // Media time against wall-clock time is the one place a stopwatch is
            // the subject rather than a proxy: the property under test is that the
            // two keep pace. Sampling is coarse enough that scheduler jitter
            // cannot fake it.
            let startedAt = ContinuousClock().now
            let startPosition = player.currentTime
            let reachedTarget = await reachedControlFact(deadline: .seconds(20)) {
                player.currentTime - startPosition >= 5
            }
            let elapsed = ContinuousClock().now - startedAt

            #expect(
                reachedTarget,
                """
                playback stalled — media time moved from \
                \(startPosition)s to \(player.currentTime)s over \(elapsed) of \
                wall clock. Every "playback did not advance" verdict in this lane \
                is unattributable while this is red.
                """
            )
        }
    }

    private func reachedControlFact(
        deadline duration: Duration,
        condition: () -> Bool
    ) async -> Bool {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: duration)
        while clock.now < deadline {
            if condition() {
                return true
            }
            try? await Task.sleep(nanoseconds: 100_000_000)
        }
        return condition()
    }
}

private struct SustainedPlaybackTimeout: Error, CustomStringConvertible {
    let description: String

    init(_ description: String) {
        self.description = "Timed out waiting for \(description)"
    }
}
