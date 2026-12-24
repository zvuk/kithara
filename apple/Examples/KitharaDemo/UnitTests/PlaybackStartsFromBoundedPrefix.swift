import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    @Test("Playback starts from a bounded prefix, not from the whole file")
    func playbackStartsFromBoundedPrefix() async throws {
        // Server sends 256 KiB then stalls open; all decoded frames come from that prefix.
        let prefix = 256 * 1024
        let startupBudget = Duration.seconds(1)
        let patience = Duration.seconds(20)

        let fixture = try await TestServerFixture.registerBehavior(
            .init(
                content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged),
                delivery: .stallAfter(afterBytes: prefix)
            )
        )
        let cacheURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("bounded-prefix-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(
            at: cacheURL,
            withIntermediateDirectories: true
        )

        let player = KitharaPlayer(config: .init(store: AssetStore(root: cacheURL.path)))
        player.isMuted = true
        let item = KitharaPlayerItem(
            url: fixture.childURL("signal_mp3_track_sine440_187s.mp3").absoluteString
        )
        defer {
            player.stop()
            try? FileManager.default.removeItem(at: cacheURL)
        }

        let clock = ContinuousClock()
        let queued = clock.now
        try player.insert(item)
        player.play()
        try await waitForStartupFact(
            "playback to advance on the \(prefix)-byte prefix the server will ever send",
            within: patience
        ) {
            player.currentTime > 0.1
        }
        let startupLatency = queued.duration(to: clock.now)

        #expect(
            startupLatency < startupBudget,
            """
            audio started \(startupLatency) after the item was queued, on a \
            prefix that was already on the wire; a start budget of \
            \(startupBudget) is what separates streaming from waiting
            """
        )
    }

    private func waitForStartupFact(
        _ description: String,
        within budget: Duration,
        condition: () -> Bool
    ) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: budget)
        while !condition() {
            guard clock.now < deadline else {
                throw StartupFactTimeout(description)
            }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
    }
}

private struct StartupFactTimeout: Error, CustomStringConvertible {
    let description: String

    init(_ description: String) {
        self.description = "Timed out waiting for \(description)"
    }
}
