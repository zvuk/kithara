import Combine
import Foundation
import Kithara
import os
import Testing

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Invalid replacement ordinals throw without changing the queue", arguments: [-1, Int(UInt32.max) + 1])
    func invalidReplacementOrdinalThrows(index: Int) throws {
        let player = KitharaPlayer()
        player.isMuted = true
        defer { player.stop() }
        let item = KitharaPlayerItem(url: "https://example.test/unused.mp3")
        #expect(throws: KitharaError.self) { try player.replaceItem(at: index, with: item) }
        #expect(player.items().isEmpty)
    }

    @MainActor
    @Test("Default Next cuts and explicit Crossfade fades while SYNC is off")
    func nextTransitionIsExplicitAndIndependentOfSync() async throws {
        let player = KitharaPlayer(config: .init(store: AssetStore(), crossfadeSettings: try CrossfadeSettings(duration: .seconds(0.5))))
        player.isMuted = true
        defer { player.stop() }
        let source = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        let items = (101...103).map { KitharaPlayerItem(url: source, audioId: $0, uuid: Int64($0)) }
        let crossfades = OSAllocatedUnfairLock(initialState: 0)
        var crossfadesAtItem: [TrackId: Int] = [:]
        let subscription = player.eventPublisher.receive(on: DispatchQueue.main).sink { event in
            switch event {
            case .crossfadeStarted: crossfades.withLock { $0 += 1 }
            case .currentItemChanged(let id): if let id { crossfadesAtItem[id] = crossfades.withLock { $0 } }
            default: break
            }
        }
        defer { subscription.cancel() }
        #expect(!player.synchronization.requested)
        for item in items { try player.append(item) }
        player.play()
        try #require(await contractFact { player.currentTime > 0.1 && items[1].durationSec > 0 })
        try player.next()
        try #require(await contractFact { crossfadesAtItem[102] != nil && player.currentTime > 0.1 })
        #expect(crossfadesAtItem[102] == 0)
        try player.next(transition: .crossfade)
        try #require(await contractFact { crossfadesAtItem[103] != nil && player.currentTime > 0.1 })
        #expect(crossfadesAtItem[103] == 1)
        #expect(!player.synchronization.requested)
    }
}

@MainActor
func contractFact(_ predicate: () async throws -> Bool) async rethrows -> Bool {
    let deadline = ContinuousClock.now.advanced(by: .seconds(20))
    while ContinuousClock.now < deadline {
        if try await predicate() { return true }
        try? await Task.sleep(for: .milliseconds(20))
    }
    return try await predicate()
}
