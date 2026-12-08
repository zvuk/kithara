@preconcurrency import AVFoundation
@testable import KitharaDemo
import Combine
import Foundation
@testable import Kithara
import RxSwift
import Testing

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Late rxRate subscriber receives current playing and paused rate", arguments: DemoBackend.allCases)
    func lateRateSubscriberReceivesCurrentRate(backend: DemoBackend) async throws {
        try ensureParityAudioSession()
        let (player, cacheURL) = try parityPlayer(backend)
        defer {
            player.stop()
            if let cacheURL { try? FileManager.default.removeItem(at: cacheURL) }
        }

        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let item = parityItem(backend, url: url, audioId: 589, uuid: 589)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { player.currentTime > 0.15 })

        let bag = DisposeBag()
        let activeFacts = ParityFacts()
        player.rxRate
            .observe(on: MainScheduler.instance)
            .subscribe(onNext: { activeFacts.recordRate($0) })
            .disposed(by: bag)
        try #require(await contractFact {
            activeFacts.rates.first.map { abs($0 - 1.0) < 0.05 } ?? false
        })

        player.pause()
        try #require(await contractFact { abs(activeFacts.rates.last ?? 1.0) < 0.01 })

        let pausedFacts = ParityFacts()
        player.rxRate
            .observe(on: MainScheduler.instance)
            .subscribe(onNext: { pausedFacts.recordRate($0) })
            .disposed(by: bag)
        try #require(await contractFact { !pausedFacts.rates.isEmpty })
        #expect(abs(try #require(pausedFacts.rates.first)) < 0.01)

        player.playingRate = 1.5
        player.play()
        try #require(await contractFact { abs((pausedFacts.rates.last ?? 0) - 1.5) < 0.05 })
    }

    @MainActor
    @Test("Duplicate pause freezes timeline and preserves playingRate", arguments: DemoBackend.allCases)
    func duplicatePauseFreezesTimelineAndPreservesPlayingRate(backend: DemoBackend) async throws {
        try ensureParityAudioSession()
        let (player, cacheURL) = try parityPlayer(backend)
        defer {
            player.stop()
            if let cacheURL { try? FileManager.default.removeItem(at: cacheURL) }
        }

        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let item = parityItem(backend, url: url, audioId: 595, uuid: 595)
        let facts = ParityFacts()
        let bag = DisposeBag()
        player.rxRate
            .observe(on: MainScheduler.instance)
            .subscribe(onNext: { facts.recordRate($0) })
            .disposed(by: bag)

        player.playingRate = 1.25
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact {
            player.currentTime > 0.25 && abs((facts.rates.last ?? 0) - 1.25) < 0.05
        })

        player.pause()
        try #require(await contractFact { abs(facts.rates.last ?? 1.0) < 0.01 })
        player.pause()

        let pausedAt = player.currentTime
        try await Task.sleep(for: .milliseconds(350))
        #expect(abs(player.currentTime - pausedAt) < 0.05)
        #expect(abs(player.playingRate - 1.25) < 0.01)
        #expect(abs(facts.rates.last ?? 1.0) < 0.01)

        player.play()
        try #require(await contractFact {
            player.currentTime > pausedAt + 0.15 && abs((facts.rates.last ?? 0) - 1.25) < 0.05
        })
        #expect(player.currentAudioItem?.uuid == item.uuid)
    }

    @MainActor
    @Test("Pre-insert load and saved-position seek start from restored offset", arguments: DemoBackend.allCases)
    func preInsertLoadAndSavedPositionRestore(backend: DemoBackend) async throws {
        try ensureParityAudioSession()
        let (player, cacheURL) = try parityPlayer(backend)
        defer {
            player.stop()
            if let cacheURL { try? FileManager.default.removeItem(at: cacheURL) }
        }

        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let item = parityItem(backend, url: url, audioId: 590, uuid: 590)
        let facts = ParityFacts()
        let bag = DisposeBag()
        item.load()
            .observe(on: MainScheduler.instance)
            .subscribe(onNext: { facts.loadResult = $0 })
            .disposed(by: bag)
        try #require(await contractFact { facts.loadResult != nil })
        let loadResult = try #require(facts.loadResult)
        #expect(loadResult.isPlayable)
        #expect(!loadResult.hasProtectedContent)

        player.insert(item, after: nil)
        try #require(player.currentAudioItem?.uuid == item.uuid)

        player.seek(to: 4.0, tolerance: nil) { finished in
            Task { @MainActor in
                facts.seekCompletions += 1
                facts.lastSeekSucceeded = finished
            }
        }
        try #require(await contractFact { facts.seekCompletions == 1 })
        #expect(facts.lastSeekSucceeded)

        player.play()
        try #require(await contractFact {
            facts.recordPlayingTime(player.currentTime)
            return player.currentTime >= 4.5
        })
        #expect((facts.lowestPlayingTime ?? 0) >= 3.5)
    }

    @MainActor
    @Test("Loaded ranges update for newly active item across track switch", arguments: DemoBackend.allCases)
    func loadedRangesTrackActiveItemAfterSwitch(backend: DemoBackend) async throws {
        try ensureParityAudioSession()
        let (player, cacheURL) = try parityPlayer(backend)
        defer {
            player.stop()
            if let cacheURL { try? FileManager.default.removeItem(at: cacheURL) }
        }

        let firstHandle = try await TestServerFixture.registerBehavior(
            .init(
                content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged),
                delivery: .throttle(chunk: 32_768, delayMilliseconds: 20)
            )
        )
        let secondHandle = try await TestServerFixture.registerBehavior(
            .init(
                content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged),
                delivery: .throttle(chunk: 32_768, delayMilliseconds: 20)
            )
        )
        let first = parityItem(backend, url: firstHandle.childURL("first.mp3"), audioId: 5941, uuid: 5941)
        let second = parityItem(backend, url: secondHandle.childURL("second.mp3"), audioId: 5942, uuid: 5942)

        let bag = DisposeBag()
        let facts = ParityFacts()
        first.rxBufferLoadedRanges
            .observe(on: MainScheduler.instance)
            .subscribe(onNext: { facts.firstRanges = $0 })
            .disposed(by: bag)
        second.rxBufferLoadedRanges
            .observe(on: MainScheduler.instance)
            .subscribe(onNext: { facts.secondRanges = $0 })
            .disposed(by: bag)

        player.insert(first, after: nil)
        player.insert(second, after: first)
        player.play()
        try #require(await contractFact {
            player.currentAudioItem?.uuid == first.uuid && player.currentTime > 0.1 && !facts.firstRanges.isEmpty
        })

        player.advanceToNextItem()
        try #require(await contractFact {
            player.currentAudioItem?.uuid == second.uuid && player.currentTime > 0.1 && !facts.secondRanges.isEmpty
        })
        #expect(facts.secondRanges.contains { $0.duration > 0 })
    }

    @MainActor
    @Test("Changing playingRate during playback updates rxRate and velocity", arguments: DemoBackend.allCases)
    func changingPlayingRateDuringPlaybackUpdatesVelocity(backend: DemoBackend) async throws {
        try ensureParityAudioSession()
        let (player, cacheURL) = try parityPlayer(backend)
        defer {
            player.stop()
            if let cacheURL { try? FileManager.default.removeItem(at: cacheURL) }
        }

        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let item = parityItem(backend, url: url, audioId: 602, uuid: 602)
        let facts = ParityFacts()
        let bag = DisposeBag()
        player.rxRate
            .observe(on: MainScheduler.instance)
            .subscribe(onNext: { facts.recordRate($0) })
            .disposed(by: bag)

        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact {
            player.currentTime > 0.2 && abs((facts.rates.last ?? 0) - 1.0) < 0.05
        })

        let t1 = player.currentTime
        try await Task.sleep(for: .seconds(1))
        let normalDelta = player.currentTime - t1
        try #require(normalDelta > 0.5)

        player.playingRate = 2.0
        try #require(await contractFact { abs((facts.rates.last ?? 0) - 2.0) < 0.1 })

        let t2 = player.currentTime
        try await Task.sleep(for: .seconds(1))
        let fastDelta = player.currentTime - t2
        #expect(fastDelta > normalDelta * 1.4)

        player.playingRate = 1.0
        try #require(await contractFact { abs((facts.rates.last ?? 0) - 1.0) < 0.1 })
        let t3 = player.currentTime
        try #require(await contractFact { player.currentTime > t3 + 0.15 })
    }

    @MainActor
    @Test("Cold cache HLS playback starts and advances across backends", arguments: DemoBackend.allCases)
    func coldCacheHlsPlaybackStartsAndAdvances(backend: DemoBackend) async throws {
        try ensureParityAudioSession()
        let (player, cacheURL) = try parityPlayer(backend)
        defer {
            player.stop()
            if let cacheURL { try? FileManager.default.removeItem(at: cacheURL) }
        }

        let url = try await TestServerFixture.pacedHlsMasterURL(chunk: 65_536, delayMilliseconds: 1)
        let item = parityItem(backend, url: url, audioId: 593, uuid: 593)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact {
            player.currentAudioItem?.uuid == item.uuid && player.currentTime > 0.25
        })
        try #require(await contractFact { player.currentTime > 0.75 })
    }

    @MainActor
    @Test("Setting playingRate while playing reflects immediately on getter", arguments: DemoBackend.allCases)
    func settingPlayingRateWhilePlayingReflectsImmediately(backend: DemoBackend) async throws {
        try ensureParityAudioSession()
        let (player, cacheURL) = try parityPlayer(backend)
        defer {
            player.stop()
            if let cacheURL { try? FileManager.default.removeItem(at: cacheURL) }
        }

        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let item = parityItem(backend, url: url, audioId: 602, uuid: 602)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact {
            player.currentAudioItem?.uuid == item.uuid && player.currentTime > 0.2
        })

        for targetRate: Float in [1.5, 0.75, 1.0] {
            player.playingRate = targetRate
            #expect(abs(player.playingRate - targetRate) < 0.01)
        }
    }
}

@MainActor
private func ensureParityAudioSession() throws {
    let session = AVAudioSession.sharedInstance()
    try session.setCategory(.playback)
    try session.setActive(true)
}

@MainActor
private func parityPlayer(_ backend: DemoBackend) throws -> (any AudioPlayerProtocol, URL?) {
    switch backend {
    case .avPlayer:
        let native = AVQueuePlayer()
        native.isMuted = true
        return (AVQueuePlayerAdapter(player: native), nil)
    case .kithara:
        let cacheURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("parity-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)
        let native = KitharaPlayer(config: .init(store: AssetStore(root: cacheURL.path)))
        native.isMuted = true
        return (KitharaAudioPlayer(player: native), cacheURL)
    }
}

@MainActor
private func parityItem(
    _ backend: DemoBackend,
    url: URL,
    audioId: TrackId,
    uuid: Int64
) -> any AudioPlayerItemProtocol {
    switch backend {
    case .avPlayer:
        AVAudioItem(url: url, audioId: audioId, uuid: uuid)
    case .kithara:
        KitharaAudioItem(KitharaPlayerItem(url: url.absoluteString, audioId: audioId, uuid: uuid))
    }
}

@MainActor
private final class ParityFacts {
    var rates: [Float] = []
    var loadResult: AudioPlayer.ItemLoadResult?
    var seekCompletions = 0
    var lastSeekSucceeded = false
    var lowestPlayingTime: Double?
    var firstRanges: [ItemLoadedRange] = []
    var secondRanges: [ItemLoadedRange] = []

    func recordRate(_ rate: Float) {
        rates.append(rate)
    }

    func recordPlayingTime(_ time: Double) {
        guard time > 0 else { return }
        lowestPlayingTime = min(lowestPlayingTime ?? time, time)
    }
}
