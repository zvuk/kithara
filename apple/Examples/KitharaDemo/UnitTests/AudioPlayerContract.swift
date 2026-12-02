@testable import KitharaDemo
import Combine
import Foundation
@testable import Kithara
import class KitharaFFI.AudioPlayerItem
import RxSwift
import Testing

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Invalid replacement ordinals throw without changing the queue", arguments: [-1, Int(UInt32.max) + 1])
    func invalidReplacementOrdinalThrows(index: Int) throws {
        let player = KitharaPlayer()
        defer { player.stop() }
        let item = KitharaPlayerItem(url: "https://example.test/unused.mp3")
        #expect(throws: KitharaError.self) { try player.replaceItem(at: index, with: item) }
        #expect(player.items().isEmpty)
    }

    @MainActor
    @Test("AV retains queued predecessors until play and preserves their order")
    func avPredecessorsDoNotAnnounceEndAndPlayInOrder() async throws {
        let player = AVQueuePlayerAdapter()
        defer { player.stop() }
        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let items = (1...4).map { contractItem(.avPlayer, url: url, uuid: Int64($0)) }
        let facts = ContractFacts()
        let subscription = player.eventPublisher.sink { event in
            if case .queueEnded = event { facts.ended += 1 }
            if case .currentItemChanged(let id) = event { facts.current = player.currentAudioItem?.uuid; if id == nil { facts.ready += 1 } }
        }
        defer { subscription.cancel() }
        for item in items { player.insert(item, after: nil) }
        try #require(await contractFact { facts.current != nil })
        player.remove(items[0])
        try #require(await contractFact { facts.ready > 0 })
        #expect(facts.ended == 0)
        #expect(player.items().map(\.uuid) == [4, 3, 2])
        player.play()
        try #require(await contractFact { player.currentAudioItem?.uuid == 4 })
        #expect(player.items().map(\.uuid) == [4, 3, 2])
    }

    @MainActor
    @Test("A live item publishes current on readiness without a duration")
    func liveReadinessPublishesCurrentWithoutDuration() async throws {
        let url = try await TestServerFixture.pacedHlsMasterURL(live: true).absoluteString
        let item = KitharaAudioItem(KitharaPlayerItem(inner: KitharaFFI.AudioPlayerItem(config: .init(
            abrMode: nil, beatGrid: nil, audioId: 901, headers: nil, uuidI64: 901, url: url,
            isLiveStream: true, preferredPeakBitrate: 0, preferredPeakBitrateExpensive: 0
        ))))
        let player = KitharaAudioPlayer(player: KitharaPlayer())
        defer { player.stop() }
        let facts = ContractFacts()
        let bag = DisposeBag()
        var durationAtPublication: Double?
        player.rxCurrentAudioItem.subscribe(onNext: { value in
            if let value, durationAtPublication == nil { durationAtPublication = value.durationSec; facts.current = value.uuid }
        }).disposed(by: bag)
        player.insert(item, after: nil)
        try #require(await contractFact { facts.current == item.uuid })
        #expect(item.isLiveStream)
        #expect(durationAtPublication == 0)
    }

    @MainActor
    @Test("Both adapters preserve occurrence identity, queue order and reset", arguments: DemoBackend.allCases)
    func audioPlayerQueueContract(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let first = contractItem(backend, url: url, uuid: 1)
        let second = contractItem(backend, url: url, uuid: 2)
        let head = contractItem(backend, url: url, uuid: 3)
        player.insert(first, after: nil)
        player.insert(second, after: first)
        let current = try #require(player.currentAudioItem?.uuid)
        player.insert(head, after: nil)
        #expect(player.items().map(\.uuid) == [3, 1, 2])
        #expect(player.currentAudioItem?.uuid == current)
        #expect(first.audioId == second.audioId)
        #expect(first.uuid != second.uuid)
        player.remove(head)
        #expect(player.items().map(\.uuid) == [1, 2])
        player.volume = 0.4
        try #require(await contractFact { abs(player.volume - 0.4) < 0.001 })
        player.playingRate = 1.5
        try #require(await contractFact { player.playingRate == 1.5 })
        player.pause()
        #expect(player.playingRate == 1.5)
        player.stop()
        #expect(player.items().isEmpty)
        #expect(player.currentAudioItem == nil)
        #expect(player.currentTime == 0)
        #expect(player.playingRate == 1.5)
    }

    @MainActor
    @Test("Inserting among occurrences before current preserves playback selection", arguments: DemoBackend.allCases)
    func insertingBeforeCurrentPreservesSelection(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let items = (1...5).map { contractItem(backend, url: url, uuid: Int64($0)) }
        player.insert(items[0], after: nil)
        player.insert(items[1], after: items[0])
        let current = try #require(player.currentAudioItem?.uuid)
        player.insert(items[2], after: nil)
        player.insert(items[3], after: nil)
        player.insert(items[4], after: items[2])
        #expect(player.items().map(\.uuid) == [4, 3, 5, 1, 2])
        #expect(player.currentAudioItem?.uuid == current)
        player.remove(items[2])
        #expect(player.items().map(\.uuid) == [4, 5, 1, 2])
        #expect(player.currentAudioItem?.uuid == current)
    }

    @MainActor
    @Test("Both adapters report readiness, progress, pause and one seek completion", arguments: DemoBackend.allCases)
    func audioPlayerPlaybackContract(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let item = contractItem(backend, url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3"), uuid: 10)
        let facts = ContractFacts()
        let bag = DisposeBag()
        item.rxReadyToPlay.observe(on: MainScheduler.instance).subscribe(onNext: { facts.ready += 1 }).disposed(by: bag)
        item.rxBufferLoadedRanges.observe(on: MainScheduler.instance).subscribe(onNext: { facts.ranges = $0 }).disposed(by: bag)
        player.rxCurrentAudioItem.observe(on: MainScheduler.instance).subscribe(onNext: { facts.current = $0?.uuid }).disposed(by: bag)
        player.rxRate.observe(on: MainScheduler.instance).subscribe(onNext: { facts.rate = $0 }).disposed(by: bag)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { facts.ready > 0 && facts.current == 10 && player.currentTime > 0.1 })
        #expect(item.durationSec > 1)
        try #require(await contractFact { !facts.ranges.isEmpty })
        #expect(item.isPlayable(progress: PlaybackProgress(value: 0, time: facts.ranges[0].start, duration: item.durationSec), and: facts.ranges))
        item.load().subscribe(onNext: { facts.playable = $0.isPlayable }).disposed(by: bag)
        try #require(await contractFact { facts.playable })
        player.pause()
        try #require(await contractFact { facts.rate == 0 })
        player.playingRate = 1.25
        try #require(await contractFact { player.playingRate == 1.25 })
        player.seek(to: 2, tolerance: 0) { success in
            Task { @MainActor in facts.completions += 1; facts.seekSucceeded = success }
        }
        try #require(await contractFact { facts.completions == 1 })
        #expect(facts.seekSucceeded)
        try #require(await contractFact { abs(player.currentTime - 2) < 0.15 })
        player.removeAllItems()
        #expect(player.currentTime == 0)
        #expect(facts.completions == 1)
    }

    @MainActor
    @Test("Both adapters let their queue advance once at natural end", arguments: DemoBackend.allCases)
    func audioPlayerEndContract(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let first = contractItem(backend, url: try TestServerFixture.signal("signal_wav_silence_1s.wav"), uuid: 20)
        let next = contractItem(backend, url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3"), uuid: 21)
        let facts = ContractFacts()
        let bag = DisposeBag()
        first.rxDidReachEnd.observe(on: MainScheduler.instance).subscribe(onNext: { facts.ended += 1 }).disposed(by: bag)
        player.rxCurrentAudioItem.observe(on: MainScheduler.instance).subscribe(onNext: { facts.current = $0?.uuid }).disposed(by: bag)
        player.insert(first, after: nil)
        player.insert(next, after: first)
        player.play()
        try #require(await contractFact { facts.current == 21 && player.currentTime > 0.1 && facts.ended == 1 })
        #expect(player.currentAudioItem?.uuid == 21)
        #expect(facts.ended == 1)
    }

    @MainActor
    @Test("Both adapters attribute a network failure to the recording", arguments: DemoBackend.allCases)
    func audioPlayerErrorContract(backend: DemoBackend) async throws {
        let fixture = try await TestServerFixture.registerBehavior(.init(content: .status(code: 403), delivery: .normal))
        let player = contractPlayer(backend)
        defer { player.stop() }
        let item = contractItem(backend, url: fixture.childURL("refused.mp3"), uuid: 30)
        let facts = ContractFacts()
        let bag = DisposeBag()
        player.rxError.observe(on: MainScheduler.instance).subscribe(onNext: { facts.failure = $0 }).disposed(by: bag)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { facts.failure != nil })
        #expect(facts.failure?.audioId == item.audioId)
        #expect(facts.failure?.message.isEmpty == false)
    }

    @MainActor
    @Test("Both adapters report a buffer stall after established playback", arguments: DemoBackend.allCases)
    func audioPlayerStallContract(backend: DemoBackend) async throws {
        try await TestServerFixture.withRestoredNetwork {
            let source = try await TestServerFixture.pacedHlsMasterURL()
            let player = contractPlayer(backend)
            defer { player.stop() }
            let item = contractItem(backend, url: source, uuid: 40)
            let facts = ContractFacts()
            let bag = DisposeBag()
            player.insert(item, after: nil)
            player.play()
            try #require(await contractFact { player.currentTime > 0.1 }, "the track played before starving")
            let observation = item.eventPublisher.receive(on: DispatchQueue.main).sink { event in
                if case .underrunStarted(let position) = event { facts.underruns.append(position) }
            }
            defer { observation.cancel() }
            item.rxDidStall.observe(on: MainScheduler.instance).subscribe(onNext: { facts.stalled += 1 }).disposed(by: bag)
            try await TestServerFixture.setNetwork(.unavailable)
            let notified = await contractFact { facts.stalled > 0 && (backend == .avPlayer || !facts.underruns.isEmpty) }
            try #require(notified, "stall notifications: \(facts.stalled), native starts: \(facts.underruns), time: \(player.currentTime)")
            let stalledAt = player.currentTime
            try await TestServerFixture.setNetwork(.online)
            try #require(await contractFact { player.currentTime > stalledAt + 0.1 }, "playback recovered from the observed stall")
            #expect(facts.stalled == 1, "one starvation produces one public stall")
            if backend == .kithara { #expect(facts.underruns.count == 1) }
            #expect(player.currentAudioItem?.uuid == item.uuid)
        }
    }

    @MainActor
    @Test("Both adapters publish the applied HLS bitrate", arguments: DemoBackend.allCases)
    func audioPlayerBitrateContract(backend: DemoBackend) async throws {
        let source = try await TestServerFixture.pacedHlsMasterURL(chunk: 65_536, delayMilliseconds: 1)
        let player = contractPlayer(backend)
        defer { player.stop() }
        let item = contractItem(backend, url: source, uuid: 50)
        let facts = ContractFacts()
        let bag = DisposeBag()
        item.rxBitrate.observe(on: MainScheduler.instance).subscribe(onNext: { facts.bitrate = $0 }).disposed(by: bag)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { facts.bitrate > 0 && player.currentTime > 0.1 })
        #expect(player.currentAudioItem?.uuid == item.uuid)
    }

    @MainActor
    @Test("Default Next cuts and explicit Crossfade fades while SYNC is off")
    func nextTransitionIsExplicitAndIndependentOfSync() async throws {
        let player = KitharaPlayer(config: .init(store: AssetStore(), crossfadeSettings: try CrossfadeSettings(duration: 0.5)))
        defer { player.stop() }
        let source = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        let items = (101...103).map { KitharaPlayerItem(url: source, audioId: $0, uuid: Int64($0)) }
        let facts = ContractFacts()
        let subscription = player.eventPublisher.receive(on: DispatchQueue.main).sink { event in
            switch event {
            case .crossfadeStarted: facts.crossfades += 1
            case .currentItemChanged(let id): if let id { facts.crossfadesAtItem[id] = facts.crossfades }
            default: break
            }
        }
        defer { subscription.cancel() }
        #expect(!player.synchronization.requested)
        for item in items { try player.append(item) }
        player.play()
        try #require(await contractFact { player.currentTime > 0.1 && items[1].durationSec > 0 })
        try player.next()
        try #require(await contractFact { facts.crossfadesAtItem[102] != nil && player.currentTime > 0.1 })
        #expect(facts.crossfadesAtItem[102] == 0)
        try player.next(transition: .crossfade)
        try #require(await contractFact { facts.crossfadesAtItem[103] != nil && player.currentTime > 0.1 })
        #expect(facts.crossfadesAtItem[103] == 1)
        #expect(!player.synchronization.requested)
    }

    @MainActor
    @Test("Rapid backend changes retain the confirmed seekable position")
    func backendSwitchingPreservesTheConfirmedSeekablePosition() async throws {
        let (model, tracks) = try makeCombineModel()
        defer { model.stop() }
        let (first, second) = (tracks[0], tracks[1])
        model.togglePlayPause()
        try #require(await contractFact { model.currentTime > 0.75 && model.canSeek })
        model.player.pause()
        let retained = model.player.currentTime
        model.setBackend(.avPlayer)
        model.setBackend(.kithara)
        let restored = await contractFact { model.canSeek && abs(model.player.currentTime - retained) < 0.15 }
        try #require(restored, "saved: \(retained), actual: \(model.player.currentTime), error: \(model.errorMessage ?? "none")")
        #expect(model.playlist.map(\.id) == [first.id, second.id])
        #expect(model.player.items().map(\.uuid) == [first.id, second.id])
        #expect(!model.isPlaying)
    }

    @MainActor
    @Test("Switching the last or empty window preserves controls and removal", arguments: DemoBinding.allCases)
    func switchingLastAndEmptyWindowPreservesControls(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding)
        defer { model.stop() }
        model.volume = 0.4
        model.commitVolume()
        model.selectTrack(tracks[1].id)
        try #require(await contractFact { model.currentTime > 0.1 && model.canSeek })
        model.setRate(1.25)
        try #require(await contractFact { model.player.playingRate == 1.25 })
        model.player.pause()
        try #require(await contractFact { !model.isPlaying })
        model.setBackend(.avPlayer)
        try #require(await contractFact { model.canSeek && model.currentTrackId == tracks[1].id })
        #expect(!model.isPlaying)
        #expect(model.player.playingRate == 1.25)
        #expect(model.volume == 0.4)
        #expect(model.player.volume == 0)
        model.playNext()
        #expect(model.player.currentAudioItem?.uuid == tracks[1].id)
        #expect(model.player.items().map(\.uuid) == [tracks[1].id])
        model.removeTrack(tracks[1].id)
        try #require(await contractFact { model.player.currentAudioItem?.uuid == tracks[0].id })
        model.removeTrack(tracks[0].id)
        model.setBackend(.kithara)
        #expect(model.playlist.isEmpty)
        #expect(model.player.items().isEmpty)
        #expect(model.currentTrackId == nil)
        #expect(!model.isPlaying)
    }

    @MainActor
    @Test("Outgoing retirement does not depend on SYNC/current callback order", arguments: DemoBinding.allCases, [true, false])
    func handoverObservationsRetireOutgoingInEitherOrder(binding: DemoBinding, observationFirst: Bool) async throws {
        let (model, tracks) = try makeModel(binding: binding)
        defer { model.stop() }
        let (first, second) = (tracks[0], tracks[1])
        model.togglePlayPause()
        let native = try #require(model.kithara)
        try #require(await contractFact { native.currentTime > 0.1 && (native.items().last?.durationSec ?? 0) > 0 })
        model.clearBindings()
        model.handlePlayerEvent(.crossfadeStarted(settings: try CrossfadeSettings(duration: 0)))
        try native.next(transition: .cut)
        try #require(await contractFact {
            let state = native.synchronization
            return native.currentAudioItem?.uuid == second.id
                && state.tracks.contains(where: { $0.uuid == second.id })
                && !state.tracks.contains(where: { $0.uuid == first.id })
        })
        let observation = PlayerEvent.synchronizationChanged(native.synchronization)
        let current = PlayerEvent.currentItemChanged(itemId: second.audioId)
        for event in observationFirst ? [observation, current] : [current, observation] {
            model.handlePlayerEvent(event)
        }
        #expect(model.currentTrackId == second.id)
        #expect(model.outgoingTrackId == nil)
        #expect(model.player.items().map(\.uuid) == [second.id])
    }

    @MainActor
    @Test("Ready before duration retains the pending restore position")
    func readyBeforeDurationRetainsThePendingRestore() async throws {
        let (model, tracks) = try makeCombineModel(tracks: 1)
        defer { model.stop() }
        let first = tracks[0]
        model.togglePlayPause()
        try #require(await contractFact { model.currentTime > 0.75 && model.canSeek })
        model.player.pause()
        let retained = model.player.currentTime
        model.setBackend(.avPlayer)
        model.setBackend(.kithara)
        model.clearBindings()
        try #require(await contractFact { model.player.currentAudioItem?.uuid == first.id && (model.player.currentAudioItem?.durationSec ?? 0) > 0 })
        let item = try #require(model.player.currentAudioItem)
        model.duration = nil
        #expect(!model.canSeek)
        model.handleItemEvent(.statusChanged(status: .readyToPlay), item: item)
        model.handleItemEvent(.durationChanged(seconds: item.durationSec), item: item)
        try #require(await contractFact { abs(model.player.currentTime - retained) < 0.15 })
        #expect(!model.isPlaying)
    }

    @MainActor
    @Test("Backend switching preserves occurrences and ignores a retired seek")
    func switchingDemoBackendRetiresOldCallbacks() async throws {
        let (model, tracks) = try makeCombineModel()
        defer { model.stop() }
        let (first, second) = (tracks[0], tracks[1])
        model.togglePlayPause()
        try #require(await contractFact { model.currentTime > 0.1 && model.canSeek })
        model.onSeekStarted()
        model.onSeekEnded(2)
        model.setBackend(.avPlayer)
        model.setBackend(.kithara)
        try #require(await contractFact { model.player.currentAudioItem?.uuid == first.id && model.canSeek })
        #expect(model.playlist.map(\.id) == [first.id, second.id])
        #expect(!model.isPlaying)
        #expect(!model.isSeeking)
        #expect(model.player.items().map(\.uuid) == [first.id, second.id])
        model.setBackend(.avPlayer)
        model.setSync(true)
        model.setTempo(150)
        #expect(!model.supportsDJ)
        #expect(model.appliedTempo == nil)
    }
}

@MainActor
private func makeCombineModel(tracks count: Int = 2) throws -> (PlayerViewModelCombine, [PlaylistEntry]) {
    let model = PlayerViewModelCombine(loadPlaylist: false)
    let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
    let tracks = try (0..<count).map { _ in try #require(model.appendTrack(url: url, autoPlay: false)) }
    model.setSync(false)
    return (model, tracks)
}

@MainActor
private func contractPlayer(_ backend: DemoBackend) -> any AudioPlayerProtocol {
    switch backend {
    case .kithara: return KitharaAudioPlayer(player: KitharaPlayer(config: .init(store: AssetStore())))
    case .avPlayer: return AVQueuePlayerAdapter()
    }
}

@MainActor
private func contractItem(_ backend: DemoBackend, url: URL, uuid: Int64) -> any AudioPlayerItemProtocol {
    switch backend {
    case .kithara: return KitharaAudioItem(KitharaPlayerItem(url: url.absoluteString, audioId: 42, uuid: uuid))
    case .avPlayer: return AVAudioItem(url: url, audioId: 42, uuid: uuid)
    }
}

@MainActor
private final class ContractFacts {
    var ready = 0
    var current: Int64?
    var rate: Float = 0
    var ranges: [ItemLoadedRange] = []
    var playable = false
    var completions = 0
    var seekSucceeded = false
    var ended = 0
    var failure: PlayerFailure?
    var stalled = 0
    var underruns: [UInt64] = []
    var bitrate: Int32 = 0
    var crossfades = 0
    var crossfadesAtItem: [TrackId: Int] = [:]
}

@MainActor
func contractFact(_ predicate: () -> Bool) async -> Bool {
    let deadline = ContinuousClock.now.advanced(by: .seconds(20))
    while ContinuousClock.now < deadline {
        if predicate() { return true }
        try? await Task.sleep(for: .milliseconds(20))
    }
    return predicate()
}
