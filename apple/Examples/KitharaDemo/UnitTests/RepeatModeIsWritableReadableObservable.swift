import AVFAudio
import Combine
import Foundation
import Kithara
import Testing

extension IntegrationRegressionsIOS {
    @Test("Client repeats after natural EOF")
    func clientRepeatsAfterNaturalEOF() async throws {
        let audioSession = AVAudioSession.sharedInstance()
        try audioSession.setCategory(.playback)
        try audioSession.setActive(true)

        try await withPlaybackFixture(
            cacheName: "client-repeat",
            prepare: { fixture in
                let item = KitharaPlayerItem(
                    url: try TestServerFixture.signal("signal_wav_silence_1s.wav").absoluteString,
                    audioId: 420
                )
                let observation = RepeatTwoCycleObservation(expectedItemID: item.audioId)
                let cancellable = fixture.player.eventPublisher.sink { event in
                    observation.record(event)
                }
                return (item: item, observation: observation, cancellable: cancellable)
            },
            teardown: { _, _ in
                try? audioSession.setActive(false, options: .notifyOthersOnDeactivation)
            }
        ) { fixture, prepared in
            let (item, observation, cancellable) = prepared
            // The subscription ends first, ahead of the fixture's player stop
            // and audio-session deactivation, as when this scenario owned its
            // cleanup.
            defer { cancellable.cancel() }
            let player = fixture.player
            try player.insert(item)
            try player.selectItem(item)
            player.play()

            try await waitForFact(
                "the repeat fixture duration",
                timeout: .seconds(10),
                timeoutError: RepeatFactTimeout.init
            ) {
                (player.duration ?? 0) >= 0.9
            }
            let duration = try #require(
                player.duration,
                "precondition: the repeat fixture duration is unknown"
            )

            try await waitForFact(
                "first natural end and queue completion",
                timeout: .seconds(10),
                timeoutError: RepeatFactTimeout.init
            ) {
                let playback = observation.snapshot()
                return playback.naturalEndCount == 1 && playback.queueEndCount == 1
            }
            #expect(
                observation.snapshot().firstCycleMaximum
                    >= duration - RepeatTwoCycleObservation.positionTolerance
            )

            // The client decides to repeat only after the track has naturally ended.
            let didSeek = await withCheckedContinuation { continuation in
                player.seek(to: 0) { finished in
                    continuation.resume(returning: finished)
                }
            }
            try #require(didSeek, "client rewind was rejected")
            player.play()

            try await waitForFact(
                "second natural end and queue completion",
                timeout: .seconds(10),
                timeoutError: RepeatFactTimeout.init
            ) {
                let playback = observation.snapshot()
                return playback.naturalEndCount >= 2 && playback.queueEndCount >= 2
                    && player.currentAudioItem == nil
            }

            let playback = observation.snapshot()
            let nearEnd = duration - RepeatTwoCycleObservation.positionTolerance
            #expect(
                playback.naturalEndCount >= 2,
                "client repeat emitted fewer than two natural-end events: \(playback.naturalEndCount)"
            )
            #expect(
                playback.firstCycleMaximum >= nearEnd,
                "first cycle ended prematurely: max=\(playback.firstCycleMaximum), duration=\(duration)"
            )
            #expect(
                playback.wrappedAfterFirstEnd,
                "client repeat did not wrap the same item to the beginning after its first natural end"
            )
            #expect(
                playback.secondCycleMaximum >= nearEnd,
                "second cycle ended prematurely: max=\(playback.secondCycleMaximum), duration=\(duration)"
            )
            #expect(!playback.sawDifferentItem)
            #expect(playback.queueEndCount == 2)
            // The owner retires audible current; the occurrence stays available for client repeat.
            #expect(player.currentAudioItem == nil)
            #expect(player.items().contains { $0 === item })
        }
    }
}

private final class RepeatTwoCycleObservation: @unchecked Sendable {
    static let positionTolerance: TimeInterval = 0.25

    private let expectedItemID: TrackId
    private let lock = NSLock()
    private var naturalEndCount = 0
    private var firstCycleMaximum: TimeInterval = 0
    private var secondCycleMaximum: TimeInterval = 0
    private var wrappedAfterFirstEnd = false
    private var sawDifferentItem = false
    private var queueEndCount = 0

    init(expectedItemID: TrackId) {
        self.expectedItemID = expectedItemID
    }

    func record(_ event: PlayerEvent) {
        lock.lock()
        defer { lock.unlock() }

        switch event {
        case .timeChanged(let seconds) where seconds.isFinite:
            if naturalEndCount == 0 {
                firstCycleMaximum = max(firstCycleMaximum, seconds)
            } else if naturalEndCount == 1 {
                if !wrappedAfterFirstEnd, seconds <= Self.positionTolerance {
                    wrappedAfterFirstEnd = true
                }
                if wrappedAfterFirstEnd {
                    secondCycleMaximum = max(secondCycleMaximum, seconds)
                }
            }
        case .itemDidPlayToEnd:
            naturalEndCount += 1
        case .currentItemChanged(let itemID):
            if let itemID {
                if itemID != expectedItemID {
                    sawDifferentItem = true
                }
            }
        case .queueEnded:
            queueEndCount += 1
        default:
            break
        }
    }

    func snapshot() -> RepeatTwoCycleSnapshot {
        lock.lock()
        defer { lock.unlock() }
        return RepeatTwoCycleSnapshot(
            naturalEndCount: naturalEndCount,
            firstCycleMaximum: firstCycleMaximum,
            secondCycleMaximum: secondCycleMaximum,
            wrappedAfterFirstEnd: wrappedAfterFirstEnd,
            sawDifferentItem: sawDifferentItem,
            queueEndCount: queueEndCount
        )
    }
}

private struct RepeatTwoCycleSnapshot {
    let naturalEndCount: Int
    let firstCycleMaximum: TimeInterval
    let secondCycleMaximum: TimeInterval
    let wrappedAfterFirstEnd: Bool
    let sawDifferentItem: Bool
    let queueEndCount: Int
}

private struct RepeatFactTimeout: Error, CustomStringConvertible {
    let description: String

    init(_ description: String) {
        self.description = "Timed out waiting for \(description)"
    }
}
