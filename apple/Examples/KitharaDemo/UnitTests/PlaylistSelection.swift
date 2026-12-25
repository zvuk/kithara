import Foundation
@testable import Kithara
@testable import KitharaDemo
import Testing

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Selecting a valid catalog replaces the queue with fresh paused occurrence ids", arguments: DemoBinding.allCases)
    func selectingValidCatalogReplacesQueuePaused(binding: DemoBinding) throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let catalogA = validCatalog(id: "catalog-a", title: "Catalog A", trackIds: ["1001", "1002"])
        let catalogB = validCatalog(id: "catalog-b", title: "Catalog B", trackIds: ["2001", "2002"])
        try installCatalogs(model, [catalogA, catalogB])

        model.selectPlaylist(catalogA.id)
        let firstIds = model.playlist.map(\.id)
        try assertOpenedCatalog(model, catalog: catalogA, previousMaxId: 0)
        #expect(firstIds == firstIds.sorted())
        #expect(Set(firstIds).count == firstIds.count)

        model.outgoingTrackId = firstIds.first
        model.synchronization = PlayerSynchronization(requested: true, keyLock: true, tracks: [])
        model.currentVariantLabel = "128 kbps"
        model.discoveredVariants = [(index: 0, label: "128 kbps")]
        model.selectPlaylist(catalogB.id)
        try assertOpenedCatalog(model, catalog: catalogB, previousMaxId: firstIds.max() ?? 0)
        let snapshot = try #require(model.synchronization)
        #expect(snapshot.requested == model.syncRequested)
        #expect(snapshot.tracks.allSatisfy { !firstIds.contains($0.uuid) })
        #expect(model.keyLockApplied == (snapshot.keyLock ?? false))
        #expect(model.outgoingTrackId == nil)
        #expect(model.currentVariantLabel == nil)
        #expect(model.discoveredVariants.isEmpty)
        #expect(!model.hasQueueEdits)
    }

    @MainActor
    @Test("Validation failure and unknown ids keep the active queue", arguments: DemoBinding.allCases)
    func validationFailureKeepsActiveQueue(binding: DemoBinding) throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let catalogA = validCatalog(id: "catalog-a", title: "Catalog A", trackIds: ["1001", "1002"])
        try installCatalogs(model, [catalogA])
        model.selectPlaylist(catalogA.id)
        try assertOpenedCatalog(model, catalog: catalogA, previousMaxId: 0)

        let insecure = DemoPlaylist(
            id: "catalog-http",
            title: "HTTP Catalog",
            tracks: [
                DemoPlaylist.Track(
                    id: "3001",
                    title: "Track 3001",
                    url: "http://example.invalid/audio/3001.mp3",
                    grid: "https://example.invalid/grids/3001.json",
                    license: "CC-BY-4.0"
                ),
            ]
        )
        let empty = DemoPlaylist(id: "catalog-empty", title: "Empty Catalog", tracks: [])
        model.availablePlaylists.append(contentsOf: [insecure, empty])

        try assertFailedSelectionPreservesQueue(model, id: insecure.id)
        try assertFailedSelectionPreservesQueue(model, id: empty.id)
        try assertFailedSelectionPreservesQueue(model, id: "missing-catalog")
    }

    @MainActor
    @Test("Re-selecting the active catalog leaves queue ids and generation unchanged", arguments: DemoBinding.allCases)
    func reselectingActiveCatalogIsNoOp(binding: DemoBinding) throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let catalogA = validCatalog(id: "catalog-a", title: "Catalog A", trackIds: ["1001", "1002"])
        try installCatalogs(model, [catalogA])
        model.selectPlaylist(catalogA.id)
        try assertOpenedCatalog(model, catalog: catalogA, previousMaxId: 0)

        let ids = model.playlist.map(\.id)
        let itemIds = model.player.items().map(\.uuid)
        let current = model.currentTrackId
        let selected = model.selectedPlaylistId
        let generation = model.generation
        model.selectPlaylist(catalogA.id)
        #expect(model.playlist.map(\.id) == ids)
        #expect(model.player.items().map(\.uuid) == itemIds)
        #expect(model.currentTrackId == current)
        #expect(model.selectedPlaylistId == selected)
        #expect(model.generation == generation)
        #expect(!model.isPlaying)
    }

    @MainActor
    @Test("Rapid A to B to A switching keeps fresh ids and preserves mix controls", arguments: DemoBinding.allCases)
    func rapidSwitchingPreservesMixControls(binding: DemoBinding) throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let catalogA = validCatalog(id: "catalog-a", title: "Catalog A", trackIds: ["1001", "1002"])
        let catalogB = validCatalog(id: "catalog-b", title: "Catalog B", trackIds: ["2001", "2002"])
        try installCatalogs(model, [catalogA, catalogB])
        model.selectPlaylist(catalogA.id)
        try assertOpenedCatalog(model, catalog: catalogA, previousMaxId: 0)

        model.volume = 0.35
        model.commitVolume()
        if !model.isMuted { model.toggleMute() }
        model.setSync(false)
        model.setRate(1.25)
        model.setEqGain(band: 0, db: 3)
        model.setKeyLock(false)
        model.tempoEdit = 128
        model.setCrossfadeDuration(8)
        model.setCrossfade(curve: .linear, depth: 0.5, pivot: 0.25)
        #expect(model.volume == 0.35)
        #expect(model.isMuted)
        #expect(!model.syncRequested)
        #expect(model.selectedRate == 1.25)
        #expect(model.eqGains.first == 3)
        #expect(!model.keyLockRequested)
        #expect(model.tempoEdit == 128)
        #expect(model.crossfadeDuration == 8)
        #expect(model.crossfadeCurve == .linear)
        #expect(model.crossfadeDepth == 0.5)
        #expect(model.crossfadePivot == 0.25)
        let controls = MixControls(model)

        let firstA = model.playlist.map(\.id)
        model.selectPlaylist(catalogB.id)
        try assertOpenedCatalog(model, catalog: catalogB, previousMaxId: firstA.max() ?? 0)
        #expect(MixControls(model) == controls)
        let native = try #require(model.kithara)
        #expect(native.playingRate == model.selectedRate)
        #expect(native.volume == 0)
        #expect(native.eqGain(band: 0) == 3)
        #expect(native.keyLock == model.keyLockRequested)
        #expect(native.crossfadeSettings.curve == .linear)

        let idsB = model.playlist.map(\.id)
        model.selectPlaylist(catalogA.id)
        try assertOpenedCatalog(model, catalog: catalogA, previousMaxId: idsB.max() ?? 0)
        #expect(MixControls(model) == controls)
        #expect(model.playlist.map(\.id).allSatisfy { id in !firstA.contains(id) && !idsB.contains(id) })
    }

    @MainActor
    @Test("AVPlayer catalog switch replaces the queue and opens paused", arguments: DemoBinding.allCases)
    func avPlayerCatalogSwitchOpensPaused(binding: DemoBinding) throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let catalogA = validCatalog(id: "catalog-a", title: "Catalog A", trackIds: ["1001", "1002"])
        let catalogB = validCatalog(id: "catalog-b", title: "Catalog B", trackIds: ["2001", "2002"])
        try installCatalogs(model, [catalogA, catalogB])
        model.selectPlaylist(catalogA.id)
        try assertOpenedCatalog(model, catalog: catalogA, previousMaxId: 0)

        model.setBackend(.avPlayer)
        #expect(model.backend == .avPlayer)
        #expect(!model.isPlaying)
        let previousMax = model.playlist.map(\.id).max() ?? 0
        model.selectPlaylist(catalogB.id)
        try assertOpenedCatalog(model, catalog: catalogB, previousMaxId: previousMax)
        #expect(model.backend == .avPlayer)
        #expect(!model.isPlaying)
        #expect(model.player.items().allSatisfy { $0 is AVAudioItem })
    }

    @MainActor
    @Test("Manual queue edits clear only after a successful catalog switch", arguments: DemoBinding.allCases)
    func manualQueueEditsClearAfterSuccessfulSwitch(binding: DemoBinding) throws {
        let model = makeSelectionModel(binding: binding)
        defer { model.stop() }
        let catalogA = validCatalog(id: "catalog-a", title: "Catalog A", trackIds: ["1001", "1002"])
        let catalogB = validCatalog(id: "catalog-b", title: "Catalog B", trackIds: ["2001", "2002"])
        try installCatalogs(model, [catalogA])
        model.selectPlaylist(catalogA.id)
        #expect(!model.hasQueueEdits)

        let appended = try #require(model.appendTrack(url: "https://example.invalid/audio/manual.mp3", autoPlay: false))
        #expect(model.hasQueueEdits)
        model.availablePlaylists.append(catalogB)
        let editedIds = model.playlist.map(\.id)
        let editedItems = model.player.items().map(\.uuid)
        let selected = model.selectedPlaylistId
        let generation = model.generation
        model.selectPlaylist("missing-catalog")
        #expect(model.hasQueueEdits)
        #expect(model.playlist.map(\.id) == editedIds)
        #expect(model.player.items().map(\.uuid) == editedItems)
        #expect(model.selectedPlaylistId == selected)
        #expect(model.generation == generation)
        #expect(model.errorMessage != nil)

        model.removeTrack(appended.id)
        #expect(model.hasQueueEdits)
        model.selectPlaylist(catalogB.id)
        try assertOpenedCatalog(model, catalog: catalogB, previousMaxId: editedIds.max() ?? 0)
        #expect(!model.hasQueueEdits)
    }
}

@MainActor
func makeSelectionModel(binding: DemoBinding) -> PlayerViewModelBase {
    let model: PlayerViewModelBase = binding == .combine
        ? PlayerViewModelCombine(loadPlaylist: false)
        : PlayerViewModelRx(loadPlaylist: false)
    model.toggleMute()
    model.kithara?.isMuted = true
    return model
}

func validCatalog(id: String, title: String, trackIds: [String]) -> DemoPlaylist {
    DemoPlaylist(
        id: id,
        title: title,
        tracks: trackIds.map { trackId in
            DemoPlaylist.Track(
                id: trackId,
                title: "Track \(trackId)",
                url: "https://example.invalid/audio/\(trackId).mp3",
                grid: "https://example.invalid/grids/\(trackId).json",
                license: "CC-BY-4.0"
            )
        }
    )
}

@MainActor
func installCatalogs(_ model: PlayerViewModelBase, _ catalogs: [DemoPlaylist]) throws {
    for catalog in catalogs { try catalog.validate() }
    model.availablePlaylists = catalogs
}

@MainActor
func assertOpenedCatalog(_ model: PlayerViewModelBase, catalog: DemoPlaylist, previousMaxId: Int64) throws {
    try catalog.validate()
    #expect(model.selectedPlaylistId == catalog.id)
    #expect(model.playlist.count == catalog.tracks.count)
    #expect(model.playlist.map(\.audioId) == catalog.tracks.compactMap { TrackId($0.id) })
    #expect(model.playlist.map(\.url) == catalog.tracks.map(\.url))
    let ids = model.playlist.map(\.id)
    #expect(ids.allSatisfy { $0 > previousMaxId })
    #expect(zip(ids, ids.dropFirst()).allSatisfy { $0.0 < $0.1 })
    let first = try #require(model.playlist.first)
    #expect(model.currentTrackId == first.id)
    #expect(!model.isPlaying)
    #expect(model.player.items().map(\.uuid) == Array(ids.prefix(2)))
}

@MainActor
private func assertFailedSelectionPreservesQueue(_ model: PlayerViewModelBase, id: String) throws {
    let ids = model.playlist.map(\.id)
    let itemIds = model.player.items().map(\.uuid)
    let current = model.currentTrackId
    let selected = model.selectedPlaylistId
    let generation = model.generation
    let playing = model.isPlaying
    model.errorMessage = nil
    model.selectPlaylist(id)
    #expect(model.playlist.map(\.id) == ids)
    #expect(model.player.items().map(\.uuid) == itemIds)
    #expect(model.currentTrackId == current)
    #expect(model.selectedPlaylistId == selected)
    #expect(model.generation == generation)
    #expect(model.isPlaying == playing)
    #expect(model.errorMessage != nil)
}

@MainActor
private struct MixControls: Equatable {
    let backend: DemoBackend
    let volume: Float
    let isMuted: Bool
    let selectedRate: Float
    let eqGains: [Float]
    let crossfadeEnabled: Bool
    let crossfadeDuration: Float
    let crossfadeCurve: CrossfadeCurve
    let crossfadeDepth: Float
    let crossfadePivot: Float
    let syncRequested: Bool
    let keyLockRequested: Bool
    let tempoEdit: Double

    init(_ model: PlayerViewModelBase) {
        backend = model.backend
        volume = model.volume
        isMuted = model.isMuted
        selectedRate = model.selectedRate
        eqGains = model.eqGains
        crossfadeEnabled = model.crossfadeEnabled
        crossfadeDuration = model.crossfadeDuration
        crossfadeCurve = model.crossfadeCurve
        crossfadeDepth = model.crossfadeDepth
        crossfadePivot = model.crossfadePivot
        syncRequested = model.syncRequested
        keyLockRequested = model.keyLockRequested
        tempoEdit = model.tempoEdit
    }
}
