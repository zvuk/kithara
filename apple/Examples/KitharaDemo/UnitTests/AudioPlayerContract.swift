@preconcurrency import AVFoundation
@testable import KitharaDemo
import Combine
import Foundation
@testable import Kithara
import class KitharaFFI.AudioPlayerItem
import RxSwift
import Testing

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Item preparation observable matches the client AV load", arguments: DemoBackend.allCases, [false, true])
    func itemPreparationObservableMatchesAVPlayer(backend: DemoBackend, failed: Bool) async throws {
        let content: TestServerFixture.Content = failed
            ? .status(code: 404)
            : .signal(name: "signal_mp3_sine440_60s.mp3", shape: .tagged)
        let fixture = try await TestServerFixture.registerBehavior(.init(content: content, delivery: .normal))
        let url = fixture.childURL("metadata.mp3")
        let loading = contractItem(backend, url: url, uuid: 590).load()
        var events: [Event<AudioPlayer.ItemLoadResult>] = []
        let observation = loading.materialize()
            .observe(on: MainScheduler.instance)
            .subscribe(onNext: { events.append($0) })
        defer { observation.dispose() }
        try #require(await contractFact { events.last?.isStopEvent == true })
        if failed {
            if backend == .avPlayer {
                try #require(events.count == 1)
                guard case .error(let error) = events[0] else {
                    Issue.record("Metadata request failure must terminate load with an error")
                    return
                }
                #expect((error as NSError).domain == NSURLErrorDomain)
                #expect((error as NSError).code == NSURLErrorFileDoesNotExist)
            } else {
                try #require(events.count == 2)
                guard case .next(let result) = events[0] else {
                    Issue.record("Failed metadata probe must resolve with an unplayable result")
                    return
                }
                #expect(!result.isPlayable)
                #expect(!result.hasProtectedContent)
                #expect(events[1].isCompleted)
            }
        } else {
            try #require(events.count == 2)
            guard case .next(let result) = events[0] else {
                Issue.record("Successful metadata must produce a load result")
                return
            }
            #expect(result.isPlayable)
            #expect(!result.hasProtectedContent)
            #expect(events[1].isCompleted)
        }
    }

    @MainActor
    @Test("A successful seek clears the previous seek error", arguments: DemoBinding.allCases)
    func successfulSeekClearsPreviousError(binding: DemoBinding) async throws {
        let (model, _) = try makeModel(binding: binding)
        defer { model.stop() }
        model.togglePlayPause()
        try #require(await contractFact { model.canSeek && model.currentTime > 0.1 })
        model.errorMessage = "Seek failed"
        model.onSeekStarted()
        model.onSeekEnded(2)
        try #require(await contractFact { !model.isSeeking && model.player.currentTime >= 2 })
        #expect(model.errorMessage == nil)
    }

    @MainActor
    @Test("Selecting a row while paused starts it without a fade-in", arguments: DemoBinding.allCases)
    func pausedSelectionStartsWithoutCrossfade(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding)
        defer { model.stop() }
        model.player.pause()
        try #require(await contractFact { model.kithara?.currentRate == 0 && !model.isPlaying })
        let facts = ContractFacts()
        let observation = model.player.eventPublisher.sink { event in
            if case .crossfadeStarted = event { facts.crossfades += 1 }
        }
        defer { observation.cancel() }
        model.selectTrack(tracks[1].id)
        try #require(await contractFact { model.currentTrackId == tracks[1].id && model.currentTime > 0.1 })
        #expect(facts.crossfades == 0)
    }

    @MainActor
    @Test("AV Next reuses its preloaded occurrence and physical window", arguments: DemoBinding.allCases)
    func avNextRetainsThePreloadedItem(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding, tracks: 3)
        defer { model.stop() }
        model.setBackend(.avPlayer)
        try #require(await contractFact { model.currentTrackId == tracks[0].id })
        let incoming = try #require(model.player.items().last as? AVAudioItem)
        #expect(incoming.uuid == tracks[1].id)
        let generation = model.generation
        model.playNext()
        try #require(await contractFact { model.currentTrackId == tracks[1].id })
        #expect(model.generation == generation)
        #expect((model.player.currentAudioItem as? AVAudioItem)?.native === incoming.native)
        #expect(model.player.items().map(\.uuid) == [tracks[1].id, tracks[2].id])
    }

    @MainActor
    @Test("Repeated current-item publication preserves manual quality state", arguments: DemoBinding.allCases)
    func repeatedCurrentPublicationPreservesQuality(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding)
        defer { model.stop() }
        try #require(await contractFact { model.player.currentAudioItem?.uuid == tracks[0].id })
        model.currentVariantLabel = "192 kbps"
        model.abrIsAuto = false
        model.selectedVariantIndex = 1
        model.handlePlayerEvent(.currentItemChanged(itemId: tracks[0].audioId))
        #expect(model.currentVariantLabel == "192 kbps")
        #expect(!model.abrIsAuto)
        #expect(model.selectedVariantIndex == 1)
    }

    @MainActor
    @Test("A refused duplicate insertion keeps the accepted item's readiness observation")
    func refusedInsertionKeepsReadinessObservation() async throws {
        let fixture = try await TestServerFixture.registerBehavior(.init(content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged), delivery: .gated(afterBytes: 0)))
        let native = KitharaPlayer(config: .init(store: AssetStore()))
        native.isMuted = true
        let player = KitharaAudioPlayer(player: native)
        defer {
            player.stop()
            Task { @MainActor in try? await TestServerFixture.release(fixture) }
        }
        let item = KitharaAudioItem(KitharaPlayerItem(url: fixture.childURL("audio.mp3").absoluteString, audioId: 42, uuid: 1))
        let facts = ContractFacts()
        let ready = player.rxCurrentAudioItem.subscribe(onNext: { facts.current = $0?.uuid })
        let accepted = native.currentItemRepresentationPublisher(as: KitharaAudioItem.self)
            .receive(on: DispatchQueue.main).sink { value in
                if value?.uuid == item.uuid { facts.ready += 1 }
            }
        defer { ready.dispose(); accepted.cancel() }
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { facts.ready > 0 })
        try #require(try await contractFact { try await TestServerFixture.pending(fixture) > 0 })
        #expect(facts.current == nil)
        player.insert(item, after: nil)
        try await TestServerFixture.release(fixture)
        try #require(await contractFact { facts.current == item.uuid && item.durationSec > 0 })
        #expect(player.items().count == 1)
        #expect((player.currentAudioItem as? KitharaAudioItem) === item)
    }

    @MainActor
    @Test("A repeated current-item event retains a selection that is still loading", arguments: DemoBinding.allCases)
    func repeatedCurrentEventRetainsLoadingSelection(binding: DemoBinding) async throws {
        let fixture = try await TestServerFixture.registerBehavior(.init(content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged), delivery: .gated(afterBytes: 0)))
        let (model, tracks) = try makeModel(binding: binding)
        defer { model.stop() }
        let selected = try #require(model.appendTrack(url: fixture.childURL("loading.mp3").absoluteString, autoPlay: false))
        model.setCrossfadeEnabled(false)
        model.togglePlayPause()
        try #require(await contractFact { model.currentTime > 0.1 })
        model.selectTrack(selected.id)
        try #require(model.player.currentAudioItem?.uuid == tracks[0].id)
        model.handlePlayerEvent(.currentItemChanged(itemId: tracks[0].audioId))
        #expect(model.player.items().contains { $0.uuid == selected.id })
        try await TestServerFixture.release(fixture)
        try #require(await contractFact { model.currentTrackId == selected.id && model.currentTime > 0.1 })
    }

    @MainActor
    @Test("Stop retains the demo catalog and selection, and Play restarts it", arguments: DemoBinding.allCases)
    func stopRetainsDemoCatalog(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding)
        defer { model.stop() }
        let selected = tracks[1]
        model.selectTrack(selected.id)
        try #require(await contractFact { model.currentTrackId == selected.id && model.currentTime > 0.1 })
        model.stop()
        try #require(model.playlist.map(\.id) == tracks.map(\.id))
        #expect(model.currentTrackId == selected.id)
        #expect(!model.isPlaying)
        #expect(model.currentTime == 0)
        #expect(model.player.items().isEmpty)
        model.togglePlayPause()
        try #require(await contractFact { model.currentTrackId == selected.id && model.currentTime > 0.1 })
    }

    @MainActor
    @Test("AV retains queued predecessors until play and preserves their order")
    func avPredecessorsDoNotAnnounceEndAndPlayInOrder() async throws {
        let player = contractAVPlayer()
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
    @Test("AV bitrate ceilings reach current and queued predecessors")
    func avBitrateCeilingsReachPrecedingItems() throws {
        let player = contractAVPlayer()
        defer { player.stop() }
        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
        let items = (1...2).map { AVAudioItem(url: url, audioId: 42, uuid: Int64($0)) }
        for item in items { player.insert(item, after: nil) }
        player.updatePeakBitrate(wifi: 96_000, cellular: 48_000)
        for item in items {
            #expect(item.native.preferredPeakBitRate == 96_000)
            #expect(item.native.preferredPeakBitRateForExpensiveNetworks == 48_000)
        }
    }

    @MainActor
    @Test("A live item publishes current on readiness without a duration")
    func liveReadinessPublishesCurrentWithoutDuration() async throws {
        let url = try await TestServerFixture.pacedHlsMasterURL(live: true).absoluteString
        let item = KitharaAudioItem(KitharaPlayerItem(inner: KitharaFFI.AudioPlayerItem(config: .init(
            abrMode: nil, beatGrid: nil, audioId: 901, headers: nil, uuidI64: 901, url: url,
            isLiveStream: true, preferredPeakBitrate: 0, preferredPeakBitrateExpensive: 0
        ))))
        let native = KitharaPlayer()
        native.isMuted = true
        let player = KitharaAudioPlayer(player: native)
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
            let fixture = try await TestServerFixture.gatedHlsFixture()
            let apple: AVQueuePlayer? = backend == .avPlayer ? AVQueuePlayer() : nil
            apple?.isMuted = true
            let player: any AudioPlayerProtocol
            if let apple { player = AVQueuePlayerAdapter(player: apple) }
            else { player = contractPlayer(backend) }
            defer { player.stop() }
            let item = contractItem(backend, url: fixture.url, uuid: 40)
            let facts = ContractFacts()
            let bag = DisposeBag()
            player.rxRate.observe(on: MainScheduler.instance).subscribe(onNext: { facts.rate = $0 }).disposed(by: bag)
            player.rxError.observe(on: MainScheduler.instance).subscribe(onNext: { facts.failure = $0 }).disposed(by: bag)
            item.rxReadyToPlay.observe(on: MainScheduler.instance).subscribe(onNext: { facts.ready += 1 }).disposed(by: bag)
            item.rxBufferLoadedRanges.observe(on: MainScheduler.instance).subscribe(onNext: { facts.ranges = $0 }).disposed(by: bag)
            player.insert(item, after: nil)
            player.play()
            try #require(await contractFact { player.currentTime > 0.1 }, "playback precondition: ready=\(facts.ready), ranges=\(facts.ranges), duration=\(item.durationSec), error=\(facts.failure?.message ?? "none")")
            // Exhaust the available prefix before AV expires its held segment request.
            player.seek(to: 9, tolerance: 0) { facts.seekSucceeded = $0; facts.completions += 1 }
            try #require(await contractFact { facts.completions == 1 && facts.seekSucceeded }, "seek: completions=\(facts.completions), succeeded=\(facts.seekSucceeded), time=\(player.currentTime)")
            player.play()
            try #require(await contractFact { player.currentTime > 9.1 })
            let observation = item.eventPublisher.receive(on: DispatchQueue.main).sink { event in
                if case .underrunStarted(let position) = event { facts.underruns.append(position) }
            }
            defer { observation.cancel() }
            item.rxDidStall.observe(on: MainScheduler.instance).subscribe(onNext: { facts.stalled += 1 }).disposed(by: bag)
            #expect(!fixture.withheld.isEmpty)
            let notified = await contractFact { facts.stalled > 0 && (backend == .avPlayer || !facts.underruns.isEmpty) }
            try #require(notified, "stall notifications: \(facts.stalled), native starts: \(facts.underruns), time: \(player.currentTime)")
            let stalledAt = player.currentTime
            var pending = 0
            var requested = 0
            for handle in fixture.withheld {
                pending += try await TestServerFixture.pending(handle)
                requested += try await TestServerFixture.requested(handle)
            }
            try #require(pending > 0, "withheld media: pending=\(pending), requested=\(requested), ready=\(facts.ready), ranges=\(facts.ranges), rate=\(facts.rate)")
            for handle in fixture.withheld { try await TestServerFixture.release(handle) }
            try #require(await contractFact { player.currentTime > stalledAt + 0.1 }, "recovery: current=\(player.currentTime), stalled=\(stalledAt), rate=\(facts.rate), ready=\(facts.ready), ranges=\(facts.ranges), error=\(facts.failure?.message ?? "none"), av=\(String(describing: apple?.timeControlStatus)), wait=\(String(describing: apple?.reasonForWaitingToPlay)), item=\(String(describing: apple?.currentItem?.status))")
            #expect(facts.stalled == 1, "one starvation produces one public stall")
            if backend == .kithara { #expect(facts.underruns.count == 1) }
            #expect(player.currentAudioItem?.uuid == item.uuid)
        }
    }

    @MainActor
    @Test("Both adapters publish the applied HLS bitrate and keep advancing from a fresh source", arguments: DemoBackend.allCases)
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
        try #require(await contractFact { player.currentTime > 0.75 })
    }

    @MainActor
    @Test("Playlist selection crossfades, and disabling retains the configured 32-second transition", arguments: DemoBinding.allCases)
    func demoSelectionHonorsCrossfadeSwitch(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding, tracks: 4)
        defer { model.stop() }
        model.setCrossfade(duration: 32, curve: .linear, depth: 0.6, pivot: 0.3)
        let native = try #require(model.kithara)
        #expect(model.crossfadeDuration == 32)
        #expect(native.crossfadeSettings.duration == .seconds(32))
        model.setCrossfadeEnabled(false)
        try #require(await contractFact { native.crossfadeSettings.duration == .seconds(0) })
        #expect(!model.canConfigureCrossfade)
        #expect(model.crossfadeDuration == 32)
        model.setBackend(.avPlayer)
        model.setBackend(.kithara)
        let restored = try #require(model.kithara)
        #expect(restored.crossfadeSettings.duration == .seconds(0))
        #expect(model.crossfadeDuration == 32)
        #expect(model.crossfadeCurve == .linear)
        #expect(model.crossfadeDepth == 0.6)
        #expect(model.crossfadePivot == 0.3)
        model.setCrossfadeEnabled(true)
        #expect(model.canConfigureCrossfade)
        #expect(restored.crossfadeSettings.duration == .seconds(32))
        #expect(restored.crossfadeSettings.curve == .linear)
        #expect(restored.crossfadeSettings.depth == 0.6)
        #expect(restored.crossfadeSettings.position == 0.3)
        model.setCrossfadeDuration(0.5)
        model.setSync(false)
        let facts = ContractFacts()
        let observation = model.player.eventPublisher.sink { event in
            if case .crossfadeStarted = event { facts.crossfades += 1 }
        }
        defer { observation.cancel() }
        model.togglePlayPause()
        try #require(await contractFact { model.currentTime > 0.1 })
        model.selectTrack(tracks[2].id)
        try #require(await contractFact { model.currentTrackId == tracks[2].id && facts.crossfades == 1 })
        try #require(await contractFact { model.outgoingTrackId == nil })
        model.setCrossfadeEnabled(false)
        model.selectTrack(tracks[0].id)
        let selected = await contractFact { model.currentTrackId == tracks[0].id && model.currentTime > 0.1 }
        try #require(selected, "selected: \(String(describing: model.currentTrackId)), native: \(String(describing: model.player.currentAudioItem?.uuid)), time: \(model.currentTime), native time: \(model.player.currentTime), queue: \(model.player.items().map(\.uuid)), error: \(model.errorMessage ?? "none")")
        #expect(facts.crossfades == 1)
        #expect(model.crossfadeDuration == 0.5)
        #expect(!restored.synchronization.requested)
    }

    @MainActor
    @Test("Rapid backend changes retain the confirmed seekable position", arguments: DemoBinding.allCases)
    func backendSwitchingPreservesTheConfirmedSeekablePosition(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding)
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
        model.handlePlayerEvent(.crossfadeStarted(settings: try CrossfadeSettings(duration: .seconds(0))))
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
    @Test("Ready before duration retains the pending restore position", arguments: DemoBinding.allCases)
    func readyBeforeDurationRetainsThePendingRestore(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding, tracks: 1)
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
    @Test("Backend switching preserves occurrences and ignores a retired seek", arguments: DemoBinding.allCases)
    func switchingDemoBackendRetiresOldCallbacks(binding: DemoBinding) async throws {
        let (model, tracks) = try makeModel(binding: binding)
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

    @MainActor
    @Test("A late rxRate subscriber receives the current playing and paused rate", arguments: DemoBackend.allCases)
    func lateRateSubscriberReceivesCurrentRate(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let item = contractItem(backend, url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3"), uuid: 589)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { player.currentTime > 0.15 })
        let bag = DisposeBag()
        let playing = ContractFacts()
        player.rxRate.observe(on: MainScheduler.instance).subscribe(onNext: { playing.rates.append($0) }).disposed(by: bag)
        try #require(await contractFact { playing.rates.first.map { abs($0 - 1) < 0.05 } ?? false })
        player.pause()
        try #require(await contractFact { abs(playing.rates.last ?? 1) < 0.01 })
        let paused = ContractFacts()
        player.rxRate.observe(on: MainScheduler.instance).subscribe(onNext: { paused.rates.append($0) }).disposed(by: bag)
        try #require(await contractFact { !paused.rates.isEmpty })
        #expect(abs(try #require(paused.rates.first)) < 0.01)
        player.playingRate = 1.5
        player.play()
        try #require(await contractFact { abs((paused.rates.last ?? 0) - 1.5) < 0.05 })
    }

    @MainActor
    @Test("A duplicate pause freezes the timeline and preserves playingRate", arguments: DemoBackend.allCases)
    func duplicatePauseFreezesTimelineAndPreservesPlayingRate(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let item = contractItem(backend, url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3"), uuid: 595)
        let facts = ContractFacts()
        let bag = DisposeBag()
        player.rxRate.observe(on: MainScheduler.instance).subscribe(onNext: { facts.rates.append($0) }).disposed(by: bag)
        player.playingRate = 1.25
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { player.currentTime > 0.25 && abs((facts.rates.last ?? 0) - 1.25) < 0.05 })
        player.pause()
        try #require(await contractFact { abs(facts.rates.last ?? 1) < 0.01 })
        player.pause()
        let pausedAt = player.currentTime
        try await Task.sleep(for: .milliseconds(350))
        #expect(abs(player.currentTime - pausedAt) < 0.05)
        #expect(abs(player.playingRate - 1.25) < 0.01)
        #expect(abs(facts.rates.last ?? 1) < 0.01)
        player.play()
        try #require(await contractFact { player.currentTime > pausedAt + 0.15 && abs((facts.rates.last ?? 0) - 1.25) < 0.05 })
        #expect(player.currentAudioItem?.uuid == item.uuid)
    }

    @MainActor
    @Test("A load before insertion and a saved-position seek start from the restored offset", arguments: DemoBackend.allCases)
    func preInsertLoadAndSavedPositionRestore(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let item = contractItem(backend, url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3"), uuid: 590)
        let facts = ContractFacts()
        let bag = DisposeBag()
        item.load().observe(on: MainScheduler.instance).subscribe(onNext: { facts.loadResult = $0 }).disposed(by: bag)
        try #require(await contractFact { facts.loadResult != nil })
        let loaded = try #require(facts.loadResult)
        #expect(loaded.isPlayable)
        #expect(!loaded.hasProtectedContent)
        player.insert(item, after: nil)
        try #require(player.currentAudioItem?.uuid == item.uuid)
        player.seek(to: 4, tolerance: nil) { success in
            Task { @MainActor in facts.completions += 1; facts.seekSucceeded = success }
        }
        try #require(await contractFact { facts.completions == 1 })
        #expect(facts.seekSucceeded)
        player.play()
        try #require(await contractFact {
            let time = player.currentTime
            if time > 0 { facts.lowestTime = min(facts.lowestTime ?? time, time) }
            return time >= 4.5
        })
        #expect((facts.lowestTime ?? 0) >= 3.5)
    }

    @MainActor
    @Test("Loaded ranges keep updating for the item that becomes current after a switch", arguments: DemoBackend.allCases)
    func loadedRangesTrackActiveItemAfterSwitch(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let firstSource = try await TestServerFixture.registerBehavior(.init(content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged), delivery: .throttle(chunk: 32_768, delayMilliseconds: 20)))
        // The slower source keeps the next item downloading after the switch.
        let nextSource = try await TestServerFixture.registerBehavior(.init(content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged), delivery: .throttle(chunk: 16_384, delayMilliseconds: 50)))
        let first = contractItem(backend, url: firstSource.childURL("first.mp3"), uuid: 5941)
        let next = contractItem(backend, url: nextSource.childURL("next.mp3"), uuid: 5942)
        let facts = ContractFacts()
        let bag = DisposeBag()
        first.rxBufferLoadedRanges.observe(on: MainScheduler.instance).subscribe(onNext: { facts.ranges = $0 }).disposed(by: bag)
        next.rxBufferLoadedRanges.observe(on: MainScheduler.instance).subscribe(onNext: { ranges in
            facts.nextRanges = ranges
            facts.nextRangeEmissions += 1
        }).disposed(by: bag)
        player.insert(first, after: nil)
        player.insert(next, after: first)
        player.play()
        try #require(await contractFact { player.currentAudioItem?.uuid == first.uuid && player.currentTime > 0.1 && !facts.ranges.isEmpty })
        let emissionsAtSwitch = facts.nextRangeEmissions
        player.advanceToNextItem()
        let updated = await contractFact {
            player.currentAudioItem?.uuid == next.uuid && player.currentTime > 0.1
                && facts.nextRangeEmissions > emissionsAtSwitch
                && facts.nextRanges.contains { $0.start + $0.duration > player.currentTime }
        }
        try #require(updated, "emissions: \(emissionsAtSwitch) -> \(facts.nextRangeEmissions), ranges: \(facts.nextRanges), time: \(player.currentTime)")
    }

    @MainActor
    @Test("Changing playingRate during playback scales media velocity", arguments: DemoBackend.allCases)
    func changingPlayingRateDuringPlaybackUpdatesVelocity(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let item = contractItem(backend, url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3"), uuid: 602)
        let facts = ContractFacts()
        let bag = DisposeBag()
        player.rxRate.observe(on: MainScheduler.instance).subscribe(onNext: { facts.rates.append($0) }).disposed(by: bag)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { player.currentTime > 0.2 && abs((facts.rates.last ?? 0) - 1) < 0.05 })
        let normal = try await MediaTimeMeasurement.measure { player.currentTime }
        try #require(normal.mediaAdvance > 0, "precondition: media time did not advance at rate 1.0")
        player.playingRate = 2
        try #require(await contractFact { abs((facts.rates.last ?? 0) - 2) < 0.1 })
        let fast = try await MediaTimeMeasurement.measure { player.currentTime }
        let observed = fast.mediaVelocity / normal.mediaVelocity
        #expect(abs(observed - 2) <= 0.2, "media velocity changed by \(observed)x; normal advanced \(normal.mediaAdvance)s in \(normal.elapsedSeconds)s, fast advanced \(fast.mediaAdvance)s in \(fast.elapsedSeconds)s")
        player.playingRate = 1
        try #require(await contractFact { abs((facts.rates.last ?? 0) - 1) < 0.1 })
    }

    @MainActor
    @Test("Setting playingRate while playing updates the getter and the live rate", arguments: DemoBackend.allCases)
    func settingPlayingRateWhilePlayingReflectsImmediately(backend: DemoBackend) async throws {
        let player = contractPlayer(backend)
        defer { player.stop() }
        let item = contractItem(backend, url: try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3"), uuid: 1258)
        let facts = ContractFacts()
        let bag = DisposeBag()
        player.rxRate.observe(on: MainScheduler.instance).subscribe(onNext: { facts.rates.append($0) }).disposed(by: bag)
        player.insert(item, after: nil)
        player.play()
        try #require(await contractFact { player.currentAudioItem?.uuid == item.uuid && player.currentTime > 0.2 })
        for target: Float in [1.5, 0.75, 1] {
            player.playingRate = target
            #expect(abs(player.playingRate - target) < 0.01)
            let live = await contractFact { abs((facts.rates.last ?? 0) - target) < 0.05 }
            try #require(live, "requested \(target), live rates: \(facts.rates)")
        }
    }
}

enum DemoBinding: CaseIterable { case combine, rx }

@MainActor
private func makeModel(binding: DemoBinding, tracks count: Int = 2) throws -> (PlayerViewModelBase, [PlaylistEntry]) {
    let model: PlayerViewModelBase = binding == .combine ? PlayerViewModelCombine(loadPlaylist: false) : PlayerViewModelRx(loadPlaylist: false)
    model.toggleMute()
    model.kithara?.isMuted = true
    let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
    let tracks = try (0..<count).map { _ in try #require(model.appendTrack(url: url, autoPlay: false)) }
    model.setSync(false)
    return (model, tracks)
}

@MainActor
private func contractPlayer(_ backend: DemoBackend) -> any AudioPlayerProtocol {
    switch backend {
    case .kithara:
        let native = KitharaPlayer(config: .init(store: AssetStore()))
        native.isMuted = true
        return KitharaAudioPlayer(player: native)
    case .avPlayer: return contractAVPlayer()
    }
}

@MainActor
private func contractAVPlayer() -> AVQueuePlayerAdapter {
    let native = AVQueuePlayer()
    native.isMuted = true
    return AVQueuePlayerAdapter(player: native)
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
    var rates: [Float] = []
    var loadResult: AudioPlayer.ItemLoadResult?
    var lowestTime: Double?
    var nextRanges: [ItemLoadedRange] = []
    var nextRangeEmissions = 0
}
