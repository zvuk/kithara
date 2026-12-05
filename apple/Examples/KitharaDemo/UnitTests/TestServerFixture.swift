import Foundation

enum TestServerFixture {
    static let environmentVariable = "KITHARA_TEST_SERVER_URL"

    static var baseURL: URL? {
        guard
            let value = ProcessInfo.processInfo.environment[environmentVariable],
            !value.isEmpty,
            let url = URL(string: value),
            let scheme = url.scheme,
            ["http", "https"].contains(scheme),
            url.host != nil
        else {
            return nil
        }
        return url
    }

    enum FixtureError: Error, LocalizedError {
        case missingBaseURL
        case invalidFixturePath(String)
        case invalidResponse(URL)
        case unexpectedStatus(URL, Int, String)

        var errorDescription: String? {
            switch self {
            case .missingBaseURL:
                "\(TestServerFixture.environmentVariable) is unset or is not a valid HTTP URL"
            case let .invalidFixturePath(path):
                "Could not build a test-server URL for fixture path \(path)"
            case let .invalidResponse(url):
                "Test server returned a non-HTTP response for \(url.absoluteString)"
            case let .unexpectedStatus(url, status, body):
                "Test server returned HTTP \(status) for \(url.absoluteString): \(body)"
            }
        }
    }

    /// How an MP3 fixture records its own playback length. Mirrors the
    /// server's `Mp3Shape`.
    enum Mp3Shape: String, Encodable, Sendable {
        /// The asset exactly as encoded: a leading Xing/Info frame carries the
        /// frame count. Also the only shape a non-MP3 asset has.
        case tagged
        /// The same audio with that frame dropped, so the stream's byte length
        /// is the only record of its duration.
        case headerless
    }

    enum Content: Encodable, Sendable {
        case htmlError
        case status(code: UInt16)
        case bytes(Data, contentType: String?)
        /// Serve a fixture the server already has on disk. Preferred over
        /// ``bytes(_:contentType:)`` for anything sizeable — uploading a
        /// multi-megabyte body is rejected by the request-body limit.
        case asset(name: String)
        /// Serve one body the fixture generator produces, named the way
        /// ``signal(_:)`` names it, in `shape`. Generated bodies have no path
        /// under `assets/`, so they need their own case.
        case signal(name: String, shape: Mp3Shape)

        private enum CodingKeys: String, CodingKey {
            case kind
            case code
            case base64
            case contentType = "content_type"
            case name
            case shape
        }

        func encode(to encoder: Encoder) throws {
            var container = encoder.container(keyedBy: CodingKeys.self)
            switch self {
            case .htmlError:
                try container.encode("html_error", forKey: .kind)
            case let .status(code):
                try container.encode("status", forKey: .kind)
                try container.encode(code, forKey: .code)
            case let .bytes(data, contentType):
                try container.encode("bytes", forKey: .kind)
                try container.encode(data.base64EncodedString(), forKey: .base64)
                try container.encodeIfPresent(contentType, forKey: .contentType)
            case let .asset(name):
                try container.encode("asset", forKey: .kind)
                try container.encode(name, forKey: .name)
            case let .signal(name, shape):
                try container.encode("signal", forKey: .kind)
                try container.encode(name, forKey: .name)
                try container.encode(shape, forKey: .shape)
            }
        }
    }

    enum Delivery: Encodable, Sendable {
        case normal
        case range
        case earlyClose(afterBytes: Int)
        case stallAfter(afterBytes: Int)
        case gated(afterBytes: Int)
        case throttle(chunk: Int, delayMilliseconds: UInt64)

        private enum CodingKeys: String, CodingKey {
            case kind
            case afterBytes = "after_bytes"
            case chunk
            case delayMilliseconds = "delay_ms"
        }

        func encode(to encoder: Encoder) throws {
            var container = encoder.container(keyedBy: CodingKeys.self)
            switch self {
            case .normal:
                try container.encode("normal", forKey: .kind)
            case .range:
                try container.encode("range", forKey: .kind)
            case let .earlyClose(afterBytes):
                try container.encode("early_close", forKey: .kind)
                try container.encode(afterBytes, forKey: .afterBytes)
            case let .stallAfter(afterBytes):
                try container.encode("stall_after", forKey: .kind)
                try container.encode(afterBytes, forKey: .afterBytes)
            case let .gated(afterBytes):
                try container.encode("gated", forKey: .kind)
                try container.encode(afterBytes, forKey: .afterBytes)
            case let .throttle(chunk, delayMilliseconds):
                try container.encode("throttle", forKey: .kind)
                try container.encode(chunk, forKey: .chunk)
                try container.encode(delayMilliseconds, forKey: .delayMilliseconds)
            }
        }
    }

    struct Behavior: Encodable, Sendable {
        let content: Content
        let delivery: Delivery
    }

    struct BehaviorHandle: Sendable {
        let token: String
        let url: URL

        func childURL(_ path: String) -> URL {
            path.split(separator: "/", omittingEmptySubsequences: true)
                .reduce(url) { result, component in
                    result.appendingPathComponent(String(component))
                }
        }
    }

    /// How the server answers data routes while the outage switch is thrown.
    ///
    /// The modes differ in the error class the client observes. `unavailable` is
    /// a reachable server saying "not now"; `transportFailure` is the shape a
    /// device sees in airplane mode, where nothing answers at all. A recovery
    /// contract can hold for one class and fail for the other, so a test has to
    /// name the one it means.
    enum NetworkMode: String, Encodable, Sendable {
        case online
        case unavailable
        case transportFailure = "transport_failure"
    }

    private struct NetworkRequest: Encodable {
        let mode: NetworkMode
    }

    private struct TokenResponse: Decodable {
        let token: String
    }

    static func requireBaseURL() throws -> URL {
        guard let baseURL else {
            throw FixtureError.missingBaseURL
        }
        return baseURL
    }

    static func url(_ path: String) throws -> URL {
        var baseURL = try requireBaseURL()
        baseURL.appendPathComponent("")
        let relativePath = path.drop(while: { $0 == "/" })
        guard let result = URL(string: String(relativePath), relativeTo: baseURL)?.absoluteURL else {
            throw FixtureError.invalidFixturePath(path)
        }
        return result
    }

    static func asset(_ name: String) throws -> URL {
        try url("assets/\(name.trimmingCharacters(in: CharacterSet(charactersIn: "/")))")
    }

    /// URL of one generated body, named `{accessor}.{ext}`.
    static func signal(_ name: String) throws -> URL {
        try url("signal/\(name.trimmingCharacters(in: CharacterSet(charactersIn: "/")))")
    }

    /// The generated body `name` served in `shape`, over a range-capable route.
    ///
    /// `tagged` keeps the plain `/signal/*` URL so existing traps are
    /// unchanged; any other shape needs the server to reshape the bytes, which
    /// only a registered behavior can do.
    static func signal(_ name: String, shape: Mp3Shape) async throws -> URL {
        guard shape != .tagged else {
            return try signal(name)
        }
        let handle = try await registerBehavior(
            .init(content: .signal(name: name, shape: shape), delivery: .range)
        )
        return handle.childURL(name)
    }

    static func streamHQ(_ name: String) throws -> URL {
        var components = URLComponents(url: try url("streamhq"), resolvingAgainstBaseURL: false)
        let trimmedName = name.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        components?.queryItems = [URLQueryItem(name: "name", value: trimmedName)]
        guard let result = components?.url else {
            throw FixtureError.invalidFixturePath(name)
        }
        return result
    }

    static func pacedHlsMasterURL(
        chunk: Int = 3072,
        delayMilliseconds: UInt64 = 250,
        live: Bool = false
    ) async throws -> URL {
        try await hlsFixture(live: live) { _ in
            .throttle(chunk: chunk, delayMilliseconds: delayMilliseconds)
        }.url
    }

    static func gatedHlsFixture() async throws -> (url: URL, withheld: [BehaviorHandle]) {
        try await hlsFixture { $0 < 2 ? .normal : .gated(afterBytes: 1024) }
    }

    private static func hlsFixture(
        live: Bool = false,
        delivery: (Int) -> Delivery
    ) async throws -> (url: URL, withheld: [BehaviorHandle]) {
        let variant = "index-slq-a1.m3u8"
        let initialization = "init-slq-a1.mp4"
        let playlist = try await fixtureText(at: asset("hls/\(variant)"))

        var rewritten: [String] = []
        var withheld: [BehaviorHandle] = []
        var segmentIndex = 0
        for substring in playlist.split(separator: "\n", omittingEmptySubsequences: false) {
            let line = String(substring)
            if live && (line == "#EXT-X-ENDLIST" || line.hasPrefix("#EXT-X-PLAYLIST-TYPE:")) { continue }
            if line.hasPrefix("#EXT-X-MAP:") {
                rewritten.append(
                    line.replacingOccurrences(
                        of: initialization,
                        with: try asset("hls/\(initialization)").absoluteString
                    )
                )
            } else if !line.isEmpty, !line.hasPrefix("#") {
                let selected = delivery(segmentIndex)
                segmentIndex += 1
                let segment = try await registerBehavior(
                    .init(content: .asset(name: "hls/\(line)"), delivery: selected)
                )
                if case .gated = selected { withheld.append(segment) }
                rewritten.append(segment.childURL(line).absoluteString)
            } else {
                rewritten.append(line)
            }
        }

        let media = try await registerBehavior(
            .init(
                content: .bytes(
                    Data(rewritten.joined(separator: "\n").utf8),
                    contentType: "application/vnd.apple.mpegurl"
                ),
                delivery: .normal
            )
        )
        let master = """
        #EXTM3U
        #EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=66005,CODECS="mp4a.40.2"
        \(media.childURL(variant).absoluteString)

        """
        let masterHandle = try await registerBehavior(
            .init(
                content: .bytes(
                    Data(master.utf8),
                    contentType: "application/vnd.apple.mpegurl"
                ),
                delivery: .normal
            )
        )
        return (masterHandle.childURL("master.m3u8"), withheld)
    }

    private static func fixtureText(at url: URL) async throws -> String {
        let (data, response) = try await URLSession.shared.data(from: url)
        guard let http = response as? HTTPURLResponse else {
            throw FixtureError.invalidResponse(url)
        }
        guard http.statusCode == 200 else {
            let body = String(data: data, encoding: .utf8) ?? "<non-UTF-8 body>"
            throw FixtureError.unexpectedStatus(url, http.statusCode, body)
        }
        guard let text = String(data: data, encoding: .utf8) else {
            throw FixtureError.invalidResponse(url)
        }
        return text
    }

    static func requested(_ handle: BehaviorHandle) async throws -> Int {
        let text = try await fixtureText(at: url("control/behavior/\(handle.token)/requested"))
        return try JSONDecoder().decode(Int.self, from: Data(text.utf8))
    }

    static func pending(_ handle: BehaviorHandle) async throws -> Int {
        let text = try await fixtureText(at: url("control/behavior/\(handle.token)/pending"))
        return try JSONDecoder().decode(Int.self, from: Data(text.utf8))
    }

    static func release(_ handle: BehaviorHandle) async throws {
        _ = try await post(Optional<String>.none, to: "control/behavior/\(handle.token)/release", expectedStatus: 204)
    }

    static func setNetwork(_ mode: NetworkMode) async throws {
        _ = try await post(
            NetworkRequest(mode: mode),
            to: "control/network",
            expectedStatus: 204
        )
    }

    static func withRestoredNetwork(
        isolation: isolated (any Actor)? = #isolation,
        _ operation: () async throws -> Void
    ) async throws {
        try await setNetwork(.online)
        do {
            try await operation()
        } catch {
            let operationError = error
            try await setNetwork(.online)
            throw operationError
        }
        try await setNetwork(.online)
    }

    static func registerBehavior(_ behavior: Behavior) async throws -> BehaviorHandle {
        let data = try await post(
            behavior,
            to: "control/behavior",
            expectedStatus: 200
        )
        let token = try JSONDecoder().decode(TokenResponse.self, from: data).token
        return BehaviorHandle(token: token, url: try url("behavior/\(token)"))
    }

    private static func post<Body: Encodable>(
        _ body: Body?,
        to path: String,
        expectedStatus: Int
    ) async throws -> Data {
        let endpoint = try url(path)
        var request = URLRequest(url: endpoint)
        request.httpMethod = "POST"
        if let body {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONEncoder().encode(body)
        }

        let (data, response) = try await URLSession.shared.data(for: request)
        guard let response = response as? HTTPURLResponse else {
            throw FixtureError.invalidResponse(endpoint)
        }
        guard response.statusCode == expectedStatus else {
            let responseBody = String(data: data, encoding: .utf8) ?? "<non-UTF-8 body>"
            throw FixtureError.unexpectedStatus(endpoint, response.statusCode, responseBody)
        }
        return data
    }
}
