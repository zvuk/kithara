import AVFoundation
import Combine
import Foundation
import KitharaFFI
import Testing
@testable import Kithara

@Suite("KitharaPlayerItem", .serialized)
struct KitharaPlayerItemTests {

    init() throws {
        try setHostOutput(.null)
    }

    @Test("init sets default audioId and url")
    func initSetsIdAndUrl() {
        let urlString = "https://example.com/song.mp3"
        let item = KitharaPlayerItem(url: urlString)
        #expect(item.audioId >= 0)
        #expect(item.id == item.uuid)
        #expect(item.url == URL(string: urlString))
    }

    @Test("init surfaces caller audioId")
    func initSurfacesCallerAudioId() {
        let item = KitharaPlayerItem(url: "https://example.com/song.mp3", audioId: 42)
        #expect(item.audioId == 42)
    }

    @Test("init surfaces caller uuid")
    func initSurfacesCallerUuid() {
        let item = KitharaPlayerItem(url: "https://example.com/song.mp3", uuid: 123_456)
        #expect(item.uuid == 123_456)
        #expect(item.id == 123_456)
    }

    @Test("preferred bitrate frozen at construction defaults to zero")
    func preferredBitrateDefaults() {
        let item = KitharaPlayerItem(url: "https://example.com/song.mp3")
        #expect(item.preferredPeakBitrate == 0)
        #expect(item.preferredPeakBitrateForExpensiveNetworks == 0)
    }

    @Test("preferred bitrate from constructor is surfaced")
    func preferredBitrateFromInit() {
        let item = KitharaPlayerItem(
            url: "https://example.com/song.mp3",
            preferredPeakBitrate: 128_000,
            preferredPeakBitrateForExpensiveNetworks: 96_000
        )
        #expect(item.preferredPeakBitrate == 128_000)
        #expect(item.preferredPeakBitrateForExpensiveNetworks == 96_000)
    }

    @Test("default audioId stays monotonic")
    func defaultAudioIdsAreMonotonic() {
        let a = KitharaPlayerItem(url: "https://example.com/a.mp3")
        let b = KitharaPlayerItem(url: "https://example.com/b.mp3")
        #expect(a.audioId < b.audioId)
    }

    @Test("two items with the same caller audioId get distinct uuid")
    func distinctIdentifiersForSameUrl() {
        let a = KitharaPlayerItem(url: "https://example.com/track.mp3", audioId: 7)
        let b = KitharaPlayerItem(url: "https://example.com/track.mp3", audioId: 7)
        #expect(a.audioId == b.audioId)
        #expect(a.uuid != b.uuid)
        #expect(a.id != b.id)
    }

    @Test("structured playback progress accepts HLS seek landing tolerance")
    func structuredProgressAcceptsSeekLandingTolerance() {
        let item = KitharaPlayerItem(url: "https://example.com/song.m3u8")
        let ranges = [ItemLoadedRange(start: 211.6, duration: 10)]
        let startTolerance: TimeInterval = 5

        #expect(item.isPlayable(
            progress: PlaybackProgress(value: 0.74, time: 208.3, duration: 283.16),
            ranges: ranges,
            startTolerance: startTolerance
        ))
        #expect(!item.isPlayable(
            progress: PlaybackProgress(value: 0.70, time: 205.0, duration: 283.16),
            ranges: ranges,
            startTolerance: startTolerance
        ))
    }

    @Test("structured playback progress keeps end progress playable with buffered ranges")
    func structuredProgressKeepsEndProgressPlayableWithRanges() {
        let item = KitharaPlayerItem(url: "https://example.com/song.mp3")
        let ranges = [ItemLoadedRange(start: 0, duration: 30)]

        #expect(item.isPlayable(
            progress: PlaybackProgress(value: 1, time: 45, duration: 45),
            ranges: ranges
        ))
        #expect(!item.isPlayable(
            progress: PlaybackProgress(value: 1, time: 45, duration: 45),
            ranges: []
        ))
    }

    @Test("playability accepts client-shaped progress and ranges")
    func playabilityAcceptsClientShapedProgressAndRanges() {
        let item = KitharaPlayerItem(url: "https://example.com/song.m3u8")
        let progress = ExternalProgress(value: 0.74, time: 208.3, duration: 283.16)
        let ranges = [ExternalRange(start: 211.6, duration: 10)]

        #expect(item.isPlayable(
            progress: progress,
            ranges: ranges,
            startTolerance: 5
        ))
    }

    @Test("load prepares valid metadata before insertion without announcing queue readiness")
    func loadPreparesMetadataBeforeInsertion() async throws {
        let source = try makeSilentWav()
        defer { try? FileManager.default.removeItem(at: source) }
        let item = KitharaPlayerItem(url: source.absoluteString)
        let ready = LockedValue(0)
        let subscription = item.readyToPlay.sink { ready.withLock { $0 += 1 } }
        defer { subscription.cancel() }

        let result = await item.load()

        #expect(result.isPlayable)
        #expect(!result.hasProtectedContent)
        #expect(abs(item.durationSec - 2) < 0.001)
        #expect(ready.withLock { $0 } == 0)
    }

    @Test("playable metadata accepts unknown CMTime durations", arguments: [
        CMTime.invalid, CMTime.positiveInfinity, CMTime.negativeInfinity,
        CMTime.indefinite, CMTime(seconds: -1, preferredTimescale: 1)
    ])
    func playableMetadataAcceptsUnknownDuration(duration: CMTime) throws {
        let item = KitharaPlayerItem(url: "https://example.com/song.mp3")
        let result = try item.prepareMetadata(playable: true, duration: duration, protected: false)
        #expect(result.isPlayable)
        #expect(item.durationSec == 0)
        #expect(item.isLiveStream == duration.isIndefinite)
    }

    @Test("wrapping an item cannot overwrite an observed failure with a stale snapshot")
    func wrappingItemPreservesNewerFailure() {
        let original = KitharaPlayerItem(url: "https://example.com/song.mp3")
        let inner = SnapshotRacingItem(unsafeFromHandle: original._inner.uniffiCloneHandle())
        let item = KitharaPlayerItem(inner: inner)
        let ready = LockedValue(0)
        let subscription = item.readyToPlay.sink { ready.withLock { $0 += 1 } }
        defer { subscription.cancel() }
        #expect(inner.deliveredFailure)
        #expect(ready.withLock { $0 } == 0)
    }

    @Test("load keeps its nonthrowing signature and reports invalid media")
    func loadReportsInvalidMedia() async throws {
        let source = FileManager.default.temporaryDirectory.appendingPathComponent("invalid-\(UUID().uuidString).mp3")
        try Data("not audio".utf8).write(to: source)
        defer { try? FileManager.default.removeItem(at: source) }
        let item = KitharaPlayerItem(url: source.absoluteString)
        let errors = LockedValue(0)
        let subscription = item.eventPublisher.sink {
            if case .error = $0 { errors.withLock { $0 += 1 } }
        }
        defer { subscription.cancel() }

        let result = await item.load()

        #expect(!result.isPlayable)
        #expect(errors.withLock { $0 } == 1)
    }

    @Test("pending item replays empty loadedRanges and stays silent on readyToPlay")
    func pendingItemReplaysEmptyRangesAndStaysSilentOnReadyToPlay() {
        let item = KitharaPlayerItem(url: "https://example.com/song.mp3")
        let readyCount = LockedValue(0)
        let observedRanges = LockedValue<[[ItemLoadedRange]]>([])

        let readyCancellable = item.readyToPlay.sink {
            readyCount.withLock { $0 += 1 }
        }
        let rangesCancellable = item.loadedRanges.sink { ranges in
            observedRanges.withLock { $0.append(ranges) }
        }

        #expect(readyCount.withLock { $0 } == 0)
        #expect(observedRanges.withLock { $0 } == [[]])
        _ = readyCancellable
        _ = rangesCancellable
    }

    @Test("late readyToPlay and loadedRanges subscribers receive current state")
    func lateSubscribersReceiveCurrentReadyToPlayAndLoadedRanges() async throws {
        let player = KitharaPlayer()
        let fixtureURL = try makeSilentWav()
        defer {
            player.stop()
            try? FileManager.default.removeItem(at: fixtureURL)
        }
        let item = KitharaPlayerItem(url: fixtureURL.absoluteString)

        let earlyReadyCount = LockedValue(0)
        let earlyRanges = LockedValue<[[ItemLoadedRange]]>([])
        let earlyReadyCancellable = item.readyToPlay.sink {
            earlyReadyCount.withLock { $0 += 1 }
        }
        let earlyRangesCancellable = item.loadedRanges.sink { ranges in
            earlyRanges.withLock { $0.append(ranges) }
        }
        #expect(earlyReadyCount.withLock { $0 } == 0)
        #expect(earlyRanges.withLock { $0 } == [[]])

        try player.insert(item)
        player.play()

        try await waitUntil("item becomes readyToPlay with non-empty loadedRanges") {
            earlyReadyCount.withLock { $0 } >= 1
                && !(earlyRanges.withLock { $0.last } ?? []).isEmpty
        }

        let latestEarlyRanges = earlyRanges.withLock { $0.last } ?? []

        let lateReadyCount = LockedValue(0)
        let secondLateReadyCount = LockedValue(0)
        let lateRanges = LockedValue<[[ItemLoadedRange]]>([])

        let lateReadyCancellable = item.readyToPlay.sink {
            lateReadyCount.withLock { $0 += 1 }
        }
        let secondLateReadyCancellable = item.readyToPlay.sink {
            secondLateReadyCount.withLock { $0 += 1 }
        }
        let lateRangesCancellable = item.loadedRanges.sink { ranges in
            lateRanges.withLock { $0.append(ranges) }
        }

        #expect(lateReadyCount.withLock { $0 } == 1)
        #expect(secondLateReadyCount.withLock { $0 } == 1)
        #expect(lateRanges.withLock { $0 }.count == 1)
        #expect(lateRanges.withLock { $0 }.first == latestEarlyRanges)
        #expect(!(lateRanges.withLock { $0 }.first ?? []).isEmpty)

        _ = earlyReadyCancellable
        _ = earlyRangesCancellable
        _ = lateReadyCancellable
        _ = secondLateReadyCancellable
        _ = lateRangesCancellable
    }

    private func waitUntil(
        _ description: String,
        condition: () -> Bool
    ) async throws {
        let deadline = ContinuousClock.now + .seconds(5)
        while ContinuousClock.now < deadline {
            if condition() { return }
            try await Task.sleep(for: .milliseconds(10))
        }
        Issue.record("timed out waiting for \(description)")
    }


}

private struct ExternalProgress: PlaybackProgressSource {
    let value: TimeInterval
    let time: TimeInterval
    let duration: TimeInterval
}

private struct ExternalRange: ItemLoadedRangeSource {
    let start: TimeInterval
    let duration: TimeInterval
}

private final class SnapshotRacingItem: AudioPlayerItem, @unchecked Sendable {
    private var observer: (any ItemObserver)?
    private(set) var deliveredFailure = false

    override func addObserver(observer: any ItemObserver) -> UInt64 {
        self.observer = observer
        return super.addObserver(observer: observer)
    }

    override func state() -> FfiItemState {
        let snapshot = super.state()
        guard let observer else { return snapshot }
        observer.onEvent(event: .statusChanged(status: .failed))
        deliveredFailure = true
        return FfiItemState(
            status: .readyToPlay, durationSeconds: snapshot.durationSeconds,
            error: snapshot.error, loadedRanges: snapshot.loadedRanges
        )
    }
}
