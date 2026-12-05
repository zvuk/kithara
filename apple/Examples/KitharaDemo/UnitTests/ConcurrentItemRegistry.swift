import Combine
import Foundation
@testable import Kithara
import Testing

extension IntegrationRegressionsIOS {
    @Test("Concurrent clears, inserts and callbacks preserve Swift identity", arguments: [true, false])
    func concurrentQueueMutationsPreserveMembership(clearing: Bool) async throws {
        let player = KitharaPlayer(config: .init(store: AssetStore()))
        player.isMuted = true
        defer { player.stop() }
        let source = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        let items = (1...65).map { KitharaPlayerItem(url: source, audioId: 42, uuid: Int64($0)) }
        let anchor = items[0]
        try player.insert(anchor, representing: anchor)
        let start = DispatchSemaphore(value: 0)
        let finished = DispatchGroup()
        let failures = LockedValue<[String]>([])
        let events = player.eventPublisher.sink { _ in
            _ = player.items()
            _ = player.currentItemRepresentation(as: KitharaPlayerItem.self)
        }
        defer { events.cancel() }
        for worker in 0..<16 {
            finished.enter()
            Thread {
                start.wait()
                defer { finished.leave() }
                if clearing && worker == 0 {
                    for _ in 0..<64 { player.removeAllItems() }
                } else if clearing || worker < 8 {
                    for index in stride(from: clearing ? worker : worker + 1, to: items.count, by: clearing ? 15 : 8) {
                        do { try player.insert(items[index], representing: items[index], after: clearing ? nil : anchor) }
                        catch { failures.withLock { $0.append(String(describing: error)) } }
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
        #expect(failures.withLock { $0.isEmpty })
        let remaining = Set(player.items().map(\.uuid))
        #expect(remaining.count == player.itemCount)
        #expect(Set(player.itemRepresentations(as: KitharaPlayerItem.self).map(\.uuid)) == remaining)
        if !clearing { #expect(remaining == Set(items.map(\.uuid))) }
        if let current = player.currentAudioItem { #expect(remaining.contains(current.uuid)) }
    }
}
