import AVFoundation
import Foundation
@testable import Kithara
@testable import KitharaDemo
import RxSwift
import Testing

@MainActor
final class SelectionFixture {
    private let media = PlaylistMedia()
    var transform: (any AudioPlayerItemProtocol) -> any AudioPlayerItemProtocol = { $0 }
    var onReplacement: (any AudioPlayerProtocol) -> Void = { _ in }

    func resolve(_ entry: PlaylistEntry) -> PlaylistEntry {
        guard entry.beatGrid != nil else { return entry }
        return PlaylistEntry(
            id: entry.id, audioId: entry.audioId, name: entry.name, url: media.audio.absoluteString,
            subtitle: entry.subtitle, beatGrid: media.grid
        )
    }
}

@MainActor
private final class CombineSelectionModel: PlayerViewModelCombine {
    let fixture = SelectionFixture()

    override func makeItem(_ entry: PlaylistEntry) -> any AudioPlayerItemProtocol {
        fixture.transform(super.makeItem(fixture.resolve(entry)))
    }

    override func makeBackend(_ backend: DemoBackend) throws -> any AudioPlayerProtocol {
        let replacement = try super.makeBackend(backend)
        fixture.onReplacement(replacement)
        return replacement
    }
}

@MainActor
private final class RxSelectionModel: PlayerViewModelRx {
    let fixture = SelectionFixture()

    override func makeItem(_ entry: PlaylistEntry) -> any AudioPlayerItemProtocol {
        fixture.transform(super.makeItem(fixture.resolve(entry)))
    }

    override func makeBackend(_ backend: DemoBackend) throws -> any AudioPlayerProtocol {
        let replacement = try super.makeBackend(backend)
        fixture.onReplacement(replacement)
        return replacement
    }
}

@MainActor
func makeSelectionModel(
    binding: DemoBinding,
    loadPlaylist: Bool = false,
    configure: (SelectionFixture) -> Void = { _ in }
) -> PlayerViewModelBase {
    let model: PlayerViewModelBase
    switch binding {
    case .combine:
        let combine = CombineSelectionModel(loadPlaylist: loadPlaylist)
        configure(combine.fixture)
        model = combine
    case .rx:
        let rx = RxSelectionModel(loadPlaylist: loadPlaylist)
        configure(rx.fixture)
        model = rx
    }
    model.toggleMute()
    return model
}

@MainActor
func assertPreparedWindow(_ model: PlayerViewModelBase) async throws {
    let first = try #require(model.playlist.first)
    switch model.backend {
    case .kithara:
        let native = try #require(model.kithara)
        try #require(await contractFact {
            let state = native.synchronization
            return native.status == .readyToPlay && model.canSeek
                && state.tracks.contains { $0.uuid == first.id && $0.audioId == first.audioId }
                && state.keyLock == model.keyLockRequested
                && model.synchronization == state && model.keyLockApplied == model.keyLockRequested
        })
        let applied = try #require(native.synchronization.keyLock)
        #expect(applied == model.keyLockRequested)
        #expect(native.currentRate == 0)
    case .avPlayer:
        let item = try #require(model.player.currentAudioItem as? AVAudioItem)
        try #require(await contractFact {
            item.native.status == .readyToPlay && item.durationSec > 0 && model.canSeek
                && model.playlist.first?.trackStatus == .loaded
        })
        var rate: Float?
        let subscription = model.player.rxRate.take(1).subscribe(onNext: { rate = $0 })
        defer { subscription.dispose() }
        #expect(rate == 0)
    }
    let item = try #require(model.player.currentAudioItem)
    #expect(item.url.isFileURL)
    #expect(item.uuid == first.id)
    #expect(item.audioId == first.audioId)
    #expect(model.player.items().map(\.uuid) == model.playlist.prefix(2).map(\.id))
    #expect(model.currentTrackId == first.id)
    #expect(!model.isPlaying)
    #expect(!model.isSeeking)
    #expect(model.currentTime < 0.5)
    #expect(model.player.currentTime < 0.5)
    #expect(model.errorMessage == nil)
}
