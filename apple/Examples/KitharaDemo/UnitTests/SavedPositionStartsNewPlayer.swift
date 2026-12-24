import AVFoundation
import Combine
import Foundation
import Kithara
import os
import Testing

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Prepared restore matches the client AVQueuePlayer contract", .serialized, arguments: ["mp3", "flac", "m4a", "hls"])
    func preparedRestoreMatchesAVQueuePlayer(format: String) async throws {
        let url: URL
        if format == "hls" {
            url = try TestServerFixture.asset("hls/master.m3u8")
        } else {
            url = try TestServerFixture.signal("signal_\(format)_sine440_60s.\(format)")
        }
        let session = AVAudioSession.sharedInstance()
        try session.setCategory(.playback)
        try session.setActive(true)
        defer { try? session.setActive(false, options: .notifyOthersOnDeactivation) }
        let cache = FileManager.default.temporaryDirectory
            .appendingPathComponent("restore-parity-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: cache) }

        let asset = AVURLAsset(url: url)
        let (playable, duration, _, _, protected) = try await asset.load(
            .isPlayable, .duration, .tracks, .providesPreciseDurationAndTiming, .hasProtectedContent
        )
        try #require(playable && duration.seconds.isFinite && duration.seconds > 5)
        let item = KitharaPlayerItem(url: url.absoluteString)
        let loaded = await item.load()
        #expect(loaded.isPlayable == playable)
        #expect(loaded.hasProtectedContent == protected)
        #expect(abs(item.durationSec - duration.seconds) <= 0.1)
        try #require(loaded.isPlayable)
        #expect(!item.isLiveStream)

        let reference = AVQueuePlayer()
        reference.actionAtItemEnd = .none
        reference.automaticallyWaitsToMinimizeStalling = false
        reference.allowsExternalPlayback = false
        reference.isMuted = true
        let referenceItem = AVPlayerItem(asset: asset, automaticallyLoadedAssetKeys: ["duration"])
        if format == "hls" {
            referenceItem.startsOnFirstEligibleVariant = false
            referenceItem.variantPreferences = .scalabilityToLosslessAudio
        }
        reference.insert(referenceItem, after: nil)
        defer { reference.pause(); reference.removeAllItems() }

        let saved: Double = 4
        let tolerance: Double = 1
        let referenceSeeks = OSAllocatedUnfairLock(initialState: [Bool]())
        let seekTolerance = CMTime(seconds: tolerance, preferredTimescale: 1_000_000_000)
        reference.seek(
            to: CMTime(seconds: saved, preferredTimescale: 1_000_000_000),
            toleranceBefore: seekTolerance,
            toleranceAfter: seekTolerance
        ) { finished in
            referenceSeeks.withLock { $0.append(finished) }
        }
        try #require(await contractFact { !referenceSeeks.withLock { $0.isEmpty } })
        #expect(referenceSeeks.withLock { $0 } == [true])
        #expect(reference.rate == 0)
        #expect(abs(reference.currentTime().seconds - saved) <= tolerance)
        try #require(await contractFact {
            let position = reference.currentTime().seconds
            return referenceItem.status == .readyToPlay && referenceItem.loadedTimeRanges.contains {
                let range = $0.timeRangeValue
                return range.start.seconds <= position && position < range.start.seconds + range.duration.seconds
            }
        }, "AV reference must be ready and buffered at the restored position")
        let referenceBeforePlay = reference.currentTime().seconds
        reference.play()
        let referenceFloor = PlaybackFloor()
        let referenceAdvanced = await contractFact {
            referenceFloor.record(reference.currentTime().seconds)
            return reference.currentTime().seconds > referenceBeforePlay + 0.25 && reference.rate > 0
        }
        let referenceErrors = referenceItem.errorLog()?.events.map {
            "\($0.errorDomain):\($0.errorStatusCode):\($0.errorComment ?? "")"
        } ?? []
        try #require(referenceAdvanced, "AV time=\(reference.currentTime().seconds), beforePlay=\(referenceBeforePlay), rate=\(reference.rate), status=\(referenceItem.status.rawValue), current=\(reference.currentItem === referenceItem), duration=\(referenceItem.duration.seconds), control=\(reference.timeControlStatus.rawValue), ranges=\(referenceItem.loadedTimeRanges), error=\(String(describing: referenceItem.error)), log=\(referenceErrors)")
        let referenceStart = try #require(referenceFloor.value)
        let referenceRate = reference.rate
        #expect(referenceRate > 0)
        #expect(referenceStart >= saved - tolerance)
        #expect(reference.currentItem === referenceItem)
        reference.pause()
        reference.removeAllItems()

        let player = KitharaPlayer(config: .init(store: AssetStore(root: cache.path)))
        player.isMuted = true
        let readiness = OSAllocatedUnfairLock(initialState: (ready: false, ranges: [ItemLoadedRange]()))
        let readyObservation = item.readyToPlay.receive(on: DispatchQueue.main)
            .sink { readiness.withLock { $0.ready = true } }
        let rangesObservation = item.loadedRanges.receive(on: DispatchQueue.main).sink { ranges in
            readiness.withLock { $0.ranges = ranges }
        }
        defer { readyObservation.cancel(); rangesObservation.cancel() }
        try player.insert(item)
        defer { player.pause(); player.removeAllItems() }
        let playerSeeks = OSAllocatedUnfairLock(initialState: [Bool]())
        player.seek(to: saved, tolerance: tolerance) { finished in
            playerSeeks.withLock { $0.append(finished) }
        }
        try #require(await contractFact { !playerSeeks.withLock { $0.isEmpty } })
        #expect(playerSeeks.withLock { $0 } == [true])
        #expect(player.currentRate == 0)
        #expect(abs(player.currentTime - saved) <= tolerance)
        try #require(await contractFact {
            let position = player.currentTime
            return readiness.withLock { state in
                state.ready && state.ranges.contains {
                    $0.start <= position && position < $0.start + $0.duration
                }
            }
        }, "SDK must be ready and buffered at the restored position")
        let playerBeforePlay = player.currentTime
        let playerTrace = PlaybackTrace()
        let playerObservation = playerTrace.observe(player)
        defer { playerObservation.cancel() }
        player.play()
        try #require(await contractFact {
            player.currentTime > playerBeforePlay + 0.25 && player.currentRate > 0
        }, "SDK time=\(player.currentTime), beforePlay=\(playerBeforePlay), rate=\(player.currentRate), status=\(player.status), duration=\(item.durationSec), seeks=\(playerSeeks.withLock { $0 })")
        let playerPositions = playerTrace.positions
        try #require(!playerPositions.isEmpty, "the SDK published no playback position after play")
        #expect(!playerPositions.contains(0), "a published position reset to zero: \(playerPositions)")
        #expect(
            playerPositions.allSatisfy { $0 >= saved - tolerance },
            "a published position fell below the restored one: \(playerPositions)"
        )
        #expect(player.currentRate > 0)
        #expect(referenceRate == player.currentRate)
        #expect(player.currentAudioItem === item)
        #expect(referenceSeeks.withLock { $0 } == [true])
        #expect(playerSeeks.withLock { $0 } == [true])
    }

    @Test("A restored position survives into playback in a new player")
    func savedPositionStartsNewPlayer() async throws {
        let cacheURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("saved-position-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(
            at: cacheURL,
            withIntermediateDirectories: true
        )

        let audioSession = AVAudioSession.sharedInstance()
        try audioSession.setCategory(.playback)
        try audioSession.setActive(true)
        defer {
            try? audioSession.setActive(false, options: .notifyOthersOnDeactivation)
            try? FileManager.default.removeItem(at: cacheURL)
        }

        let fixtureURL = try TestServerFixture.signal("signal_mp3_track_sine440_187s.mp3")
            .absoluteString
        let savedPosition = try await captureSavedPosition(
            fixtureURL: fixtureURL,
            cacheURL: cacheURL
        )
        try #require(
            savedPosition >= 4,
            "precondition: the first player reached only \(savedPosition)s"
        )

        try await playFromRestoredPosition(
            fixtureURL: fixtureURL,
            cacheURL: cacheURL,
            savedPosition: savedPosition
        )
    }

    private func captureSavedPosition(
        fixtureURL: String,
        cacheURL: URL
    ) async throws -> TimeInterval {
        let player = KitharaPlayer(
            config: .init(store: AssetStore(root: cacheURL.path))
        )
        player.isMuted = true
        let item = KitharaPlayerItem(url: fixtureURL)
        defer {
            player.stop()
        }

        let source = try #require(URL(string: fixtureURL))
        let reference = AVURLAsset(url: source)
        let (playable, duration, protected) = try await reference.load(
            .isPlayable, .duration, .hasProtectedContent
        )
        let seconds = duration.seconds
        try #require(playable && seconds.isFinite && seconds > 4)
        let loaded = await item.load()
        #expect(loaded.hasProtectedContent == protected)
        #expect(abs(item.durationSec - seconds) <= 0.1)
        try #require(loaded.isPlayable && item.durationSec > 4)
        try player.insert(item)
        player.play()
        try await waitForSavedPositionFact("the first player to reach a savable position") {
            player.currentTime >= 4
        }
        player.pause()
        return player.currentTime
    }

    /// Replays the app relaunch sequence: seed the queue, pass the stored
    /// position before playback, then press play. `insert` announces the item
    /// as current right away, which triggers restoring the stored position.
    private func playFromRestoredPosition(
        fixtureURL: String,
        cacheURL: URL,
        savedPosition: TimeInterval
    ) async throws {
        let player = KitharaPlayer(
            config: .init(store: AssetStore(root: cacheURL.path))
        )
        player.isMuted = true
        let item = KitharaPlayerItem(url: fixtureURL)
        defer {
            player.stop()
        }

        let loaded = await item.load()
        try #require(loaded.isPlayable && item.durationSec > savedPosition)
        try player.insert(item)
        let accepted = await withCheckedContinuation { continuation in
            player.seek(to: savedPosition, tolerance: nil) { finished in
                continuation.resume(returning: finished)
            }
        }

        let trace = PlaybackTrace()
        let observation = trace.observe(player)
        defer { observation.cancel() }
        player.play()

        try await waitForSavedPositionFact("playback to advance past the restored position") {
            player.currentTime >= savedPosition + 2
        }

        let positions = trace.positions
        try #require(
            !positions.isEmpty,
            "the replacement player never published a playing position"
        )
        #expect(!positions.contains(0), "a published position reset to zero: \(positions)")
        #expect(
            positions.allSatisfy { $0 >= savedPosition - 1 },
            """
            playback published positions below \(savedPosition)s; the restore seek \
            reported accepted=\(accepted): \(positions)
            """
        )
    }

    private func waitForSavedPositionFact(
        _ description: String,
        condition: () -> Bool
    ) async throws {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: .seconds(45))
        while !condition() {
            guard clock.now < deadline else {
                throw SavedPositionTimeout(description)
            }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
    }
}

/// Lowest position the player ever reported while it was playing. A player
/// that honours the restored position never reports anything below it; one
/// that dropped the position walks up from the head of the track.
private final class PlaybackFloor: @unchecked Sendable {
    private let lock = NSLock()
    private var lowest: TimeInterval?

    var value: TimeInterval? {
        lock.lock()
        defer { lock.unlock() }
        return lowest
    }

    func record(_ position: TimeInterval) {
        guard position > 0 else { return }
        lock.lock()
        defer { lock.unlock() }
        lowest = min(lowest ?? position, position)
    }
}

/// Every position the player published since the trace was attached, zero
/// included, in delivery order. Polling can miss a brief reset; a publisher
/// subscription cannot.
private final class PlaybackTrace: @unchecked Sendable {
    private let lock = NSLock()
    private var observed = [TimeInterval]()

    var positions: [TimeInterval] {
        lock.lock()
        defer { lock.unlock() }
        return observed
    }

    func observe(_ player: KitharaPlayer) -> AnyCancellable {
        player.currentTimePublisher.sink { [self] position in
            record(position)
        }
    }

    func record(_ position: TimeInterval) {
        lock.lock()
        defer { lock.unlock() }
        observed.append(position)
    }
}

private struct SavedPositionTimeout: Error, CustomStringConvertible {
    let description: String

    init(_ fact: String) {
        description = "Timed out waiting for \(fact)"
    }
}
