import Foundation

@MainActor
final class PlayerViewModel: PlayerViewModelCombine {
    private let media = PlaylistMedia()

    override func makeItem(_ entry: PlaylistEntry) -> any AudioPlayerItemProtocol {
        super.makeItem(PlaylistEntry(
            id: entry.id, audioId: entry.audioId, name: entry.name, url: media.audio.absoluteString,
            subtitle: entry.subtitle, beatGrid: media.grid
        ))
    }
}
