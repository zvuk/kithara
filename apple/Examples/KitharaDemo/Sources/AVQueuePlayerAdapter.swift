@preconcurrency import AVFoundation
import Combine
import Foundation
import Kithara
import RxSwift

@MainActor
final class AVQueuePlayerAdapter: AudioPlayerProtocol {
    private let native: AVQueuePlayer
    private var known: [ObjectIdentifier: AVAudioItem] = [:]
    // AVQueuePlayer cannot hold unselected occurrences before its current item.
    private var preceding: [AVAudioItem] = []
    private let current = CurrentValueSubject<(any AudioPlayerItemProtocol)?, Never>(nil)
    private let events = PassthroughSubject<PlayerEvent, Never>()
    private let failures = PassthroughSubject<PlayerFailure, Never>()
    private var observations: [NSKeyValueObservation] = []
    private var itemSubscriptions: [Int64: AnyCancellable] = [:]
    private var timeObservation: AnyCancellable?
    private var pendingSeek: (id: UUID, item: AVPlayerItem, completion: (Bool) -> Void)?
    private var peakBitrate: Double = 0
    private var expensiveBitrate: Double = 0
    var playingRate: Float = 1 {
        didSet {
            guard playingRate.isFinite, playingRate > 0 else { playingRate = oldValue; return }
            if native.rate > 0 { native.rate = playingRate }
        }
    }
    var volume: Float { get { native.volume } set { native.volume = min(1, max(0, newValue)) } }
    var currentTime: Double {
        guard currentAudioItem != nil else { return 0 }
        let seconds = native.currentTime().seconds
        return seconds.isFinite ? max(0, seconds) : 0
    }
    var currentAudioItem: (any AudioPlayerItemProtocol)? { native.currentItem.flatMap { known[ObjectIdentifier($0)] } }
    var eventPublisher: AnyPublisher<PlayerEvent, Never> { events.eraseToAnyPublisher() }
    var rxCurrentAudioItem: Observable<(any AudioPlayerItemProtocol)?> { current.eraseToAnyPublisher().demoObservable() }
    var rxRate: Observable<Float> {
        eventPublisher.demoObservable().compactMap { if case .rateChanged(let rate) = $0 { return rate }; return nil }.startWith(native.rate)
    }
    var rxError: Observable<PlayerFailure> { failures.eraseToAnyPublisher().demoObservable() }

    init(player: AVQueuePlayer) {
        native = player
        native.actionAtItemEnd = .advance
        observations = [
            native.observe(\.currentItem, options: [.initial, .new]) { [weak self] _, _ in
                Task { @MainActor in self?.currentChanged() }
            },
            native.observe(\.rate, options: [.new]) { [weak self] _, _ in
                Task { @MainActor in guard let self else { return }; self.events.send(.rateChanged(rate: self.native.rate)) }
            },
        ]
        timeObservation = Self.observeTime(player: player) { [weak self] _ in
            Task { @MainActor in guard let self else { return }; self.events.send(.timeChanged(seconds: self.currentTime)) }
        }
    }

    private nonisolated static func observeTime(
        player: AVQueuePlayer,
        onTime: @escaping @Sendable (CMTime) -> Void
    ) -> AnyCancellable {
        let token = player.addPeriodicTimeObserver(forInterval: CMTime(seconds: 0.1, preferredTimescale: 600), queue: .main, using: onTime)
        return AnyCancellable { player.removeTimeObserver(token) }
    }
    private func currentChanged() {
        let previous = current.value as? AVAudioItem
        if let pendingSeek, pendingSeek.item !== native.currentItem { cancelSeek() }
        let item = currentAudioItem
        if let previous, previous.hasReachedEnd { retireCompleted(previous) }
        events.send(.currentItemChanged(itemId: item?.audioId))
        if item == nil || (item?.durationSec ?? 0) > 0 || item?.isLiveStream == true { current.send(item) }
        if native.items().isEmpty && preceding.isEmpty { events.send(.queueEnded) }
    }
    private func fail(_ message: String, item: (any AudioPlayerItemProtocol)? = nil) {
        failures.send(PlayerFailure(audioId: item?.audioId ?? currentAudioItem?.audioId, message: message))
        events.send(.error(message))
    }
    private func retireCompleted(_ item: AVAudioItem) {
        guard item.native !== native.currentItem, item.hasReachedEnd else { return }
        known[ObjectIdentifier(item.native)] = nil
        itemSubscriptions[item.uuid] = nil
    }
    func items() -> [any AudioPlayerItemProtocol] { preceding + native.items().compactMap { known[ObjectIdentifier($0)] } }
    func insert(_ item: any AudioPlayerItemProtocol, after: (any AudioPlayerItemProtocol)?) {
        guard let nativeItem = item as? AVAudioItem, after == nil || after is AVAudioItem else {
            fail("The item belongs to another player backend", item: item)
            return
        }
        let item = nativeItem
        guard !known.values.contains(where: { $0.uuid == item.uuid }) else { fail("This occurrence is already queued", item: item); return }
        let predecessor = (after as? AVAudioItem)?.native
        let beforeCurrent = after == nil && (!native.items().isEmpty || !preceding.isEmpty)
            || preceding.contains(where: { $0.native === predecessor })
        if let predecessor, !known.keys.contains(ObjectIdentifier(predecessor)) {
            fail("The predecessor is not in this queue", item: item)
            return
        }
        guard native.canInsert(item.native, after: beforeCurrent ? nil : predecessor) else { fail("AVPlayer refused this queue insertion", item: item); return }
        item.prepareForQueue()
        known[ObjectIdentifier(item.native)] = item
        item.native.preferredPeakBitRate = peakBitrate
        item.native.preferredPeakBitRateForExpensiveNetworks = expensiveBitrate
        itemSubscriptions[item.uuid] = item.eventPublisher.sink { [weak self, weak item] event in
            guard let self, let item else { return }
            if case .error(let failure) = event { self.fail(failure.detail, item: item) }
            if case .didReachEnd = event { self.retireCompleted(item) }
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
        if beforeCurrent {
            let index = preceding.firstIndex(where: { $0.native === predecessor }).map { $0 + 1 } ?? 0
            preceding.insert(item, at: index)
        } else {
            native.insert(item.native, after: predecessor)
        }
    }

    func remove(_ item: any AudioPlayerItemProtocol) {
        guard let item = item as? AVAudioItem else { return }
        if currentAudioItem?.uuid == item.uuid { cancelSeek() }
        preceding.removeAll { $0 === item }
        native.remove(item.native)
        known[ObjectIdentifier(item.native)] = nil
        itemSubscriptions[item.uuid] = nil
    }
    func advanceToNextItem() {
        cancelSeek()
        let outgoing = native.currentItem
        native.advanceToNextItem()
        if let outgoing, let item = known.removeValue(forKey: ObjectIdentifier(outgoing)) { itemSubscriptions[item.uuid] = nil }
    }
    func removeAllItems() {
        cancelSeek()
        native.removeAllItems()
        preceding.removeAll()
        known.removeAll()
        itemSubscriptions.removeAll()
        current.send(nil)
    }
    func play() {
        if native.items().isEmpty, !preceding.isEmpty {
            var previous: AVPlayerItem?
            for item in preceding { native.insert(item.native, after: previous); previous = item.native }
            preceding.removeAll()
        }
        native.playImmediately(atRate: playingRate)
    }
    func pause() { native.pause() }
    func stop() { pause(); removeAllItems() }
    private func cancelSeek() {
        let pending = pendingSeek
        let completion = pending?.completion
        pendingSeek = nil
        pending?.item.cancelPendingSeeks()
        completion?(false)
    }
    func seek(to: Double, tolerance: Double?, completionHandler: @escaping (Bool) -> Void) {
        cancelSeek()
        guard to.isFinite, to >= 0, let item = native.currentItem else { completionHandler(false); return }
        let id = UUID()
        pendingSeek = (id, item, completionHandler)
        let tolerance = CMTime(seconds: max(0, tolerance ?? 0), preferredTimescale: 600)
        native.seek(to: CMTime(seconds: to, preferredTimescale: 600), toleranceBefore: tolerance, toleranceAfter: tolerance) { [weak self] finished in
            Task { @MainActor in
                guard let self, let pending = self.pendingSeek, pending.id == id else { return }
                self.pendingSeek = nil
                pending.completion(finished && pending.item === self.native.currentItem)
            }
        }
    }
    func updatePeakBitrate(wifi: Double, cellular: Double) {
        peakBitrate = max(0, wifi)
        expensiveBitrate = max(0, cellular)
        for item in known.values {
            item.native.preferredPeakBitRate = peakBitrate
            item.native.preferredPeakBitRateForExpensiveNetworks = expensiveBitrate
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
        let duration = item.duration.seconds
        return (duration.isFinite && duration > 0) || item.seekableTimeRanges.contains {
            let range = $0.timeRangeValue
            return range.start.seconds.isFinite && range.duration.seconds.isFinite && range.duration.seconds > 0
        }
    }
}
