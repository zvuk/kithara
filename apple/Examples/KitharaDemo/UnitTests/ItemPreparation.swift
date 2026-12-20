import AVFoundation
import Combine
import Foundation
import Testing
@testable import Kithara

extension IntegrationRegressionsIOS {
    @MainActor
    @Test("Pre-insert live metadata matches the client AV contract")
    func preInsertLiveMetadataMatchesAsset() async throws {
        let session = AVAudioSession.sharedInstance()
        try session.setCategory(.playback)
        try session.setActive(true)
        defer { try? session.setActive(false, options: .notifyOthersOnDeactivation) }
        let source = try await TestServerFixture.pacedHlsMasterURL(
            chunk: 64 * 1024, delayMilliseconds: 0, live: true
        )
        let asset = AVURLAsset(url: source)
        let reference = AVPlayerItem(asset: asset, automaticallyLoadedAssetKeys: ["duration"])
        reference.startsOnFirstEligibleVariant = false
        reference.variantPreferences = .scalabilityToLosslessAudio
        let (playable, duration, _, _, protected) = try await asset.load(
            .isPlayable, .duration, .tracks, .providesPreciseDurationAndTiming, .hasProtectedContent
        )
        try #require(playable && duration == .indefinite)
        let referenceDuration = duration.seconds.isNaN ? reference.duration.seconds : duration.seconds
        let item = KitharaPlayerItem(url: source.absoluteString)
        let loaded = await item.load()
        #expect(loaded.isPlayable == playable)
        #expect(loaded.hasProtectedContent == protected)
        #expect(item.isLiveStream == (duration == .indefinite))
        #expect(referenceDuration.isNaN ? item.durationSec == 0 : abs(item.durationSec - referenceDuration) <= 1.0 / 44_100)
        #expect(item.isPlayable(
            progress: PlaybackProgress(value: 0, time: 0, duration: referenceDuration),
            ranges: [],
            startTolerance: 5
        ))
        #expect(item._inner.state().status == .unknown)

        let referencePlayer = AVQueuePlayer()
        referencePlayer.actionAtItemEnd = .none
        referencePlayer.automaticallyWaitsToMinimizeStalling = false
        referencePlayer.allowsExternalPlayback = false
        referencePlayer.isMuted = true
        referencePlayer.insert(reference, after: nil)
        defer { referencePlayer.pause(); referencePlayer.removeAllItems() }
        try #require(await contractFact {
            reference.status == .readyToPlay && reference.loadedTimeRanges.contains {
                $0.timeRangeValue.duration.seconds > 0
            }
        })
        referencePlayer.play()
        try #require(await contractFact { referencePlayer.currentTime().seconds > 0 })
        let referenceStart = referencePlayer.currentTime().seconds
        try #require(await contractFact { referencePlayer.currentTime().seconds > referenceStart + 0.25 })
        let playingReferenceDuration = duration.seconds.isNaN ? reference.duration.seconds : duration.seconds
        referencePlayer.pause()
        referencePlayer.removeAllItems()

        let player = KitharaPlayer()
        player.isMuted = true
        try player.insert(item)
        defer { player.stop() }
        player.play()
        try #require(await contractFact { player.currentTime > 0.25 })
        #expect(item.isLiveStream)
        if playingReferenceDuration.isNaN {
            #expect(item.durationSec == 0)
        } else {
            #expect(abs(item.durationSec - playingReferenceDuration) <= 1.0 / 44_100)
        }
        #expect(item.isPlayable(
            progress: PlaybackProgress(value: 0, time: player.currentTime, duration: playingReferenceDuration),
            ranges: [],
            startTolerance: 5
        ))
    }

    @Test("Pre-insert HLS metadata matches AVAsset", arguments: ["hls/master.m3u8", "drm/master.m3u8"])
    func preInsertHlsMetadataMatchesAsset(path: String) async throws {
        let source = try TestServerFixture.asset(path)
        let reference = AVURLAsset(url: source)
        let (playable, duration, protected) = try await reference.load(
            .isPlayable, .duration, .hasProtectedContent
        )
        try #require(playable && duration.seconds.isFinite && duration.seconds > 0)
        let item = KitharaPlayerItem(url: source.absoluteString)
        let observation = ItemPreparationObservation()
        let subscription = item.eventPublisher.sink { observation.record($0) }
        defer { subscription.cancel() }
        for _ in 0..<2 {
            let loaded = await item.load()
            #expect(loaded.isPlayable == playable)
            #expect(loaded.hasProtectedContent == protected)
            #expect(abs(item.durationSec - duration.seconds) <= 0.1)
            #expect(item._inner.state().status == .unknown)
        }
        let events = observation.events
        #expect(events.allSatisfy { event in
            if case .durationChanged = event { return true }
            return false
        }, "preparation must not announce queue readiness or errors: \(events)")
        #expect(events.count <= 1, "repeated load must not emit duplicate duration changes: \(events)")
    }

    @Test("Metadata failure returns unplayable without emitting an item error")
    func metadataFailureReturnsUnplayableWithoutEmittingError() async throws {
        let fixture = try await TestServerFixture.registerBehavior(
            .init(content: .status(code: 404), delivery: .normal)
        )
        let source = fixture.childURL("missing.mp3?token=private-test-value")
        let item = KitharaPlayerItem(url: source.absoluteString)
        let observation = ItemPreparationObservation()
        let subscription = item.eventPublisher.sink { observation.record($0) }
        defer { subscription.cancel() }
        let loaded = await item.load()
        #expect(!loaded.isPlayable)
        #expect(item.durationSec == 0)
        #expect(item._inner.state().status == .unknown)
        #expect(item._inner.state().failure == nil)
        #expect(observation.events.isEmpty)
    }
}

private final class ItemPreparationObservation: @unchecked Sendable {
    private let lock = NSLock()
    private var recorded: [ItemEvent] = []

    var events: [ItemEvent] { lock.withLock { recorded } }

    func record(_ event: ItemEvent) {
        lock.withLock { recorded.append(event) }
    }
}
