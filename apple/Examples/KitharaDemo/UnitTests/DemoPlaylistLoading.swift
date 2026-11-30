import Foundation
import Testing
@testable import KitharaDemo

struct DemoPlaylistLoading {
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
            "artists": ["Artist"],
            "url": "https://example.test/42.mp3",
            "duration": 12,
            "analysis": ["path": "grid.analysis"],
        ]
        let data = try JSONSerialization.data(withJSONObject: ["tracks": [track, track]])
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
