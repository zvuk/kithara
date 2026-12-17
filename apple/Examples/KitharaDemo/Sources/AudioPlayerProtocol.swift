import Combine
import Foundation
import Kithara
import RxSwift

struct PlayerFailure: Error, Equatable, Sendable {
    let audioId: TrackId?
    let message: String
}

enum AudioPlayer {
    struct ItemLoadResult: Sendable {
        let hasProtectedContent: Bool
        let isPlayable: Bool
    }
    typealias ItemLoadedRange = Kithara.ItemLoadedRange
}

@MainActor
protocol AudioPlayerProtocol: AnyObject {
    var rxCurrentAudioItem: Observable<(any AudioPlayerItemProtocol)?> { get }
    var rxRate: Observable<Float> { get }
    var rxError: Observable<PlayerFailure> { get }
    var currentAudioItem: (any AudioPlayerItemProtocol)? { get }
    var playingRate: Float { get set }
    var volume: Float { get set }
    var currentTime: Double { get }
    func items() -> [any AudioPlayerItemProtocol]
    func insert(_ item: any AudioPlayerItemProtocol, after: (any AudioPlayerItemProtocol)?)
    func remove(_ item: any AudioPlayerItemProtocol)
    func advanceToNextItem()
    func removeAllItems()
    func play()
    func pause()
    /// Pause and clear the playback queue without changing playingRate.
    func stop()
    func seek(to: Double, tolerance: Double?, completionHandler: @escaping (Bool) -> Void)
    func updatePeakBitrate(wifi: Double, cellular: Double)
    func setupNetwork(authToken: String)
    func setupHlsAes(keyDecryptor: @escaping (Data, String) -> Data?)
    var eventPublisher: AnyPublisher<PlayerEvent, Never> { get }
}

@MainActor
protocol AudioPlayerItemProtocol: AnyObject {
    var rxBufferLoadedRanges: Observable<[AudioPlayer.ItemLoadedRange]> { get }
    var rxReadyToPlay: Observable<Void> { get }
    var rxDidReachEnd: Observable<Void> { get }
    var rxDidStall: Observable<Void> { get }
    var rxBitrate: Observable<Int32> { get }
    var rxError: Observable<any Error> { get }
    var durationSec: Double { get }
    var url: URL { get }
    var audioId: TrackId { get }
    var uuid: Int64 { get }
    var isLiveStream: Bool { get }
    func load() -> Observable<AudioPlayer.ItemLoadResult>
    func isPlayable(progress: PlaybackProgress, and ranges: [AudioPlayer.ItemLoadedRange]) -> Bool
    var eventPublisher: AnyPublisher<ItemEvent, Never> { get }
}

extension AudioPlayerItemProtocol {
    var rxBufferLoadedRanges: Observable<[ItemLoadedRange]> {
        eventPublisher.demoObservable().compactMap {
            guard case .loadedRangesChanged(let ranges) = $0 else { return nil }
            return ranges.map { ItemLoadedRange(start: $0.startSeconds, duration: $0.durationSeconds) }
        }
    }
    var rxReadyToPlay: Observable<Void> {
        eventPublisher.demoObservable().compactMap {
            guard case .statusChanged(.readyToPlay) = $0 else { return nil }
            return ()
        }
    }
    var rxDidReachEnd: Observable<Void> {
        eventPublisher.demoObservable().compactMap { if case .didReachEnd = $0 { return () }; return nil }
    }
    var rxDidStall: Observable<Void> {
        eventPublisher.demoObservable().compactMap { if case .didStall = $0 { return () }; return nil }
    }
    var rxBitrate: Observable<Int32> {
        eventPublisher.demoObservable().compactMap {
            guard case .variantApplied(let variant) = $0 else { return nil }
            return Int32(clamping: variant.bandwidthBps)
        }
    }
    var rxError: Observable<any Error> {
        let id = audioId
        return eventPublisher.demoObservable().compactMap { event -> (any Error)? in
            guard case .error(let failure) = event else { return nil }
            return PlayerFailure(audioId: id, message: failure.detail)
        }
    }
    func isPlayable(progress: PlaybackProgress, and ranges: [ItemLoadedRange]) -> Bool {
        isLiveStream || (progress.value >= 1 && !ranges.isEmpty) || ranges.contains {
            $0.start <= progress.time && progress.time < $0.start + $0.duration
        }
    }
}

extension AnyPublisher where Failure == Never {
    func demoObservable() -> Observable<Output> {
        Observable.create { observer in
            let subscription = self.sink { observer.onNext($0) }
            return Disposables.create { subscription.cancel() }
        }
    }
}
