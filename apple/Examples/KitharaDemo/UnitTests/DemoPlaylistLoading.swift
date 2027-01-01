import CryptoKit
import Foundation
import Kithara
@testable import KitharaDemo
import Testing

struct DemoPlaylistLoading {
    @Test("Remote grid URLs remain remote and are not fetched during manifest loading")
    func remoteGridURLStaysRemote() throws {
        let files = FileManager.default
        let directory = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try files.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? files.removeItem(at: directory) }
        let remote = "https://example.invalid/kithara/grids/42.json"
        let manifestObject: [String: Any] = [
            "v": 1,
            "id": "remote-test",
            "title": "Remote Test",
            "tracks": [
                [
                    "id": "42",
                    "title": "Track",
                    "url": "https://example.invalid/audio/42.mp3",
                    "grid": remote,
                    "license": "CC-BY-4.0",
                ],
            ],
        ]
        let manifest = directory.appendingPathComponent("playlist.json")
        try JSONSerialization.data(withJSONObject: manifestObject).write(to: manifest)
        let playlist = try DemoPlaylist.load(from: manifest)
        let item = try #require(playlist.tracks.first)
        #expect(playlist.v == 1)
        #expect(playlist.id == "remote-test")
        #expect(playlist.title == "Remote Test")
        #expect(item.license == "CC-BY-4.0")
        #expect(try playlist.gridURL(for: item).absoluteString == remote)
        guard case .url(let value, let format, let headers) = try playlist.gridSource(for: item) else {
            Issue.record("Remote grid was not passed to the SDK URL source"); return
        }
        #expect(value == remote)
        #expect(format == .beatGridJson)
        #expect(headers.isEmpty)
    }

    @Test("The offline installed bundle carries only the single prepared v1 catalog in agreed order")
    func installedBundleContainsPreparedCatalog() throws {
        let collection = try DemoPlaylistCollection.load()
        #expect(collection.v == 1)
        #expect(collection.playlists.count == 1)
        let playlist = try DemoPlaylist.load()
        #expect(collection.playlists.first == playlist)
        #expect(playlist.v == 1)
        #expect(!playlist.id.isEmpty)
        #expect(!playlist.title.isEmpty)
        #expect(playlist.tracks.count == 48)
        #expect(Set(playlist.tracks.map(\.id)).count == 48)
        let order = playlist.tracks.map(\.id).joined(separator: "\n") + "\n"
        let digest = SHA256.hash(data: Data(order.utf8)).map { String(format: "%02x", $0) }.joined()
        #expect(digest == "a71aa2a9ba73e3ec70f6310374993eabec19319fb2f9896d2cd3245dc155bb13")
        for track in playlist.tracks {
            #expect((TrackId(track.id) ?? 0) > 0)
            let audio = try playlist.audioURL(for: track)
            #expect(audio.scheme == "https")
            #expect(audio.host == "media.silvercomet.top")
            #expect(audio.pathExtension.lowercased() == "mp3")
            #expect(audio.deletingPathExtension().lastPathComponent == track.id)
            let grid = try playlist.gridURL(for: track)
            #expect(grid.scheme == "https")
            #expect(grid.host == "media.silvercomet.top")
            #expect(grid.pathExtension == "json")
            #expect(grid.deletingPathExtension().lastPathComponent == track.id)
            guard case .url(let value, let format, let headers) = try playlist.gridSource(for: track) else {
                Issue.record("Catalog grid must use the SDK network JSON source"); return
            }
            #expect(value == grid.absoluteString)
            #expect(format == .beatGridJson)
            #expect(headers.isEmpty)
        }
    }

    @Test("Catalog refuses local grids and legacy analysis documents", arguments: ["grid.json", "file:///grid.json", "https://example.test/42.analysis"])
    func rejectsNonNetworkJSON(grid: String) throws {
        let data = try manifestJSON(tracks: [[
            "id": "42",
            "title": "Track",
            "url": "https://example.test/42.mp3",
            "grid": grid,
        ]])
        #expect(throws: (any Error).self) { try DemoPlaylist.decode(data: data) }
    }

    @Test("Catalog refuses empty tracks, bad schema versions, and empty titles")
    func rejectsMalformedCatalogHeaders() throws {
        #expect(throws: (any Error).self) {
            try DemoPlaylist.decode(data: manifestJSON(v: 2, tracks: [validTrackDict(id: "42")]))
        }
        #expect(throws: (any Error).self) {
            try DemoPlaylist.decode(data: manifestJSON(id: "  ", tracks: [validTrackDict(id: "42")]))
        }
        #expect(throws: (any Error).self) {
            try DemoPlaylist.decode(data: manifestJSON(title: "   ", tracks: [validTrackDict(id: "42")]))
        }
        #expect(throws: (any Error).self) {
            try DemoPlaylist.decode(data: manifestJSON(tracks: []))
        }
    }

    @Test("Catalog refuses non-numeric IDs, bad extensions, HTTP audio, mismatched stems, and conflicting duplicate IDs")
    func rejectsInvalidTrackMetadata() throws {
        let cases: [[String: Any]] = [
            ["id": "abc", "title": "T", "url": "https://example.test/abc.mp3", "grid": "https://example.test/abc.json"],
            ["id": "0", "title": "T", "url": "https://example.test/0.mp3", "grid": "https://example.test/0.json"],
            ["id": "42", "title": "T", "url": "http://example.test/42.mp3", "grid": "https://example.test/42.json"],
            ["id": "42", "title": "T", "url": "https://example.test/42.analysis", "grid": "https://example.test/42.json"],
            ["id": "42", "title": "T", "url": "https://example.test/42", "grid": "https://example.test/42.json"],
            ["id": "42", "title": "T", "url": "https://example.test/99.mp3", "grid": "https://example.test/42.json"],
            ["id": "42", "title": "T", "url": "https://example.test/42.mp3", "grid": "https://example.test/99.json"],
            ["id": "42", "title": "T", "url": "https://example.test/a/../42.mp3", "grid": "https://example.test/42.json"],
        ]
        for track in cases {
            #expect(throws: (any Error).self) {
                try DemoPlaylist.decode(data: manifestJSON(tracks: [track]))
            }
        }

        let conflictingDuplicate = try manifestJSON(tracks: [
            validTrackDict(id: "42", title: "First"),
            validTrackDict(id: "42", title: "Different"),
        ])
        #expect(throws: (any Error).self) { try DemoPlaylist.decode(data: conflictingDuplicate) }

        let matchingDuplicate = try manifestJSON(tracks: [
            validTrackDict(id: "42", title: "Same"),
            validTrackDict(id: "42", title: "Same"),
        ])
        let decoded = try DemoPlaylist.decode(data: matchingDuplicate)
        #expect(decoded.tracks.count == 2)
    }

    @Test("Collection loads multiple catalogs cleanly and rejects empty or duplicate IDs")
    func validatesMultiCatalogCollection() throws {
        let validPayload: [String: Any] = [
            "v": 1,
            "playlists": [
                ["v": 1, "id": "techno", "title": "Techno", "tracks": [validTrackDict(id: "1001")]],
                ["v": 1, "id": "pop", "title": "Russian Pop", "tracks": [validTrackDict(id: "2001")]],
            ],
        ]
        let validData = try JSONSerialization.data(withJSONObject: validPayload)
        let collection = try DemoPlaylistCollection.decode(data: validData)
        #expect(collection.playlists.map(\.id) == ["techno", "pop"])

        let duplicatePayload: [String: Any] = [
            "v": 1,
            "playlists": [
                ["v": 1, "id": "dup", "title": "A", "tracks": [validTrackDict(id: "1001")]],
                ["v": 1, "id": "dup", "title": "B", "tracks": [validTrackDict(id: "2001")]],
            ],
        ]
        #expect(throws: (any Error).self) {
            try DemoPlaylistCollection.decode(data: JSONSerialization.data(withJSONObject: duplicatePayload))
        }

        let emptyCollection = try JSONSerialization.data(withJSONObject: ["v": 1, "playlists": []])
        #expect(throws: (any Error).self) {
            try DemoPlaylistCollection.decode(data: emptyCollection)
        }
    }
}

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Distinct meter grids accept five early seeks before download completes", arguments: DemoBinding.allCases)
    func playlistTracksAcceptRapidSeeksBeforeDownloadCompletes(binding: DemoBinding) async throws {
        let catalog = try DemoPlaylist.load()
        let model: PlayerViewModelBase = binding == .combine ? PlayerViewModelCombine(loadPlaylist: false) : PlayerViewModelRx(loadPlaylist: false)
        model.toggleMute()
        model.setCrossfadeEnabled(false)
        let meters = [(1, 0), (2, 0), (2, 1), (3, -1), (4, 0), (8, 0), (0, 0)]
        var fixtures: [TestServerFixture.BehaviorHandle] = []
        var released = 0
        defer {
            model.stop()
            let remaining = Array(fixtures.dropFirst(released))
            Task { @MainActor in
                for fixture in remaining { try? await TestServerFixture.release(fixture) }
            }
        }
        for (index, pair) in zip(catalog.tracks, meters).enumerated() {
            let (track, meter) = pair
            let gridFixture = try await TestServerFixture.registerBehavior(.init(content: .bytes(contractGridData(beatsPerBar: meter.0, origin: meter.1), contentType: nil), delivery: .normal))
            let grid = BeatGridSource.url(url: gridFixture.childURL("grid.json").absoluteString, format: .beatGridJson, headers: [:])
            let fixture = try await TestServerFixture.registerBehavior(.init(content: .signal(name: "signal_mp3_track_sine440_187s.mp3", shape: .tagged), delivery: .gated(afterBytes: 1_048_576)))
            fixtures.append(fixture)
            model.playlist.append(PlaylistEntry(id: Int64(index + 1), audioId: try #require(TrackId(track.id)), name: "\(track.title) meter [\(meter.0),\(meter.1)]", url: fixture.childURL("audio.mp3").absoluteString, subtitle: nil, beatGrid: grid))
        }
        try #require(model.playlist.count == meters.count)
        let entries = model.playlist
        for (index, track) in entries.enumerated() {
            model.selectTrack(track.id)
            let ready = await contractFact {
                model.currentTrackId == track.id && model.canSeek
                    && model.synchronization?.tracks.contains { $0.uuid == track.id && ($0.status == .on || $0.status == .correcting) } == true
            }
            try #require(ready, "Track \(track.name), current \(String(describing: model.currentTrackId)), error \(model.errorMessage ?? "none"), synchronization \(String(describing: model.synchronization))")
            let initial = model.player.currentTime
            try #require(await contractFact { model.player.currentTime > initial + 0.05 })
            try #require(try await contractFact { try await TestServerFixture.pending(fixtures[index]) > 0 })
            for target in [6.0, 55.0, 14.0, 80.0, 30.0] {
                try #require(
                    try await contractFact { try await TestServerFixture.pending(fixtures[index]) > 0 },
                    "Track \(track.name) has no gated audio response before seek to \(target)"
                )
                model.onSeekStarted()
                model.onSeekEnded(target)
                try #require(await contractFact { !model.isSeeking })
                try #require(model.errorMessage == nil, "Track \(track.name), seek \(target): \(model.errorMessage ?? "none")")
                try await Task.sleep(for: .milliseconds(180))
            }
            try await TestServerFixture.release(fixtures[index])
            released = index + 1
            let advanced = await contractFact { model.currentTrackId == track.id && model.player.currentTime > 30.25 }
            try #require(advanced, "Track \(track.name), current \(String(describing: model.currentTrackId)), time \(model.player.currentTime), error \(model.errorMessage ?? "none")")
        }
    }

    @MainActor
    @Test("Prepared catalog tracks accept synchronized seeks before and during crossfade")
    func preparedCatalogAcceptsSynchronizedSeeks() async throws {
        let catalog = try DemoPlaylist.load()
        let player = KitharaPlayer(config: .init(store: AssetStore(), crossfadeSettings: try CrossfadeSettings(duration: .seconds(10))))
        player.isMuted = true
        defer { player.stop() }
        try player.setSync(true)
        try player.setKeyLock(true)
        let source = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        let fixture = try await TestServerFixture.registerBehavior(.init(content: .bytes(contractGridData(), contentType: nil), delivery: .normal))
        let grid = BeatGridSource.url(url: fixture.childURL("grid.json").absoluteString, format: .beatGridJson, headers: [:])
        for (index, track) in catalog.tracks.prefix(2).enumerated() {
            try player.append(KitharaPlayerItem(url: source, audioId: try #require(TrackId(track.id)), uuid: Int64(index + 1), beatGrid: grid))
        }
        player.play()
        try #require(await contractFact { player.currentTime > 0.1 && player.items().allSatisfy { $0.durationSec > 0 } })
        for target in [10.0, 30.0] {
            let accepted = await withCheckedContinuation { continuation in
                player.seek(to: target, tolerance: nil) { continuation.resume(returning: $0) }
            }
            try #require(accepted, "Synchronized seek to \(target) was refused")
            let advanced = await contractFact { player.currentTime > target + 1 }
            try #require(advanced, "Seek to \(target), published position: \(player.currentTime)")
        }
        try player.next(transition: .crossfade)
        try #require(await contractFact { player.currentAudioItem?.uuid == 2 && player.currentTime > 0.1 })
        let accepted = await withCheckedContinuation { continuation in
            player.seek(to: 20, tolerance: nil) { continuation.resume(returning: $0) }
        }
        try #require(accepted, "Synchronized seek during crossfade was refused")
        try #require(await contractFact { player.currentAudioItem?.uuid == 2 && player.currentTime > 21 })
    }

    @MainActor
    @Test("A remote catalog grid is fetched by the native SDK and playback advances")
    func remoteCatalogGridFeedsNativePlayer() async throws {
        let bundled = try DemoPlaylist.load()
        let first = try #require(bundled.tracks.first)
        let data = contractGridData()
        let fixture = try await TestServerFixture.registerBehavior(.init(content: .bytes(data, contentType: nil), delivery: .gated(afterBytes: 0)))
        let audio = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3").absoluteString
        let grid = BeatGridSource.url(url: fixture.childURL("grid.json").absoluteString, format: .beatGridJson, headers: [:])
        let player = KitharaPlayer(config: .init(store: AssetStore()))
        player.isMuted = true
        defer { player.stop() }
        try player.setSync(true)
        try player.setKeyLock(true)
        let item = KitharaPlayerItem(url: audio, audioId: try #require(TrackId(first.id)), uuid: 1, beatGrid: grid)
        try player.append(item)
        try await TestServerFixture.release(fixture)
        player.play()
        try #require(await contractFact {
            player.currentTime > 0.1 && player.synchronization.tracks.contains { $0.uuid == 1 && ($0.status == .on || $0.status == .correcting) }
        })
        #expect(try await TestServerFixture.requested(fixture) > 0)
    }

    @MainActor
    @Test("Audio preparation is not reported as a missing prepared grid")
    func audioPreparationDoesNotImplyGridLoading() {
        let model = PlayerViewModelCombine(loadPlaylist: false)
        defer { model.stop() }
        model.currentTrackId = 1
        #expect(model.syncLabel == "Preparing playback")
        #expect(PlayerViewModelBase.crossfadeRange.upperBound == 32)
    }

}

private func validTrackDict(id: String, title: String = "Track") -> [String: Any] {
    [
        "id": id,
        "title": title,
        "url": "https://example.test/audio/\(id).mp3",
        "grid": "https://example.test/grids/\(id).json",
    ]
}

private func manifestJSON(
    v: Int = 1,
    id: String = "test-catalog",
    title: String = "Test Catalog",
    tracks: [[String: Any]]
) throws -> Data {
    try JSONSerialization.data(withJSONObject: [
        "v": v,
        "id": id,
        "title": title,
        "tracks": tracks,
    ])
}

private func contractGridData(beatsPerBar: Int = 4, origin: Int = 0) -> Data {
    Data(#"{"v":1,"rev":1,"state":"final","model":"hermetic-demo-grid","bpm":120.0,"dur":187.0,"meter":[\#(beatsPerBar),\#(origin)],"beats":[[0,0.0,0.5,374]]}"#.utf8)
}
