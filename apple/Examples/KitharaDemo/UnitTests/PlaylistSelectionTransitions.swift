import Combine
import Foundation
@testable import Kithara
@testable import KitharaDemo
import Testing

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Refusing the second insertion keeps the edited queue and its observations", arguments: DemoBinding.allCases)
    func secondInsertionRefusalKeepsActiveQueue(binding: DemoBinding) async throws {
        let refusals = LockedValue<[TrackId]>([])
        var command: AnyCancellable?
        defer { command?.cancel() }
        let model = makeSelectionModel(binding: binding) { fixture in
            var firstCandidate: (any AudioPlayerItemProtocol)?
            fixture.transform = { item in
                guard item.audioId == 7001 || item.audioId == 7002 else { return item }
                if let firstCandidate { return firstCandidate }
                firstCandidate = item
                return item
            }
            fixture.onReplacement = { player in
                guard let adapter = player as? KitharaAudioPlayer else { return }
                command = adapter.native.contextualError.sink { @Sendable error in
                    if case .command(_, let id?) = error {
                        refusals.withLock { $0.append(id) }
                    }
                }
            }
        }
        defer { model.stop() }
        let a = validCatalog(id: "active", title: "Active", trackIds: ["6001", "6002"])
        let b = validCatalog(id: "refused", title: "Refused", trackIds: ["7001", "7002"])
        try installCatalogs(model, [a, b])
        model.selectPlaylist(a.id)
        try await assertPreparedWindow(model)
        let active = try #require(model.kithara)
        let current = try #require(model.player.currentAudioItem)
        try #require(model.appendTrack(url: current.url.absoluteString, autoPlay: false))
        let revision = model.generation
        let ids = model.playlist.map(\.id)
        let window = model.player.items().map(\.uuid)

        model.selectPlaylist(b.id)
        #expect(refusals.withLock { $0 } == [7001])
        try #require(model.errorMessage == "Catalog 'refused' could not replace the active queue.")
        #expect(model.generation == revision)
        #expect(model.kithara === active)
        #expect(model.player.currentAudioItem === current)
        #expect(model.selectedPlaylistId == a.id)
        #expect(model.hasQueueEdits)
        #expect(model.playlist.map(\.id) == ids)
        #expect(model.player.items().map(\.uuid) == window)
        active.playingRate = .nan
        try #require(await contractFact { model.errorMessage?.contains("speed") == true })
        #expect(model.currentTrackId == current.uuid)
    }

    @MainActor
    @Test("The first item event emitted inside insert reaches the new window", arguments: DemoBinding.allCases)
    func insertionRetainsInitialItemEvent(binding: DemoBinding) async throws {
        let model = makeSelectionModel(binding: binding) { fixture in
            fixture.transform = { item in
                InsertionEventItem(url: item.url, audioId: item.audioId, uuid: item.uuid)
            }
        }
        defer { model.stop() }
        model.setBackend(.avPlayer)
        let catalog = validCatalog(id: "early-item", title: "Early", trackIds: ["8001"])
        try installCatalogs(model, [catalog])
        model.selectPlaylist(catalog.id)
        let inserted = try #require(model.player.currentAudioItem as? InsertionEventItem)
        #expect(inserted.preparations == 1)
        #expect(model.discoveredVariants.isEmpty)
        try #require(await contractFact { model.discoveredVariants.first?.label == "Initial variant" })
        #expect(model.discoveredVariants.map(\.index) == [7])
        try await assertPreparedWindow(model)
    }

    @MainActor
    @Test("Refused player creation preserves the loading queue and its events", arguments: DemoBinding.allCases)
    func refusedReplacementKeepsLoadingQueue(binding: DemoBinding) async throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let first = validCatalog(id: "first", title: "First", trackIds: ["1001"])
        let second = validCatalog(id: "second", title: "Second", trackIds: ["1001", "1002"])
        try installCatalogs(model, [first, second])
        model.selectPlaylist(first.id)
        let original = try #require(model.playlist.first)
        model.removeTrack(original.id)
        let fixture = try await TestServerFixture.registerBehavior(.init(
            content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged),
            delivery: .gated(afterBytes: 0)
        ))
        do {
            let url = fixture.childURL("loading.mp3").absoluteString
            let edited = try #require(model.appendTrack(url: url, autoPlay: true))
            try #require(try await contractFact { try await TestServerFixture.pending(fixture) > 0 })
            let player = model.player
            let revision = model.generation
            let rate = model.selectedRate
            model.selectedRate = .nan
            model.selectPlaylist(second.id)
            model.selectedRate = rate
            try #require(model.errorMessage?.contains("speed") == true)
            #expect(model.player === player)
            #expect(model.generation == revision)
            #expect(model.selectedPlaylistId == first.id)
            #expect(model.currentTrackId == edited.id)
            #expect(model.hasQueueEdits)
            #expect(model.playlist.map(\.id) == [edited.id])
            #expect(player.items().map(\.uuid) == [edited.id])
        } catch {
            try await TestServerFixture.release(fixture)
            throw error
        }
        try await TestServerFixture.release(fixture)
        try #require(await contractFact { model.isPlaying && model.currentTime > 0.1 && model.canSeek })
        model.selectPlaylist(second.id)
        #expect(model.selectedPlaylistId == second.id)
        #expect(!model.hasQueueEdits)
        try await assertPreparedWindow(model)
    }

    @MainActor
    @Test("An event during catalog publication survives the window reset", arguments: DemoBinding.allCases)
    func selectionRetainsInitialPlayerEvent(binding: DemoBinding) async throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        model.setBackend(.avPlayer)
        let catalog = validCatalog(id: "early", title: "Early", trackIds: ["1001"])
        try installCatalogs(model, [catalog])
        model.keyLockApplied = true
        var errors: [String] = []
        let failures = model.$errorMessage.compactMap { $0 }.sink { errors.append($0) }
        defer { failures.cancel() }
        var attempted = false
        let observation = model.$playlist.dropFirst().prefix(1).sink { _ in
            guard let item = model.player.items().first else { return }
            attempted = true
            model.player.insert(item, after: nil)
        }
        defer { observation.cancel() }
        model.selectPlaylist(catalog.id)
        try #require(attempted)
        #expect(!model.keyLockApplied)
        #expect(model.player.items().count == 1)
        #expect(errors.isEmpty)
        try #require(await contractFact { errors.contains("This occurrence is already queued") })
    }

    @MainActor
    @Test("Retired queue errors stay isolated and active errors still reach the UI", arguments: DemoBinding.allCases)
    func retiredQueueErrorsStayIsolated(binding: DemoBinding) async throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let a = validCatalog(id: "a", title: "First", trackIds: ["1001"])
        let b = validCatalog(id: "b", title: "Second", trackIds: ["1001"])
        try installCatalogs(model, [a, b])
        model.selectPlaylist(a.id)
        let retired = try #require(model.player as? KitharaAudioPlayer)
        let previous = try #require(retired.items().first)
        var retiredErrors: [String] = []
        let subscription = retired.eventPublisher.sink { event in
            if case .error(let message) = event, message.contains("speed") { retiredErrors.append(message) }
        }
        defer { subscription.cancel() }

        retired.native.playingRate = .nan
        model.selectPlaylist(b.id)
        let active = try #require(model.kithara)
        try #require(active !== retired.native)
        let current = try #require(model.player.items().first)
        #expect(current.uuid != previous.uuid)
        #expect(current.audioId == previous.audioId)
        #expect(current.url == previous.url)
        retired.native.playingRate = .infinity
        try #require(await contractFact { retiredErrors.count == 2 })
        await withCheckedContinuation { continuation in
            DispatchQueue.main.async { continuation.resume() }
        }
        #expect(model.selectedPlaylistId == b.id)
        for message in retiredErrors { #expect(model.errorMessage != message) }

        active.playingRate = .nan
        try #require(await contractFact { model.errorMessage == retiredErrors.first })
    }

    @MainActor
    @Test("Switching playlists during a seek rejects the stale completion", arguments: DemoBinding.allCases)
    func switchDuringSeekRejectsStaleCallback(binding: DemoBinding) async throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        try #require(model.appendTrack(url: url, autoPlay: false))
        model.togglePlayPause()
        try #require(await contractFact { model.isPlaying && model.player.currentTime > 0.1 && model.canSeek })

        model.onSeekStarted()
        model.onSeekEnded(10)
        try #require(await contractFact { !model.isSeeking && model.errorMessage == nil && model.currentTime >= 9 })

        let catalog = validCatalog(id: "catalog-seek", title: "Seek Catalog", trackIds: ["4001", "4002"])
        let previousMaxId = model.playlist.map(\.id).max() ?? 0
        model.onSeekStarted()
        #expect(model.isSeeking)
        model.onSeekEnded(120)
        model.onSeekEnded(-1)
        try installCatalogs(model, [catalog])
        model.selectPlaylist(catalog.id)
        try assertQueuedCatalog(model, catalog: catalog, previousMaxId: previousMaxId)
        #expect(!model.isSeeking)
        #expect(!model.isPlaying)
        #expect(model.errorMessage == nil)

        var sawSeekFailed = false
        var sawSeeking = false
        let settleDeadline = ContinuousClock.now.advanced(by: .seconds(2))
        while ContinuousClock.now < settleDeadline {
            if model.errorMessage == "Seek failed" { sawSeekFailed = true }
            if model.isSeeking { sawSeeking = true }
            try await Task.sleep(for: .milliseconds(20))
        }
        if model.errorMessage == "Seek failed" { sawSeekFailed = true }
        if model.isSeeking { sawSeeking = true }
        #expect(!sawSeekFailed)
        #expect(!sawSeeking)
        try await assertPreparedWindow(model)
    }

    @MainActor
    @Test("Switching playlists during a crossfade clears the transition", arguments: DemoBinding.allCases)
    func switchDuringCrossfadeClearsTransition(binding: DemoBinding) async throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let url = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        try #require(model.appendTrack(url: url, autoPlay: false))
        try #require(model.appendTrack(url: url, autoPlay: false))
        model.setCrossfadeEnabled(true)
        model.setCrossfadeDuration(32)
        model.setSync(false)

        model.togglePlayPause()
        try #require(await contractFact { model.isPlaying && model.player.currentTime > 0.2 })
        model.playNext()
        try #require(await contractFact { model.outgoingTrackId != nil })

        let catalog = validCatalog(id: "catalog-crossfade", title: "Crossfade Catalog", trackIds: ["5001", "5002"])
        let previousMaxId = model.playlist.map(\.id).max() ?? 0
        try installCatalogs(model, [catalog])
        model.selectPlaylist(catalog.id)
        try assertQueuedCatalog(model, catalog: catalog, previousMaxId: previousMaxId)
        #expect(model.outgoingTrackId == nil)
        #expect(!model.isPlaying)

        try await assertPreparedWindow(model)
        #expect(model.outgoingTrackId == nil)
        let snapshot = try #require(model.synchronization)
        #expect(!snapshot.requested)
        #expect(snapshot.tracks.allSatisfy { $0.uuid > previousMaxId })
    }
}

@MainActor
private final class InsertionEventItem: AVAudioItem {
    private let initialEvent = PassthroughSubject<ItemEvent, Never>()
    private(set) var preparations = 0

    override var eventPublisher: AnyPublisher<ItemEvent, Never> {
        super.eventPublisher.merge(with: initialEvent).eraseToAnyPublisher()
    }

    override func prepareForQueue() {
        super.prepareForQueue()
        preparations += 1
        initialEvent.send(.variantsDiscovered(variants: [
            .init(name: "Initial variant", index: 7, bandwidthBps: 128_000),
        ]))
    }
}
