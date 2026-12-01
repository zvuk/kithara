import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    @Test("Concurrent clears and inserts keep native membership and Swift representations together")
    func concurrentQueueMutationsPreserveMembership() async throws {
        let player = KitharaPlayer(config: .init(store: AssetStore()))
        defer { player.stop() }
        let source = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        let items = (1...64).map { KitharaPlayerItem(url: source, audioId: 42, uuid: Int64($0)) }
        let start = DispatchSemaphore(value: 0)
        let finished = DispatchGroup()
        let failures = RegistryFailures()
        for worker in 0..<4 {
            finished.enter()
            Thread {
                start.wait()
                defer { finished.leave() }
                if worker == 0 {
                    for _ in 0..<64 { player.removeAllItems() }
                } else {
                    for index in stride(from: worker - 1, to: items.count, by: 3) {
                        do { try player.insert(items[index], representing: items[index]) }
                        catch { failures.append(String(describing: error)) }
                    }
                }
            }.start()
        }
        for _ in 0..<4 { start.signal() }
        await withCheckedContinuation { continuation in
            finished.notify(queue: .global()) { continuation.resume() }
        }
        #expect(failures.snapshot().isEmpty)
        let remaining = Set(player.items().map(\.uuid))
        #expect(remaining.count == player.itemCount)
        #expect(Set(player.itemRepresentations(as: KitharaPlayerItem.self).map(\.uuid)) == remaining)
        if let current = player.currentAudioItem { #expect(remaining.contains(current.uuid)) }
    }

    @Test("Concurrent item registration and callbacks preserve every representation")
    func concurrentItemRegistrationPreservesEveryRepresentation() async throws {
        let player = KitharaPlayer(config: .init(store: AssetStore()))
        defer { player.stop() }
        let source = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        let anchor = KitharaPlayerItem(url: source, audioId: 42, uuid: 1)
        try player.insert(anchor, representing: anchor)
        let inserted = (2...65).map { KitharaPlayerItem(url: source, audioId: 42, uuid: Int64($0)) }
        let start = DispatchSemaphore(value: 0)
        let finished = DispatchGroup()
        let failures = RegistryFailures()
        for worker in 0..<16 {
            finished.enter()
            Thread {
                start.wait()
                defer { finished.leave() }
                if worker < 8 {
                    for index in stride(from: worker, to: inserted.count, by: 8) {
                        do { try player.insert(inserted[index], representing: inserted[index], after: anchor) }
                        catch { failures.append(String(describing: error)) }
                    }
                } else {
                    for _ in 0..<1024 {
                        _ = player.items()
                        _ = player.itemRepresentations(as: KitharaPlayerItem.self)
                        _ = player.currentItemRepresentation(as: KitharaPlayerItem.self)
                        _ = player.synchronization
                    }
                }
            }.start()
        }
        for _ in 0..<16 { start.signal() }
        await withCheckedContinuation { continuation in
            finished.notify(queue: .global()) { continuation.resume() }
        }
        #expect(failures.snapshot().isEmpty)
        let expected = Set([anchor.uuid] + inserted.map(\.uuid))
        #expect(Set(player.items().map(\.uuid)) == expected)
        #expect(Set(player.itemRepresentations(as: KitharaPlayerItem.self).map(\.uuid)) == expected)
        #expect(player.itemCount == expected.count)
    }
}

private final class RegistryFailures: @unchecked Sendable {
    private let lock = NSLock()
    private var messages: [String] = []
    func append(_ message: String) { lock.withLock { messages.append(message) } }
    func snapshot() -> [String] { lock.withLock { messages } }
}
