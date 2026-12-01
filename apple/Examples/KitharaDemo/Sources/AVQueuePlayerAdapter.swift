@preconcurrency import AVFoundation
import Combine
import Foundation
import Kithara
import RxSwift

@MainActor
final class AVQueuePlayerAdapter: AudioPlayerProtocol {
    private let native = AVQueuePlayer()
    private var known: [ObjectIdentifier: AVAudioItem] = [:]
    private let current = CurrentValueSubject<(any AudioPlayerItemProtocol)?, Never>(nil)
    private let events = PassthroughSubject<PlayerEvent, Never>()
    private let failures = PassthroughSubject<PlayerFailure, Never>()
    private var observations: [NSKeyValueObservation] = []
    private var itemSubscriptions: [Int64: AnyCancellable] = [:]
    private var timeObserver: Any?
    private var pendingSeek: (id: UUID, completion: (Bool) -> Void)?
    private var peakBitrate: Double = 0
    private var expensiveBitrate: Double = 0
    var playingRate: Float = 1 {
        didSet {
            guard playingRate.isFinite, playingRate > 0 else { playingRate = oldValue; return }
            if native.rate > 0 { native.rate = playingRate }
        }
    }
    var volume: Float { get { native.volume } set { native.volume = min(1, max(0, newValue)) } }
    var currentTime: Double { currentAudioItem == nil ? 0 : max(0, native.currentTime().seconds) }
    var currentAudioItem: (any AudioPlayerItemProtocol)? { native.currentItem.flatMap { known[ObjectIdentifier($0)] } }
    var eventPublisher: AnyPublisher<PlayerEvent, Never> { events.eraseToAnyPublisher() }
    var rxCurrentAudioItem: Observable<(any AudioPlayerItemProtocol)?> { current.eraseToAnyPublisher().demoObservable() }
    var rxRate: Observable<Float> {
        eventPublisher.demoObservable().compactMap { if case .rateChanged(let rate) = $0 { return rate }; return nil }.startWith(native.rate)
    }
    var rxError: Observable<PlayerFailure> { failures.eraseToAnyPublisher().demoObservable() }

    init() {
        native.actionAtItemEnd = .advance
        observations = [
            native.observe(\.currentItem, options: [.initial, .new]) { [weak self] _, _ in
                Task { @MainActor in self?.currentChanged() }
            },
            native.observe(\.rate, options: [.new]) { [weak self] _, _ in
                Task { @MainActor in guard let self else { return }; self.events.send(.rateChanged(rate: self.native.rate)) }
            },
        ]
        timeObserver = native.addPeriodicTimeObserver(forInterval: CMTime(seconds: 0.1, preferredTimescale: 600), queue: .main) { [weak self] _ in
            Task { @MainActor in guard let self else { return }; self.events.send(.timeChanged(seconds: self.currentTime)) }
        }
    }
    isolated deinit { if let timeObserver { native.removeTimeObserver(timeObserver) } }
    private func currentChanged() {
        cancelSeek()
        let item = currentAudioItem
        events.send(.currentItemChanged(itemId: item?.audioId))
        if item == nil || (item?.durationSec ?? 0) > 0 || item?.isLiveStream == true { current.send(item) }
        if native.items().isEmpty { events.send(.queueEnded) }
    }
    private func fail(_ message: String, item: (any AudioPlayerItemProtocol)? = nil) {
        failures.send(PlayerFailure(audioId: item?.audioId ?? currentAudioItem?.audioId, message: message))
        events.send(.error(message))
    }
    func items() -> [any AudioPlayerItemProtocol] { native.items().compactMap { known[ObjectIdentifier($0)] } }
    func insert(_ item: any AudioPlayerItemProtocol, after: (any AudioPlayerItemProtocol)?) {
        guard let nativeItem = item as? AVAudioItem, after == nil || after is AVAudioItem else {
            fail("The item belongs to another player backend", item: item)
            return
        }
        let item = nativeItem
        let predecessor = (after as? AVAudioItem)?.native
        guard native.canInsert(item.native, after: predecessor) else { fail("AVPlayer refused this queue insertion", item: item); return }
        known[ObjectIdentifier(item.native)] = item
        item.native.preferredPeakBitRate = peakBitrate
        item.native.preferredPeakBitRateForExpensiveNetworks = expensiveBitrate
        itemSubscriptions[item.uuid] = item.eventPublisher.sink { [weak self, weak item] event in
            guard let self, let item else { return }
            if case .error(let message) = event { self.fail(message, item: item) }
            guard self.currentAudioItem?.uuid == item.uuid else { return }
            if case .durationChanged(let seconds) = event {
                self.current.send(item)
                self.events.send(.durationChanged(seconds: seconds))
            }
            if case .statusChanged(.readyToPlay) = event {
                self.current.send(item)
                self.events.send(.statusChanged(status: .readyToPlay))
            }
        }
        if let predecessor {
            native.insert(item.native, after: predecessor)
        } else {
            // AVQueuePlayer uses nil for append; this contract inserts at the head.
            let following = native.items()
            let wasPlaying = native.rate > 0
            if !following.isEmpty { cancelSeek(); native.removeAllItems() }
            native.insert(item.native, after: nil)
            var previous = item.native
            for queued in following {
                native.insert(queued, after: previous)
                previous = queued
            }
            if wasPlaying { play() }
        }
    }
    func remove(_ item: any AudioPlayerItemProtocol) {
        guard let item = item as? AVAudioItem else { return }
        if currentAudioItem?.uuid == item.uuid { cancelSeek() }
        native.remove(item.native)
        known[ObjectIdentifier(item.native)] = nil
        itemSubscriptions[item.uuid] = nil
    }
    func advanceToNextItem() { cancelSeek(); native.advanceToNextItem() }
    func removeAllItems() {
        cancelSeek()
        native.removeAllItems()
        known.removeAll()
        itemSubscriptions.removeAll()
        current.send(nil)
    }
    func play() { native.playImmediately(atRate: playingRate) }
    func pause() { native.pause() }
    func stop() { pause(); removeAllItems() }
    private func cancelSeek() {
        let completion = pendingSeek?.completion
        pendingSeek = nil
        native.currentItem?.cancelPendingSeeks()
        completion?(false)
    }
    func seek(to: Double, tolerance: Double?, completionHandler: @escaping (Bool) -> Void) {
        cancelSeek()
        guard to.isFinite, to >= 0, native.currentItem != nil else { completionHandler(false); return }
        let id = UUID()
        pendingSeek = (id, completionHandler)
        let tolerance = CMTime(seconds: max(0, tolerance ?? 0), preferredTimescale: 600)
        native.seek(to: CMTime(seconds: to, preferredTimescale: 600), toleranceBefore: tolerance, toleranceAfter: tolerance) { [weak self] finished in
            Task { @MainActor in
                guard let self, self.pendingSeek?.id == id else { return }
                let completion = self.pendingSeek?.completion
                self.pendingSeek = nil
                completion?(finished)
            }
        }
    }
    func updatePeakBitrate(wifi: Double, cellular: Double) {
        peakBitrate = max(0, wifi)
        expensiveBitrate = max(0, cellular)
        for item in native.items() {
            item.preferredPeakBitRate = peakBitrate
            item.preferredPeakBitRateForExpensiveNetworks = expensiveBitrate
        }
    }
    func setupNetwork(authToken: String) {
        if !authToken.isEmpty { fail("Authenticated requests require the Kithara backend") }
    }
    func setupHlsAes(keyDecryptor: @escaping (Data, String) -> Data?) {
        fail("Custom HLS key decryption requires the Kithara backend")
    }
    var canSeek: Bool {
        guard let item = native.currentItem else { return false }
        return item.duration.seconds.isFinite || !item.seekableTimeRanges.isEmpty
    }
}
