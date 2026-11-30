import CryptoKit
import Foundation
import Testing

struct BundledMixPlaylist {
    @Test("The bundled demo queue preserves all 48 playlist occurrences and analysis files")
    func pinnedPlaylistAndDocuments() throws {
        let manifestURL = try #require(
            Bundle.main.url(forResource: "playlist", withExtension: "json", subdirectory: "MixPlaylist")
        )
        let bytes = try Data(contentsOf: manifestURL)
        let manifest = try #require(JSONSerialization.jsonObject(with: bytes) as? [String: Any])
        #expect(manifest["playlist_id"] as? String == "15962619")
        let tracks = try #require(manifest["tracks"] as? [[String: Any]])
        #expect(tracks.count == 48)
        let ids = try tracks.map { try #require($0["id"] as? String) }
        let order = Data(ids.map { "\($0)\n" }.joined().utf8)
        #expect(
            digest(order) == "a71aa2a9ba73e3ec70f6310374993eabec19319fb2f9896d2cd3245dc155bb13"
        )
        for track in tracks {
            let id = try #require(track["id"] as? String)
            #expect(!(try #require(track["title"] as? String)).isEmpty, "\(id) title")
            #expect(!(try #require(track["artists"] as? [String])).isEmpty, "\(id) artists")
            let analysis = try #require(track["analysis"] as? [String: Any])
            let relativePath = try #require(analysis["path"] as? String)
            let documentURL = manifestURL.deletingLastPathComponent().appendingPathComponent(relativePath)
            let document = try Data(contentsOf: documentURL)
            #expect(digest(document) == analysis["sha256"] as? String, "\(id) analysis digest")
            #expect(document.count == analysis["bytes"] as? Int, "\(id) analysis size")
        }
    }

    private func digest(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }
}
