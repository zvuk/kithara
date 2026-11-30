import Foundation

struct DemoPlaylist {
    struct Track: Decodable {
        struct Analysis: Decodable {
            let path: String
        }

        let id: String
        let title: String
        let artists: [String]
        let url: String
        let duration: TimeInterval
        let analysis: Analysis
    }

    private struct Manifest: Decodable {
        let tracks: [Track]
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
        let manifest = try JSONDecoder().decode(Manifest.self, from: Data(contentsOf: url))
        let playlist = DemoPlaylist(tracks: manifest.tracks, directory: url.deletingLastPathComponent())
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
        directory.appendingPathComponent(track.analysis.path)
    }
}
