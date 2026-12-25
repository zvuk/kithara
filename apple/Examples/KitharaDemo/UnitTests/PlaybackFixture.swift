import AVFAudio
import Foundation
import Kithara
import Testing

struct PlaybackFixture {
    let cacheURL: URL
    let player: KitharaPlayer
}

extension IntegrationRegressionsIOS {
    /// Runs `body` on a fresh cache-backed player and tears down in order.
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

    /// Polls `condition` every 20 ms until `timeout`; checks condition first.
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

    /// Runs `body` with active session; tears down sinks, player, cache, session, server.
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

    /// Polls `condition` every 20 ms; checks cancellation first (default 75 s).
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
