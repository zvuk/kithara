import Foundation
import Kithara

struct DemoPlaylist: Decodable, Equatable, Identifiable, Sendable {
    struct Track: Decodable, Equatable, Sendable {
        let id: String
        let title: String
        let url: String
        let grid: String
        let license: String?

        init(id: String, title: String, url: String, grid: String, license: String? = nil) {
            self.id = id
            self.title = title
            self.url = url
            self.grid = grid
            self.license = license
        }
    }

    static let supportedSchemaVersion = 1

    let v: Int
    let id: String
    let title: String
    let tracks: [Track]

    init(v: Int = DemoPlaylist.supportedSchemaVersion, id: String, title: String, tracks: [Track]) {
        self.v = v
        self.id = id
        self.title = title
        self.tracks = tracks
    }

    static func load(bundle: Bundle = .main) throws -> DemoPlaylist {
        let collection = try DemoPlaylistCollection.load(bundle: bundle)
        guard let first = collection.playlists.first else {
            throw validationError("DemoPlaylists.json contains no playlists.")
        }
        return first
    }

    static func load(from url: URL) throws -> DemoPlaylist {
        try decode(data: Data(contentsOf: url))
    }

    static func decode(data: Data) throws -> DemoPlaylist {
        let playlist = try JSONDecoder().decode(DemoPlaylist.self, from: data)
        try playlist.validate()
        return playlist
    }

    func validate() throws {
        let catalogLabel = id.trimmingCharacters(in: .whitespacesAndNewlines)
        guard v == Self.supportedSchemaVersion else {
            throw Self.validationError("Unsupported schema version \(v) for catalog '\(catalogLabel)'.")
        }
        guard !catalogLabel.isEmpty, catalogLabel == id else {
            throw Self.validationError("Catalog id must be non-empty without surrounding whitespace.")
        }
        guard !title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw Self.validationError("Title must not be empty for catalog '\(id)'.")
        }
        guard !tracks.isEmpty else {
            throw Self.validationError("Catalog '\(id)' must contain at least one track.")
        }

        var seenByTrackId: [String: Track] = [:]
        for track in tracks {
            guard let numericId = TrackId(track.id), numericId > 0, String(numericId) == track.id else {
                throw Self.validationError("Invalid positive numeric track id '\(track.id)' in catalog '\(id)'.")
            }
            guard !track.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                throw Self.validationError("Empty title for track '\(track.id)' in catalog '\(id)'.")
            }
            if let license = track.license, license.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                throw Self.validationError("Empty license string for track '\(track.id)' in catalog '\(id)'.")
            }
            if let existing = seenByTrackId[track.id] {
                guard existing == track else {
                    throw Self.validationError("Duplicate occurrence of track '\(track.id)' in catalog '\(id)' has mismatched metadata.")
                }
            } else {
                seenByTrackId[track.id] = track
            }
            _ = try audioURL(for: track)
            _ = try gridURL(for: track)
        }
    }

    func audioURL(for track: Track) throws -> URL {
        let parsed = try validatedHTTPSURL(raw: track.url, kind: "audio", trackId: track.id)
        guard parsed.pathExtension.lowercased() == "mp3" else {
            throw Self.validationError(
                "Invalid audio extension '\(parsed.pathExtension)' for track '\(track.id)' in catalog '\(id)' (\(Self.redactURL(track.url)))."
            )
        }
        let stem = parsed.deletingPathExtension().lastPathComponent
        guard stem == track.id else {
            throw Self.validationError(
                "Audio URL stem '\(stem)' does not match track '\(track.id)' in catalog '\(id)' (\(Self.redactURL(track.url)))."
            )
        }
        return parsed
    }

    func gridURL(for track: Track) throws -> URL {
        let parsed = try validatedHTTPSURL(raw: track.grid, kind: "beat-grid", trackId: track.id)
        guard parsed.pathExtension.lowercased() == "json" else {
            throw Self.validationError(
                "Invalid beat-grid extension '\(parsed.pathExtension)' for track '\(track.id)' in catalog '\(id)' (\(Self.redactURL(track.grid)))."
            )
        }
        let stem = parsed.deletingPathExtension().lastPathComponent
        guard stem == track.id else {
            throw Self.validationError(
                "Beat-grid URL stem '\(stem)' does not match track '\(track.id)' in catalog '\(id)' (\(Self.redactURL(track.grid)))."
            )
        }
        return parsed
    }

    func gridSource(for track: Track) throws -> BeatGridSource {
        let url = try gridURL(for: track)
        return .url(url: url.absoluteString, format: .beatGridJson, headers: [:])
    }

    private func validatedHTTPSURL(raw: String, kind: String, trackId: String) throws -> URL {
        guard !raw.isEmpty,
              let parsed = URL(string: raw),
              let host = parsed.host,
              !host.isEmpty else {
            throw Self.validationError("Invalid \(kind) URL for track '\(trackId)' in catalog '\(id)' (\(Self.redactURL(raw))).")
        }
        guard parsed.user == nil, parsed.password == nil, parsed.fragment == nil else {
            throw Self.validationError(
                "Disallowed userinfo or fragment in \(kind) URL for track '\(trackId)' in catalog '\(id)' (\(Self.redactURL(raw)))."
            )
        }
        guard !parsed.pathComponents.contains("..") else {
            throw Self.validationError(
                "Disallowed parent path segment in \(kind) URL for track '\(trackId)' in catalog '\(id)' (\(Self.redactURL(raw)))."
            )
        }
        guard parsed.scheme?.lowercased() == "https" else {
            throw Self.validationError(
                "Shipped \(kind) URL must use HTTPS for track '\(trackId)' in catalog '\(id)' (\(Self.redactURL(raw)))."
            )
        }
        return parsed
    }

    private static func redactURL(_ raw: String) -> String {
        guard !raw.isEmpty,
              var components = URLComponents(string: raw),
              let scheme = components.scheme?.lowercased(), !scheme.isEmpty,
              let host = components.host, !host.isEmpty else {
            return "<invalid-url>"
        }
        components.user = nil
        components.password = nil
        components.query = nil
        components.fragment = nil
        return components.string ?? "\(scheme)://\(host)"
    }

    fileprivate static func validationError(_ message: String) -> Error {
        CocoaError(.coderReadCorrupt, userInfo: [NSLocalizedDescriptionKey: message])
    }
}

struct DemoPlaylistCollection: Decodable, Equatable, Sendable {
    let v: Int
    let playlists: [DemoPlaylist]

    init(v: Int = DemoPlaylist.supportedSchemaVersion, playlists: [DemoPlaylist]) {
        self.v = v
        self.playlists = playlists
    }

    static func load(bundle: Bundle = .main) throws -> DemoPlaylistCollection {
        guard let url = bundle.url(forResource: "DemoPlaylists", withExtension: "json") else {
            throw CocoaError(.fileNoSuchFile, userInfo: [NSFilePathErrorKey: "DemoPlaylists.json"])
        }
        return try load(from: url)
    }

    static func load(from url: URL) throws -> DemoPlaylistCollection {
        try decode(data: Data(contentsOf: url))
    }

    static func decode(data: Data) throws -> DemoPlaylistCollection {
        let collection = try JSONDecoder().decode(DemoPlaylistCollection.self, from: data)
        try collection.validate()
        return collection
    }

    func validate() throws {
        guard v == DemoPlaylist.supportedSchemaVersion else {
            throw DemoPlaylist.validationError("Unsupported playlist collection version \(v).")
        }
        guard !playlists.isEmpty else {
            throw DemoPlaylist.validationError("Playlist collection must contain at least one catalog.")
        }

        var seenCatalogIds: Set<String> = []
        for catalog in playlists {
            try catalog.validate()
            if !seenCatalogIds.insert(catalog.id).inserted {
                throw DemoPlaylist.validationError("Duplicate catalog id '\(catalog.id)' in playlist collection.")
            }
        }
    }
}
