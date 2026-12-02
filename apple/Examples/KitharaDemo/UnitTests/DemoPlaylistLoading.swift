import CryptoKit
import Foundation
import Testing
@testable import KitharaDemo

struct DemoPlaylistLoading {
    @Test("The installed bundle carries all 48 prepared recordings in the agreed order")
    func installedBundleContainsPreparedCatalog() throws {
        let playlist = try DemoPlaylist.load()
        #expect(playlist.tracks.count == 48)
        #expect(Set(playlist.tracks.map(\.id)).count == 48)
        let order = playlist.tracks.map(\.id).joined(separator: "\n") + "\n"
        let digest = SHA256.hash(data: Data(order.utf8)).map { String(format: "%02x", $0) }.joined()
        #expect(digest == "a71aa2a9ba73e3ec70f6310374993eabec19319fb2f9896d2cd3245dc155bb13")
        var bytes = 0
        for track in playlist.tracks {
            let query = try #require(URLComponents(string: track.url)?.queryItems)
            #expect(query.first(where: { $0.name == "id" })?.value == track.id)
            let analysis = try Data(contentsOf: playlist.analysisURL(for: track))
            #expect(!analysis.isEmpty)
            bytes += analysis.count
        }
        #expect(bytes == 722_016)
    }

    @Test("Playlist paths survive relocation, preserve occurrences and report missing files")
    func relocatedManifestResolvesItsOwnDirectory() throws {
        let files = FileManager.default
        let directory = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let original = directory.appendingPathComponent("original")
        let relocated = directory.appendingPathComponent("relocated")
        try files.createDirectory(at: original, withIntermediateDirectories: true)
        defer { try? files.removeItem(at: directory) }
        let marker = Data("analysis-marker".utf8)
        try marker.write(to: original.appendingPathComponent("grid.analysis"))
        let track: [String: Any] = [
            "id": "42",
            "title": "Track",
            "url": "https://example.test/42.mp3",
            "analysis": "grid.analysis",
        ]
        let data = try JSONSerialization.data(withJSONObject: [track, track])
        try data.write(to: original.appendingPathComponent("playlist.json"))
        try files.moveItem(at: original, to: relocated)

        let playlist = try DemoPlaylist.load(from: relocated.appendingPathComponent("playlist.json"))
        #expect(playlist.tracks.map(\.id) == ["42", "42"])
        let entry = try #require(playlist.tracks.first)
        #expect(playlist.analysisURL(for: entry) == relocated.appendingPathComponent("grid.analysis"))
        #expect(try Data(contentsOf: playlist.analysisURL(for: entry)) == marker)

        try files.removeItem(at: playlist.analysisURL(for: entry))
        do {
            _ = try DemoPlaylist.load(from: relocated.appendingPathComponent("playlist.json"))
            Issue.record("The loader accepted an absent document")
        } catch {
            let error = error as NSError
            let path = try #require(error.userInfo[NSFilePathErrorKey] as? String)
            #expect(error.localizedDescription.contains("42"))
            #expect(path.contains("grid.analysis"))
        }
    }
}
