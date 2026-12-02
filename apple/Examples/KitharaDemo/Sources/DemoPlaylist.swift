import Foundation

struct DemoPlaylist {
    struct Track: Decodable {
        let id: String
        let title: String
        let url: String
        let analysis: String
    }

    let tracks: [Track]
    let directory: URL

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
        let playlist = DemoPlaylist(tracks: tracks, directory: url.deletingLastPathComponent())
        for track in playlist.tracks {
            let path = playlist.analysisURL(for: track).path
            guard FileManager.default.fileExists(atPath: path) else {
                throw CocoaError(.fileNoSuchFile, userInfo: [
                    NSFilePathErrorKey: path,
                    NSLocalizedDescriptionKey: "Missing beat grid for track \(track.id).",
                ])
            }
        }
        return playlist
    }

    func analysisURL(for track: Track) -> URL {
        directory.appendingPathComponent(track.analysis)
    }
}
