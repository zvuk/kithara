import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    @Test("A playback fixture stops the player before removing its cache after a normal body exit")
    func playbackFixtureTeardownOrderAfterNormalBodyExit() async throws {
        try await withCheckedTeardownOrder(cacheName: "fixture-normal-exit") { fixture in
            try fixture.player.insert(KitharaPlayerItem(url: "https://example.invalid/teardown-probe.mp3"))
        }
    }

    @Test("A playback fixture stops the player before removing its cache after a throwing body exit")
    func playbackFixtureTeardownOrderAfterThrowingBodyExit() async throws {
        struct BodyFailure: Error {}
        do {
            try await withCheckedTeardownOrder(cacheName: "fixture-throwing-exit") { fixture in
                try fixture.player.insert(KitharaPlayerItem(url: "https://example.invalid/teardown-probe.mp3"))
                throw BodyFailure()
            }
            Issue.record("the body failure must escape the fixture")
        } catch is BodyFailure {
            // The marker failure is the expected exit.
        }
    }

    @Test("A playback fixture stops the player before removing its cache after a cancelled body exit")
    func playbackFixtureTeardownOrderAfterCancelledBodyExit() async throws {
        let waiter = Task { () async throws -> Void in
            try await withCheckedTeardownOrder(cacheName: "fixture-cancelled-exit") { fixture in
                try fixture.player.insert(KitharaPlayerItem(url: "https://example.invalid/teardown-probe.mp3"))
                withUnsafeCurrentTask { $0?.cancel() }
                #expect(Task.isCancelled)
                try await Task.sleep(for: .seconds(30))
            }
        }
        do {
            try await waiter.value
            Issue.record("the cancellation must escape the fixture")
        } catch is CancellationError {
            // The cancelled sleep is the expected exit.
        }
        #expect(!Task.isCancelled, "fixture cancellation must not cancel the test runner")
    }

    @Test("An already-satisfied fact wait keeps its success instead of a cancellation or deadline error")
    func satisfiedFactWaitKeepsSuccess() async throws {
        let waiter = Task { () async throws -> Void in
            withUnsafeCurrentTask { $0?.cancel() }
            try await waitForFact(
                "an already satisfied fixture fact",
                timeout: .zero,
                timeoutError: FixtureCheckTimeout.init
            ) {
                true
            }
        }
        try await waiter.value
    }

    @Test("A fact wait times out with the caller's own error")
    func factWaitTimeoutThrowsCallerError() async throws {
        do {
            try await waitForFact(
                "a fixture fact that never holds",
                timeout: .milliseconds(60),
                timeoutError: FixtureCheckTimeout.init
            ) {
                false
            }
            Issue.record("the wait must throw its caller's timeout error")
        } catch let error as FixtureCheckTimeout {
            #expect("\(error)" == "Timed out waiting for a fixture fact that never holds")
        }
    }

    @Test("Cancellation during a fact wait's sleep escapes as cancellation")
    func factWaitSleepPropagatesCancellation() async throws {
        let waiter = Task { () async throws -> Void in
            try await waitForFact(
                "a fixture fact that never holds",
                timeout: .seconds(30),
                timeoutError: FixtureCheckTimeout.init
            ) {
                false
            }
        }
        waiter.cancel()
        do {
            try await waiter.value
            Issue.record("the cancelled wait must throw")
        } catch is CancellationError {
            // The sleep's cancellation escapes, never the caller's timeout error.
        }
    }

    /// Runs one fixture body and pins the teardown contract on every exit:
    /// the player is already stopped while the cache still exists, and the
    /// cache is gone once the body has exited however it exited.
    private func withCheckedTeardownOrder(
        cacheName: String,
        body: (PlaybackFixture) async throws -> Void
    ) async throws {
        var cacheURL: URL?
        weak var player: KitharaPlayer?
        defer {
            #expect(player == nil, "the fixture releases its player before returning")
            if let cacheURL {
                #expect(
                    !FileManager.default.fileExists(atPath: cacheURL.path),
                    "cache removal must run on every body exit"
                )
            }
        }
        try await withPlaybackFixture(
            cacheName: cacheName,
            prepare: { _ in () },
            teardown: { fixture, _ in
                #expect(
                    fixture.player.itemCount == 0,
                    "player teardown must precede cache removal"
                )
                #expect(
                    FileManager.default.fileExists(atPath: fixture.cacheURL.path),
                    "cache removal must follow the player teardown"
                )
            }
        ) { fixture, _ in
            cacheURL = fixture.cacheURL
            player = fixture.player
            try await body(fixture)
        }
    }
}

private struct FixtureCheckTimeout: Error, CustomStringConvertible {
    let description: String

    init(_ description: String) {
        self.description = "Timed out waiting for \(description)"
    }
}
