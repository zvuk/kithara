import Combine
import Foundation
import Kithara
import enum KitharaFFI.FfiError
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

    @MainActor
    @Test("SDK defaults keep a one-second crossfade and leave synchronization off")
    func sdkDefaultsKeepSecondsCrossfadeAndLeaveSyncOff() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        defer { player.stop() }
        #expect(player.crossfadeSettings == .default)
        #expect(player.crossfadeSettings.duration == .seconds(1))
        #expect(!player.synchronization.requested)
        #expect(player.synchronization.tracks.isEmpty)
        #expect(player.synchronization.keyLock == nil)
        #expect(!player.keyLock)
        #expect(try player.sessionTempo() == 120)
        #expect(throws: KitharaError.self) { try CrossfadeSettings(duration: .bars(0)) }
        let bars = try CrossfadeSettings(duration: .bars(8), curve: .linear, depth: 0.5, position: 0.25)
        try player.setCrossfadeSettings(bars)
        #expect(player.crossfadeSettings == bars)
        try player.setCrossfadeSettings(.default)
        #expect(player.crossfadeSettings == .default)
        #expect(!player.synchronization.requested)
    }

    @MainActor
    @Test("Crossfade gain pairs follow the active curve between endpoints")
    func crossfadeGainsSampleTheActiveCurveBetweenEndpoints() throws {
        let player = KitharaPlayer()
        player.isMuted = true
        defer { player.stop() }
        try player.setCrossfadeSettings(
            CrossfadeSettings(duration: .bars(2), curve: .linear, depth: 1.0, position: 0.5)
        )
        let start = try player.crossfadeGains(at: 0)
        #expect(start.outgoing == 1.0 && start.incoming == 0.0)
        let mid = try player.crossfadeGains(at: 0.5)
        #expect(abs(mid.outgoing - 0.5) < 1e-4 && abs(mid.incoming - 0.5) < 1e-4)
        let end = try player.crossfadeGains(at: 1)
        #expect(end.outgoing == 0.0 && end.incoming == 1.0)
        try player.setCrossfadeSettings(
            CrossfadeSettings(duration: .bars(2), curve: .equalPower, depth: 1.0, position: 0.5)
        )
        let eq = try player.crossfadeGains(at: 0.5)
        #expect(abs(eq.outgoing - 0.70710678) < 1e-3)
        #expect(abs(eq.incoming - 0.70710678) < 1e-3)
        #expect(abs(eq.outgoing * eq.outgoing + eq.incoming * eq.incoming - 1.0) < 1e-3)
        #expect(throws: (any Error).self) { try player.crossfadeGains(at: -0.1) }
        #expect(throws: (any Error).self) { try player.crossfadeGains(at: 1.1) }
        #expect(throws: (any Error).self) { try player.crossfadeGains(at: .nan) }
    }

    @MainActor
    @Test("Bars crossfade settings stay musical when the Host tempo changes")
    func barsCrossfadeSettingsStayMusicalWhenHostTempoChanges() async throws {
        let bars = try CrossfadeSettings(duration: .bars(8), curve: .linear, depth: 0.5, position: 0.25)
        let seconds = try CrossfadeSettings(duration: .seconds(5))
        let player = KitharaPlayer(config: .init(store: AssetStore(), crossfadeSettings: bars))
        player.isMuted = true
        let hostTempo = try player.sessionTempo()
        defer { player.stop() }
        defer { restoreHostTempo(player, to: hostTempo) }
        let changed = OSAllocatedUnfairLock(initialState: [CrossfadeSettings]())
        let started = OSAllocatedUnfairLock(initialState: [CrossfadeSettings]())
        let handovers = OSAllocatedUnfairLock(initialState: [TrackId: BarsHandover]())
        let subscription = player.eventPublisher.receive(on: DispatchQueue.main).sink { event in
            switch event {
            case .crossfadeSettingsChanged(let settings):
                changed.withLock { $0.append(settings) }
            case .crossfadeStarted(let settings):
                started.withLock { $0.append(settings) }
            case .currentItemChanged(let id):
                guard let id else { return }
                let duration = started.withLock { $0.last?.duration }
                handovers.withLock { $0[id] = BarsHandover(duration: duration) }
            default:
                break
            }
        }
        defer { subscription.cancel() }
        #expect(player.crossfadeSettings == bars)
        #expect(!player.synchronization.requested)
        #expect(try player.sessionTempo() == 120)
        try player.setCrossfadeSettings(seconds)
        #expect(player.crossfadeSettings == seconds)
        try player.setCrossfadeSettings(bars)
        #expect(player.crossfadeSettings == bars)
        try #require(await contractFact {
            changed.withLock { $0.contains(seconds) && $0.contains(bars) }
        })
        let source = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        let items = (301...303).map { KitharaPlayerItem(url: source, audioId: $0, uuid: Int64($0)) }
        for item in items { try player.append(item) }
        player.play()
        try #require(await contractFact { player.currentTime > 0.1 && items[1].durationSec > 0 })
        try player.next()
        try #require(await contractFact {
            handovers.withLock { $0[302] != nil } && player.currentTime > 0.1
        })
        #expect(handovers.withLock { $0[302]?.duration } == nil)
        #expect(started.withLock { $0.isEmpty })
        try player.next(transition: .crossfade)
        try #require(await contractFact { started.withLock { !$0.isEmpty } })
        #expect(started.withLock { $0.last } == .some(bars))
        #expect(started.withLock { $0.last?.duration } == .some(.bars(8)))
        try player.setSessionTempo(60)
        try #require(confirmedSessionTempo(player, beatsPerMinute: 60))
        #expect(throws: FfiError.self) { try player.setSessionTempo(0) }
        #expect(try player.sessionTempo() == 60)
        #expect(player.crossfadeSettings.duration == .bars(8))
        try #require(await contractFact {
            handovers.withLock { $0[303] != nil }
                && started.withLock { $0.last } == .some(bars)
                && player.currentTime > 0.1
        })
        #expect(started.withLock { $0.last?.duration } == .some(.bars(8)))
        #expect(!player.synchronization.requested)
        #expect(try player.sessionTempo() == 60)
        #expect(player.crossfadeSettings == bars)
        #expect(player.crossfadeSettings.duration == .bars(8))
    }
}

private struct BarsHandover: Sendable {
    var duration: CrossfadeLength?
}

@MainActor
private func confirmedSessionTempo(_ player: KitharaPlayer, beatsPerMinute: Double) -> Bool {
    // Host tempo is process-wide. Blocking here keeps other hosted tests from observing the temporary target.
    let deadline = ContinuousClock.now.advanced(by: .seconds(2))
    while ContinuousClock.now < deadline {
        if (try? player.sessionTempo()) == beatsPerMinute {
            return true
        }
        Thread.sleep(forTimeInterval: 0.01)
    }
    return (try? player.sessionTempo()) == beatsPerMinute
}

@MainActor
private func restoreHostTempo(_ player: KitharaPlayer, to beatsPerMinute: Double) {
    do {
        try player.setSessionTempo(beatsPerMinute)
        #expect(confirmedSessionTempo(player, beatsPerMinute: beatsPerMinute))
    } catch {
        Issue.record(error, "Could not restore the Host tempo")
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
