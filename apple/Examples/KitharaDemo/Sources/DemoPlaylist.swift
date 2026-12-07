import Foundation
import Kithara

struct DemoPlaylist {
    struct Track: Decodable {
        let id: String
        let title: String
        let url: String
        let grid: String
    }

    let tracks: [Track]

    static func load(bundle: Bundle = .main) throws -> DemoPlaylist {
        guard let url = bundle.url(
            forResource: "playlist", withExtension: "json", subdirectory: "MixPlaylist"
        ) else {
            throw CocoaError(.fileNoSuchFile, userInfo: [NSFilePathErrorKey: "MixPlaylist/playlist.json"])
        }
        return try load(from: url)
    }

    static func load(from url: URL) throws -> DemoPlaylist {
        let tracks = try JSONDecoder().decode([Track].self, from: Data(contentsOf: url))
        let playlist = DemoPlaylist(tracks: tracks)
        for track in playlist.tracks {
            _ = try playlist.gridURL(for: track)
        }
        return playlist
    }

    func gridURL(for track: Track) throws -> URL {
        guard !track.grid.isEmpty,
              let value = URL(string: track.grid),
              ["http", "https"].contains(value.scheme?.lowercased() ?? ""),
              value.host != nil, value.pathExtension.lowercased() == "json" else {
            throw CocoaError(.coderReadCorrupt, userInfo: [NSLocalizedDescriptionKey: "Invalid beat-grid URL for track \(track.id)."])
        }
        return value
    }

    func gridSource(for track: Track) throws -> BeatGridSource {
        let url = try gridURL(for: track)
        return .url(url: url.absoluteString, format: .beatGridJson, headers: [:])
    }
}
