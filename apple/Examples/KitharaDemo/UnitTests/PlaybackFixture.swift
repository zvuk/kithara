import AVFAudio
import Foundation
import Kithara
import Testing

/// A fresh cache directory and the muted player backed by it, owned by one
/// scenario's `withPlaybackFixture` run.
struct PlaybackFixture {
    let cacheURL: URL
    let player: KitharaPlayer
}

extension IntegrationRegressionsIOS {
    /// Runs `body` over a fresh cache-backed player and tears the fixture down
    /// on every body exit: the player stops first, `teardown` runs caller-owned
    /// work such as audio-session deactivation, then the fixture's owners are
    /// released before the store is explicitly shut down and its directory removed.
    func withPlaybackFixture<Prepared>(
        cacheName: String,
        prepare: (PlaybackFixture) async throws -> Prepared,
        teardown: (PlaybackFixture, Prepared) -> Void = { _, _ in },
        body: (PlaybackFixture, Prepared) async throws -> Void
    ) async throws {
        let cacheURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("\(cacheName)-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(
            at: cacheURL,
            withIntermediateDirectories: true
        )
        let store = AssetStore(root: cacheURL.path)
        let outcome: Result<Void, Error>
        do {
            try await runPlaybackFixture(
                cacheURL: cacheURL,
                store: store,
                prepare: prepare,
                teardown: teardown,
                body: body
            )
            outcome = .success(())
        } catch {
            outcome = .failure(error)
        }
        await Task.detached {
            await store.shutdown()
        }.value
        do {
            try FileManager.default.removeItem(at: cacheURL)
        } catch {
            Issue.record("fixture cache removal failed at \(cacheURL.path): \(error)")
        }
        try outcome.get()
    }

    /// Waits for `condition` on a 20 millisecond poll and throws `timeoutError`
    /// once `timeout` passes first. The condition runs before the deadline, so
    /// an already-satisfied wait keeps its success; cancellation during a poll
    /// sleep escapes unchanged.
    func waitForFact(
        _ description: String,
        timeout: Duration,
        timeoutError: (String) -> Error,
        condition: () -> Bool
    ) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: timeout)
        while !condition() {
            guard clock.now < deadline else {
                throw timeoutError(description)
            }
            try await Task.sleep(for: .milliseconds(20))
        }
    }

    /// Runs `body` over a muted cache-backed player while the playback session
    /// is active and the test server restores connectivity on the way out.
    ///
    /// The body obtains its paced URL and subscribes there. Its sink
    /// cancellation is deferred, so teardown is: cancel sinks, stop the player,
    /// remove the cache, deactivate the session, then restore connectivity.
    func withOutagePlayback(
        cacheName: String,
        body: (PlaybackFixture) async throws -> Void
    ) async throws {
        try await TestServerFixture.withRestoredNetwork {
            let audioSession = AVAudioSession.sharedInstance()
            try audioSession.setCategory(.playback)
            try audioSession.setActive(true)
            defer {
                try? audioSession.setActive(false, options: .notifyOthersOnDeactivation)
            }

            try await withPlaybackFixture(
                cacheName: cacheName,
                prepare: { _ in () }
            ) { fixture, _ in
                try await body(fixture)
            }
        }
    }

    /// Waits for an outage `condition` on a 20 millisecond poll. Cancellation is
    /// checked before the condition, so a cancelled wait does not report
    /// success. The default budget is 75 seconds; callers pass the shorter
    /// recovery windows themselves.
    func waitForOutageFact(
        description: String,
        timeout: Duration = .seconds(75),
        timeoutError: (String) -> Error,
        condition: () -> Bool
    ) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: timeout)
        while true {
            try Task.checkCancellation()
            if condition() {
                return
            }
            guard clock.now < deadline else {
                throw timeoutError(description)
            }
            try await Task.sleep(for: .milliseconds(20))
        }
    }
}

/// The outage reached playback when the download layer spent a request's
/// budget and gave up.
///
/// Deliberately not keyed on the track being marked failed: that verdict is
/// the defect under test, so a precondition resting on it would evaporate
/// with the fix. Each test builds a fresh instance.
final class RetryExhaustionObservation: @unchecked Sendable {
    private let lock = NSLock()
    private var downloadGaveUp = false

    var sawDownloadGiveUp: Bool {
        lock.withLock { downloadGaveUp }
    }

    func record(_ event: ItemEvent) {
        lock.withLock {
            switch event {
            case .downloadRetryExhausted:
                downloadGaveUp = true
            default:
                break
            }
        }
    }
}

struct OutageFactTimeout: Error, CustomStringConvertible {
    let description: String

    init(_ description: String) {
        self.description = "Timed out waiting for \(description)"
    }
}

/// Keeps the player, store, and caller's prepared handles inside the playback scope.
private func runPlaybackFixture<Prepared>(
    cacheURL: URL,
    store: AssetStore,
    prepare: (PlaybackFixture) async throws -> Prepared,
    teardown: (PlaybackFixture, Prepared) -> Void,
    body: (PlaybackFixture, Prepared) async throws -> Void
) async throws {
    let player = KitharaPlayer(config: .init(store: store))
    player.isMuted = true
    let fixture = PlaybackFixture(cacheURL: cacheURL, player: player)
    let prepared = try await prepare(fixture)
    defer {
        player.stop()
        teardown(fixture, prepared)
    }
    try await body(fixture, prepared)
}
