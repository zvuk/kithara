import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    @Test("A rate change during playback changes how fast media time advances")
    func rateChangeAltersMediaTimeAdvance() async throws {
        try await withPlaybackFixture(
            cacheName: "rate-change",
            prepare: { _ in
                KitharaPlayerItem(
                    url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
                )
            }
        ) { fixture, item in
            let player = fixture.player

            try player.insert(item)
            player.playingRate = 1
            player.play()
            try await waitForFact(
                "fixture playback to advance at rate 1.0",
                timeout: .seconds(30),
                timeoutError: RateFactTimeout.init
            ) {
                player.currentTime > 0.1
                    && abs(player.currentRate - 1) < 0.05
            }

            let normalMeasurement = try await MediaTimeMeasurement.measure { player.currentTime }
            try #require(
                normalMeasurement.mediaAdvance > 0,
                "precondition: media time did not advance during the rate-1.0 window"
            )

            // Getters publish applied commands; media advance verifies the live result.
            let requestedRate = 2.0
            player.playingRate = Float(requestedRate)
            try await waitForFact(
                "the applied playing rate to be published",
                timeout: .seconds(30),
                timeoutError: RateFactTimeout.init
            ) {
                abs(Double(player.playingRate) - requestedRate) < 0.05
            }
            try #require(
                abs(Double(player.playingRate) - requestedRate) < 0.05,
                """
                precondition: the player did not publish an applied playing rate of \
                \(requestedRate); it reports \(player.playingRate)
                """
            )
            let fastMeasurement = try await MediaTimeMeasurement.measure { player.currentTime }
            #expect(
                abs(Double(player.currentRate) - requestedRate) < 0.05,
                """
                playingRate reports the applied target \(player.playingRate), \
                but currentRate reports the live rate \(player.currentRate)
                """
            )

            let observedRate = fastMeasurement.mediaVelocity / normalMeasurement.mediaVelocity
            let rateTolerance = 0.2
            #expect(
                abs(observedRate - requestedRate) <= rateTolerance,
                """
                requested \(requestedRate)x playback, but normalized media \
                velocity changed by \(observedRate)x; normal window advanced \
                \(normalMeasurement.mediaAdvance)s in \
                \(normalMeasurement.elapsedSeconds)s, fast window advanced \
                \(fastMeasurement.mediaAdvance)s in \
                \(fastMeasurement.elapsedSeconds)s; tolerance is +/-\(rateTolerance)x
                """
            )
        }
    }
}

struct MediaTimeMeasurement {
    let mediaAdvance: TimeInterval
    let elapsed: Duration

    /// Measures media advance against wall-clock time over a two-second window.
    @MainActor
    static func measure(_ currentTime: @MainActor () -> TimeInterval) async throws -> Self {
        let clock = ContinuousClock()
        let wallStart = clock.now
        let mediaStart = currentTime()
        try await Task.sleep(nanoseconds: 2_000_000_000)
        let mediaAdvance = currentTime() - mediaStart
        let elapsed = wallStart.duration(to: clock.now)
        return Self(mediaAdvance: mediaAdvance, elapsed: elapsed)
    }

    var elapsedSeconds: TimeInterval {
        elapsed / Duration.seconds(1)
    }

    var mediaVelocity: TimeInterval {
        mediaAdvance / elapsedSeconds
    }
}

private struct RateFactTimeout: Error, CustomStringConvertible {
    let description: String

    init(_ description: String) {
        self.description = "Timed out waiting for \(description)"
    }
}
