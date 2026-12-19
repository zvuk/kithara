#!/usr/bin/env swift
import CryptoKit
import Darwin
import Foundation

private enum Config {
    static let schemaVersion = 1
    static let maxRemoteManifests = 8
    static let maxManifestBytes = 2 * 1024 * 1024
    static let maxStagedIndexBytes = 64 * 1024
    static let maxTracksPerManifest = 250
    static let httpTimeoutSeconds: TimeInterval = 15
    static let allowedManifestHosts: Set<String> = ["media.silvercomet.top"]
}

private struct Track: Codable, Equatable {
    let id: String
    let title: String
    let url: String
    let grid: String
    let license: String?
}

private struct CatalogManifest: Codable, Equatable {
    let v: Int
    let id: String
    let title: String
    let tracks: [Track]
}

private struct CatalogCollection: Codable {
    let v: Int
    let playlists: [CatalogManifest]
}

private struct StagedEntry: Codable {
    let url: String
    let sha256: String
    let file: String
}

private struct StagedIndex: Codable {
    let v: Int
    let entries: [StagedEntry]
}

private struct ScriptError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

private struct CLIOptions {
    var openManifestPath: String?
    var outputPath: String?
    var explicitOutputPath = false
    var stageToDir: String?
    var stagedDir: String?
}

private func redactURL(_ raw: String) -> String {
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

private func describeDecodingError(_ error: Error) -> String {
    func formatPath(_ path: [CodingKey]) -> String {
        let joined = path.map { key in
            if let index = key.intValue { return "[\(index)]" }
            if key.stringValue.contains("://") { return redactURL(key.stringValue) }
            return key.stringValue
        }.joined(separator: ".")
        return joined.isEmpty ? "<root>" : joined
    }

    guard let decodingError = error as? DecodingError else {
        return error.localizedDescription
    }
    switch decodingError {
    case .keyNotFound(let key, let context):
        return "missing key '\(key.stringValue)' at \(formatPath(context.codingPath))"
    case .typeMismatch(let expected, let context):
        return "type mismatch for \(expected) at \(formatPath(context.codingPath))"
    case .valueNotFound(let expected, let context):
        return "missing \(expected) value at \(formatPath(context.codingPath))"
    case .dataCorrupted(let context):
        return "malformed JSON at \(formatPath(context.codingPath))"
    @unknown default:
        return "unsupported JSON decoding failure"
    }
}

private func sha256Hex(_ data: Data) -> String {
    SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
}

private func isValidSHA256Hex(_ digest: String) -> Bool {
    digest.count == 64 && digest.unicodeScalars.allSatisfy { scalar in
        (scalar.value >= 48 && scalar.value <= 57) || (scalar.value >= 97 && scalar.value <= 102)
    }
}

private func canonicalPathResolvingAncestors(_ url: URL) -> URL {
    let standardized = url.standardizedFileURL
    let files = FileManager.default
    var current = standardized
    var trailing: [String] = []
    while current.path != "/" {
        if (try? files.attributesOfItem(atPath: current.path)) != nil {
            return trailing.reversed().reduce(current.resolvingSymlinksInPath().standardizedFileURL) {
                $0.appendingPathComponent($1)
            }
        }
        trailing.append(current.lastPathComponent)
        current = current.deletingLastPathComponent()
    }
    return standardized.resolvingSymlinksInPath()
}

private func findRepositoryRoot(startingAt url: URL) -> URL? {
    let files = FileManager.default
    var current = canonicalPathResolvingAncestors(url)
    while true {
        let gitMarker = current.appendingPathComponent(".git")
        if (try? files.attributesOfItem(atPath: gitMarker.path)) != nil {
            return current.standardizedFileURL.resolvingSymlinksInPath()
        }
        let parent = current.deletingLastPathComponent()
        if parent.path == current.path {
            return nil
        }
        current = parent
    }
}

private func validateStagingWriteDestination(_ rawPath: String) throws {
    let candidate = URL(fileURLWithPath: rawPath)
    let files = FileManager.default
    if let attrs = try? files.attributesOfItem(atPath: candidate.path),
       let fileType = attrs[.type] as? FileAttributeType {
        if fileType == .typeSymbolicLink {
            throw ScriptError(message: "--stage-to must not be a symlink.")
        }
        if fileType != .typeDirectory {
            throw ScriptError(message: "--stage-to path exists and is not a directory.")
        }
    }

    let canonicalTarget = canonicalPathResolvingAncestors(candidate)
    if findRepositoryRoot(startingAt: canonicalTarget) != nil {
        throw ScriptError(message: "--stage-to must target a directory outside any Git repository checkout.")
    }
}

private func readBoundedRegularFile(at resolvedURL: URL, maxBytes: Int, label: String) throws -> Data {
    let attrs: [FileAttributeKey: Any]
    do {
        attrs = try FileManager.default.attributesOfItem(atPath: resolvedURL.path)
    } catch {
        throw ScriptError(message: "\(label) is missing.")
    }
    guard let fileType = attrs[.type] as? FileAttributeType, fileType == .typeRegular else {
        throw ScriptError(message: "\(label) must be a regular file.")
    }
    guard let reportedSize = (attrs[.size] as? NSNumber)?.int64Value,
          reportedSize >= 0,
          reportedSize <= Int64(maxBytes) else {
        throw ScriptError(message: "\(label) exceeds \(maxBytes) byte cap.")
    }
    let handle = try FileHandle(forReadingFrom: resolvedURL)
    defer { try? handle.close() }
    let data = try handle.read(upToCount: maxBytes + 1) ?? Data()
    guard data.count <= maxBytes else {
        throw ScriptError(message: "\(label) exceeds \(maxBytes) byte cap.")
    }
    return data
}

private func readRegularFileInside(
    directory canonicalDir: URL,
    relativeName: String,
    maxBytes: Int,
    label: String
) throws -> Data {
    guard !relativeName.isEmpty,
          relativeName != ".",
          !relativeName.contains("/"),
          !relativeName.contains("\\"),
          !relativeName.contains("..") else {
        throw ScriptError(message: "Invalid staged filename for \(label).")
    }
    let candidate = canonicalDir.appendingPathComponent(relativeName)
    let attrs: [FileAttributeKey: Any]
    do {
        attrs = try FileManager.default.attributesOfItem(atPath: candidate.path)
    } catch {
        throw ScriptError(message: "\(label) is missing.")
    }
    guard let fileType = attrs[.type] as? FileAttributeType, fileType == .typeRegular else {
        throw ScriptError(message: "\(label) must be a regular file.")
    }
    let resolved = candidate.resolvingSymlinksInPath().standardizedFileURL
    guard resolved.path.hasPrefix(canonicalDir.path + "/") else {
        throw ScriptError(message: "\(label) escapes staging directory.")
    }
    return try readBoundedRegularFile(at: resolved, maxBytes: maxBytes, label: label)
}

private func parseOptions() throws -> CLIOptions {
    var options = CLIOptions()
    let env = ProcessInfo.processInfo.environment
    var index = 1
    let args = CommandLine.arguments

    func nextTrimmedValue(for flag: String) throws -> String {
        index += 1
        guard index < args.count else {
            throw ScriptError(message: "Missing value for flag \(flag).")
        }
        let trimmed = args[index].trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw ScriptError(message: "Value for flag \(flag) must not be empty.")
        }
        return trimmed
    }

    while index < args.count {
        let arg = args[index]
        switch arg {
        case "--open-manifest":
            options.openManifestPath = try nextTrimmedValue(for: arg)
        case "--output":
            options.outputPath = try nextTrimmedValue(for: arg)
            options.explicitOutputPath = true
        case "--stage-to":
            options.stageToDir = try nextTrimmedValue(for: arg)
        case "--staged-dir":
            options.stagedDir = try nextTrimmedValue(for: arg)
        default:
            throw ScriptError(message: "Unknown argument: \(arg)")
        }
        index += 1
    }

    if let envStaged = env["KITHARA_DEMO_PLAYLIST_STAGED_DIR"] {
        let trimmed = envStaged.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw ScriptError(message: "KITHARA_DEMO_PLAYLIST_STAGED_DIR must not be empty when set.")
        }
        if options.stagedDir == nil {
            options.stagedDir = trimmed
        }
    }

    if options.stageToDir != nil && options.stagedDir != nil {
        throw ScriptError(message: "--stage-to and --staged-dir / KITHARA_DEMO_PLAYLIST_STAGED_DIR cannot be used together.")
    }
    if options.stageToDir != nil && options.explicitOutputPath {
        throw ScriptError(message: "--stage-to and --output cannot be used together.")
    }

    if options.openManifestPath == nil, let srcroot = env["SRCROOT"]?.trimmingCharacters(in: .whitespacesAndNewlines), !srcroot.isEmpty {
        options.openManifestPath = "\(srcroot)/Resources/MixPlaylist/playlist.json"
    }
    if options.outputPath == nil,
       let targetBuildDir = env["TARGET_BUILD_DIR"]?.trimmingCharacters(in: .whitespacesAndNewlines), !targetBuildDir.isEmpty,
       let resourcesRel = env["UNLOCALIZED_RESOURCES_FOLDER_PATH"]?.trimmingCharacters(in: .whitespacesAndNewlines), !resourcesRel.isEmpty {
        options.outputPath = "\(targetBuildDir)/\(resourcesRel)/DemoPlaylists.json"
    }

    return options
}

private func parseRemoteURLs(from env: [String: String]) throws -> [String] {
    guard let raw = env["KITHARA_DEMO_PLAYLIST_URLS"]?.trimmingCharacters(in: .whitespacesAndNewlines),
          !raw.isEmpty else {
        return []
    }
    let data = Data(raw.utf8)
    let urls: [String]
    do {
        urls = try JSONDecoder().decode([String].self, from: data)
    } catch {
        throw ScriptError(message: "KITHARA_DEMO_PLAYLIST_URLS must be a JSON array of HTTPS URLs (\(describeDecodingError(error))).")
    }
    guard urls.count <= Config.maxRemoteManifests else {
        throw ScriptError(message: "KITHARA_DEMO_PLAYLIST_URLS exceeds cap of \(Config.maxRemoteManifests) manifests (got \(urls.count)).")
    }
    var seen: Set<String> = []
    for rawURL in urls {
        _ = try validateManifestOriginURL(rawURL)
        if !seen.insert(rawURL).inserted {
            throw ScriptError(message: "Duplicate manifest URL in KITHARA_DEMO_PLAYLIST_URLS: \(redactURL(rawURL))")
        }
    }
    return urls
}

private func parsePinnedSHA256s(from env: [String: String]) throws -> [String: String] {
    guard let raw = env["KITHARA_DEMO_PLAYLIST_SHA256S"]?.trimmingCharacters(in: .whitespacesAndNewlines),
          !raw.isEmpty else {
        return [:]
    }
    let map: [String: String]
    do {
        map = try JSONDecoder().decode([String: String].self, from: Data(raw.utf8))
    } catch {
        throw ScriptError(message: "KITHARA_DEMO_PLAYLIST_SHA256S must be a JSON object mapping URL to lowercase 64-char sha256 hex.")
    }
    for (url, digest) in map {
        guard isValidSHA256Hex(digest) else {
            throw ScriptError(message: "Invalid lowercase 64-char SHA-256 digest for \(redactURL(url)).")
        }
    }
    return map
}

private func validateHTTPSURL(_ raw: String, context: String) throws -> URL {
    guard !raw.isEmpty,
          let url = URL(string: raw),
          let scheme = url.scheme?.lowercased(), scheme == "https",
          let host = url.host, !host.isEmpty else {
        throw ScriptError(message: "Invalid HTTPS URL for \(context): '\(redactURL(raw))'")
    }
    guard url.user == nil, url.password == nil, url.fragment == nil else {
        throw ScriptError(message: "Disallowed userinfo or fragment in URL for \(context): '\(redactURL(raw))'")
    }
    guard !url.pathComponents.contains("..") else {
        throw ScriptError(message: "Disallowed '..' segment in URL for \(context): '\(redactURL(raw))'")
    }
    return url
}

private func validateManifestOriginURL(_ raw: String) throws -> URL {
    let url = try validateHTTPSURL(raw, context: "remote manifest")
    let host = (url.host ?? "").lowercased()
    guard Config.allowedManifestHosts.contains(host) else {
        throw ScriptError(message: "Manifest host '\(host)' is not allowed for '\(redactURL(raw))'; expected one of \(Config.allowedManifestHosts.sorted()).")
    }
    return url
}

private func validateManifest(_ data: Data, sourceLabel: String) throws -> CatalogManifest {
    guard data.count <= Config.maxManifestBytes else {
        throw ScriptError(message: "Manifest '\(sourceLabel)' exceeds \(Config.maxManifestBytes) byte cap (got \(data.count) bytes).")
    }
    let manifest: CatalogManifest
    do {
        manifest = try JSONDecoder().decode(CatalogManifest.self, from: data)
    } catch {
        throw ScriptError(message: "Failed to decode v1 manifest '\(sourceLabel)': \(describeDecodingError(error)).")
    }

    let trimmedId = manifest.id.trimmingCharacters(in: .whitespacesAndNewlines)
    guard manifest.v == Config.schemaVersion else {
        throw ScriptError(message: "Unsupported schema version \(manifest.v) in manifest '\(sourceLabel)'.")
    }
    guard !trimmedId.isEmpty, trimmedId == manifest.id else {
        throw ScriptError(message: "Catalog id must be non-empty without surrounding whitespace in '\(sourceLabel)'.")
    }
    guard !manifest.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
        throw ScriptError(message: "Catalog title must not be empty for '\(manifest.id)' in '\(sourceLabel)'.")
    }
    guard !manifest.tracks.isEmpty else {
        throw ScriptError(message: "Catalog '\(manifest.id)' in '\(sourceLabel)' must contain at least one track.")
    }
    guard manifest.tracks.count <= Config.maxTracksPerManifest else {
        throw ScriptError(message: "Catalog '\(manifest.id)' exceeds cap of \(Config.maxTracksPerManifest) tracks (got \(manifest.tracks.count)).")
    }

    var seenTracks: [String: Track] = [:]
    for track in manifest.tracks {
        guard let numericId = Int(track.id), numericId > 0, String(numericId) == track.id else {
            throw ScriptError(message: "Invalid positive integer track id '\(track.id)' in catalog '\(manifest.id)'.")
        }
        guard !track.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw ScriptError(message: "Empty title for track '\(track.id)' in catalog '\(manifest.id)'.")
        }
        if let license = track.license, license.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            throw ScriptError(message: "Empty license string for track '\(track.id)' in catalog '\(manifest.id)'.")
        }
        if let previous = seenTracks[track.id] {
            guard previous == track else {
                throw ScriptError(message: "Duplicate track id '\(track.id)' in catalog '\(manifest.id)' has mismatched metadata.")
            }
        } else {
            seenTracks[track.id] = track
        }

        let audioURL = try validateHTTPSURL(
            track.url,
            context: "catalog '\(manifest.id)' track '\(track.id)' audio"
        )
        guard audioURL.pathExtension.lowercased() == "mp3" else {
            throw ScriptError(
                message: "Audio URL must have .mp3 extension for track '\(track.id)' in catalog '\(manifest.id)' (\(redactURL(track.url)))."
            )
        }
        let audioStem = audioURL.deletingPathExtension().lastPathComponent
        guard audioStem == track.id else {
            throw ScriptError(
                message: "Audio URL stem '\(audioStem)' does not match track '\(track.id)' in catalog '\(manifest.id)' (\(redactURL(track.url)))."
            )
        }

        let gridURL = try validateHTTPSURL(
            track.grid,
            context: "catalog '\(manifest.id)' track '\(track.id)' beat-grid"
        )
        guard gridURL.pathExtension.lowercased() == "json" else {
            throw ScriptError(
                message: "Beat-grid URL must have .json extension for track '\(track.id)' in catalog '\(manifest.id)' (\(redactURL(track.grid)))."
            )
        }
        let gridStem = gridURL.deletingPathExtension().lastPathComponent
        guard gridStem == track.id else {
            throw ScriptError(
                message: "Beat-grid URL stem '\(gridStem)' does not match track '\(track.id)' in catalog '\(manifest.id)' (\(redactURL(track.grid)))."
            )
        }
    }

    return manifest
}

private func verifyDigestIfPinned(data: Data, url: String, pinned: [String: String]) throws {
    guard let expected = pinned[url] else { return }
    let actual = sha256Hex(data)
    guard actual == expected else {
        throw ScriptError(message: "SHA-256 mismatch for \(redactURL(url)): expected \(expected), got \(actual).")
    }
}

private final class ManifestFetchDelegate: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let lock = NSLock()
    private var received = Data()
    private var httpStatus: Int?
    private var failure: Error?
    private let semaphore = DispatchSemaphore(value: 0)
    private let maxBytes: Int
    private let redactedOrigin: String

    init(maxBytes: Int, redactedOrigin: String) {
        self.maxBytes = maxBytes
        self.redactedOrigin = redactedOrigin
    }

    func fetch(url: URL) throws -> Data {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = Config.httpTimeoutSeconds
        config.timeoutIntervalForResource = Config.httpTimeoutSeconds
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.urlCache = nil
        config.httpCookieStorage = nil

        let session = URLSession(configuration: config, delegate: self, delegateQueue: nil)
        defer { session.finishTasksAndInvalidate() }

        var request = URLRequest(url: url, timeoutInterval: Config.httpTimeoutSeconds)
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        let task = session.dataTask(with: request)
        task.resume()
        semaphore.wait()

        lock.lock()
        defer { lock.unlock() }
        if let failure {
            throw failure
        }
        guard let httpStatus else {
            throw ScriptError(message: "Missing HTTP response for \(redactedOrigin).")
        }
        guard httpStatus == 200 else {
            throw ScriptError(message: "Expected HTTP 200 for \(redactedOrigin), got HTTP \(httpStatus).")
        }
        return received
    }

    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        guard let redirectURL = request.url else {
            setFailure(ScriptError(message: "Redirect missing target URL from \(redactedOrigin)."), canceling: task)
            completionHandler(nil)
            return
        }
        do {
            _ = try validateManifestOriginURL(redirectURL.absoluteString)
            completionHandler(request)
        } catch {
            setFailure(error, canceling: task)
            completionHandler(nil)
        }
    }

    func urlSession(
        _ session: URLSession,
        dataTask: URLSessionDataTask,
        didReceive response: URLResponse,
        completionHandler: @escaping (URLSession.ResponseDisposition) -> Void
    ) {
        guard let http = response as? HTTPURLResponse else {
            setFailure(ScriptError(message: "Non-HTTP response for \(redactedOrigin)."), canceling: dataTask)
            completionHandler(.cancel)
            return
        }
        lock.lock()
        httpStatus = http.statusCode
        lock.unlock()

        if http.statusCode != 200 {
            let label = response.url.map { redactURL($0.absoluteString) } ?? redactedOrigin
            setFailure(
                ScriptError(message: "Expected HTTP 200 for \(label), got HTTP \(http.statusCode)."),
                canceling: dataTask
            )
            completionHandler(.cancel)
            return
        }
        if response.expectedContentLength > Int64(maxBytes) {
            setFailure(
                ScriptError(message: "Manifest Content-Length \(response.expectedContentLength) exceeds \(maxBytes) byte cap for \(redactedOrigin)."),
                canceling: dataTask
            )
            completionHandler(.cancel)
            return
        }
        completionHandler(.allow)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        lock.lock()
        if received.count + data.count > maxBytes {
            failure = ScriptError(message: "Manifest payload exceeded \(maxBytes) byte cap for \(redactedOrigin).")
            lock.unlock()
            dataTask.cancel()
            return
        }
        received.append(data)
        lock.unlock()
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        lock.lock()
        if failure == nil, let error {
            let nsError = error as NSError
            failure = ScriptError(message: "Network request failed (\(nsError.domain) \(nsError.code)) for \(redactedOrigin).")
        }
        lock.unlock()
        semaphore.signal()
    }

    private func setFailure(_ error: Error, canceling task: URLSessionTask) {
        lock.lock()
        if failure == nil {
            failure = error
        }
        lock.unlock()
        task.cancel()
    }
}

private func isOwnStaleTempArtifact(
    name: String,
    targetFileName: String,
    currentPID: Int32 = ProcessInfo.processInfo.processIdentifier
) -> Bool {
    let prefix = ".\(targetFileName)."
    let suffix = ".tmp"
    guard name.hasPrefix(prefix), name.hasSuffix(suffix) else { return false }
    let middle = name.dropFirst(prefix.count).dropLast(suffix.count)
    let parts = middle.split(separator: ".", omittingEmptySubsequences: false)
    guard parts.count == 2 else { return false }
    let pidText = String(parts[0])
    guard let pid = Int32(pidText), pid > 0, String(pid) == pidText else { return false }
    guard UUID(uuidString: String(parts[1])) != nil else { return false }
    if pid == currentPID {
        return true
    }
    errno = 0
    return Darwin.kill(pid, 0) != 0 && errno == ESRCH
}

private func removeStaleTempArtifacts(near outputURL: URL) {
    let files = FileManager.default
    let parent = outputURL.deletingLastPathComponent()
    let targetFileName = outputURL.lastPathComponent
    guard let entries = try? files.contentsOfDirectory(atPath: parent.path) else { return }
    for entry in entries where isOwnStaleTempArtifact(name: entry, targetFileName: targetFileName) {
        let candidate = parent.appendingPathComponent(entry)
        guard let attrs = try? files.attributesOfItem(atPath: candidate.path),
              let fileType = attrs[.type] as? FileAttributeType,
              fileType == .typeRegular else {
            continue
        }
        try? files.removeItem(at: candidate)
    }
}

private func writeAtomically(data: Data, to outputURL: URL, stagingDirectory: URL? = nil) throws {
    let files = FileManager.default
    let parent = outputURL.deletingLastPathComponent()
    try files.createDirectory(at: parent, withIntermediateDirectories: true)
    removeStaleTempArtifacts(near: outputURL)

    let stageParent = stagingDirectory ?? parent
    try files.createDirectory(at: stageParent, withIntermediateDirectories: true)
    let stageFileName = ".\(outputURL.lastPathComponent).\(ProcessInfo.processInfo.processIdentifier).\(UUID().uuidString).tmp"
    let stagedURL = stageParent.appendingPathComponent(stageFileName)

    do {
        try data.write(to: stagedURL, options: .atomic)
        if Darwin.rename(stagedURL.path, outputURL.path) == 0 {
            return
        }
        if errno == EXDEV {
            _ = try files.replaceItemAt(outputURL, withItemAt: stagedURL)
            return
        }
        throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
    } catch {
        try? files.removeItem(at: stagedURL)
        throw error
    }
}

private func bundleScratchDirectory(env: [String: String]) -> URL {
    if let derived = env["DERIVED_FILE_DIR"]?.trimmingCharacters(in: .whitespacesAndNewlines),
       !derived.isEmpty {
        return URL(fileURLWithPath: derived, isDirectory: true).appendingPathComponent("fetch-playlists", isDirectory: true)
    }
    return FileManager.default.temporaryDirectory.appendingPathComponent("fetch-playlists-\(ProcessInfo.processInfo.processIdentifier)", isDirectory: true)
}

private func resolveRemotePayloads(
    urls: [String],
    stagedDir: String?
) throws -> [Data] {
    guard !urls.isEmpty else { return [] }

    if let stagedDir {
        let dirURL = URL(fileURLWithPath: stagedDir)
        let dirAttrs = try FileManager.default.attributesOfItem(atPath: dirURL.path)
        guard let dirType = dirAttrs[.type] as? FileAttributeType, dirType == .typeDirectory else {
            throw ScriptError(message: "Staged manifest directory must be a non-symlink directory.")
        }
        let canonicalDir = dirURL.standardizedFileURL.resolvingSymlinksInPath()
        let indexData = try readRegularFileInside(
            directory: canonicalDir,
            relativeName: "index.json",
            maxBytes: Config.maxStagedIndexBytes,
            label: "Staged manifest index.json"
        )
        let stagedIndex: StagedIndex
        do {
            stagedIndex = try JSONDecoder().decode(StagedIndex.self, from: indexData)
        } catch {
            throw ScriptError(message: "Staged manifest index.json is invalid (\(describeDecodingError(error))).")
        }
        guard stagedIndex.v == Config.schemaVersion else {
            throw ScriptError(message: "Unsupported staged manifest index version \(stagedIndex.v).")
        }
        guard stagedIndex.entries.map(\.url) == urls else {
            throw ScriptError(message: "Staged manifest index does not match KITHARA_DEMO_PLAYLIST_URLS.")
        }

        return try stagedIndex.entries.map { entry in
            guard isValidSHA256Hex(entry.sha256) else {
                throw ScriptError(message: "Invalid SHA-256 entry in staged index for \(redactURL(entry.url)).")
            }
            guard entry.file == "\(entry.sha256).json" else {
                throw ScriptError(message: "Staged entry filename does not match content hash for \(redactURL(entry.url)).")
            }
            let data = try readRegularFileInside(
                directory: canonicalDir,
                relativeName: entry.file,
                maxBytes: Config.maxManifestBytes,
                label: "Staged manifest payload for \(redactURL(entry.url))"
            )
            let actual = sha256Hex(data)
            guard actual == entry.sha256 else {
                throw ScriptError(message: "Staged manifest digest mismatch for \(redactURL(entry.url)).")
            }
            return data
        }
    }

    return try urls.map { rawURL in
        let parsed = try validateManifestOriginURL(rawURL)
        let label = redactURL(rawURL)
        return try ManifestFetchDelegate(maxBytes: Config.maxManifestBytes, redactedOrigin: label).fetch(url: parsed)
    }
}

private func run() throws {
    let options = try parseOptions()
    let env = ProcessInfo.processInfo.environment

    guard let openManifestPath = options.openManifestPath else {
        throw ScriptError(message: "Missing --open-manifest path or SRCROOT environment variable.")
    }

    let openURL = URL(fileURLWithPath: openManifestPath).standardizedFileURL
    let openData = try readBoundedRegularFile(at: openURL, maxBytes: Config.maxManifestBytes, label: openManifestPath)
    let openCatalog = try validateManifest(openData, sourceLabel: openManifestPath)

    let remoteURLs = try parseRemoteURLs(from: env)
    let pinnedSHA256s = try parsePinnedSHA256s(from: env)

    if let stageToDir = options.stageToDir {
        try validateStagingWriteDestination(stageToDir)

        let remotePayloads = try resolveRemotePayloads(urls: remoteURLs, stagedDir: nil)
        var seenCatalogIds: Set<String> = [openCatalog.id]
        var entries: [StagedEntry] = []

        for (rawURL, payload) in zip(remoteURLs, remotePayloads) {
            try verifyDigestIfPinned(data: payload, url: rawURL, pinned: pinnedSHA256s)
            let manifest = try validateManifest(payload, sourceLabel: redactURL(rawURL))
            if !seenCatalogIds.insert(manifest.id).inserted {
                throw ScriptError(message: "Duplicate catalog id '\(manifest.id)' in \(redactURL(rawURL)).")
            }
            let digest = sha256Hex(payload)
            entries.append(StagedEntry(url: rawURL, sha256: digest, file: "\(digest).json"))
        }

        let stageURL = URL(fileURLWithPath: stageToDir)
        try FileManager.default.createDirectory(at: stageURL, withIntermediateDirectories: true)
        let canonicalStageDir = stageURL.standardizedFileURL.resolvingSymlinksInPath()

        for (entry, payload) in zip(entries, remotePayloads) {
            try writeAtomically(data: payload, to: canonicalStageDir.appendingPathComponent(entry.file))
        }

        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        let indexData = try encoder.encode(StagedIndex(v: Config.schemaVersion, entries: entries))
        try writeAtomically(data: indexData, to: canonicalStageDir.appendingPathComponent("index.json"))
        return
    }

    guard let outputPath = options.outputPath else {
        throw ScriptError(message: "Missing --output path or TARGET_BUILD_DIR / UNLOCALIZED_RESOURCES_FOLDER_PATH.")
    }

    let remotePayloads = try resolveRemotePayloads(urls: remoteURLs, stagedDir: options.stagedDir)
    var catalogs: [CatalogManifest] = [openCatalog]
    var seenCatalogIds: Set<String> = [openCatalog.id]

    for (rawURL, payload) in zip(remoteURLs, remotePayloads) {
        try verifyDigestIfPinned(data: payload, url: rawURL, pinned: pinnedSHA256s)
        let manifest = try validateManifest(payload, sourceLabel: redactURL(rawURL))
        if !seenCatalogIds.insert(manifest.id).inserted {
            throw ScriptError(message: "Duplicate catalog id '\(manifest.id)' between open/remote playlists (\(redactURL(rawURL))).")
        }
        catalogs.append(manifest)
    }

    let collection = CatalogCollection(v: Config.schemaVersion, playlists: catalogs)
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
    var encoded = try encoder.encode(collection)
    encoded.append(0x0A)
    try writeAtomically(
        data: encoded,
        to: URL(fileURLWithPath: outputPath),
        stagingDirectory: bundleScratchDirectory(env: env)
    )
}

do {
    try run()
} catch {
    FileHandle.standardError.write(Data("[fetch-playlists] error: \(error.localizedDescription)\n".utf8))
    exit(1)
}
