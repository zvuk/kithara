import Combine
import Foundation
import Kithara
import KitharaRx
import RxSwift

@MainActor
final class KitharaAudioItem: AudioPlayerItemProtocol {
    let native: KitharaPlayerItem
    init(_ native: KitharaPlayerItem) { self.native = native }
    var audioId: TrackId { native.audioId }
    var uuid: Int64 { native.uuid }
    var url: URL { native.url }
    var durationSec: Double { native.durationSec }
    var isLiveStream: Bool { native.isLiveStream }
    var eventPublisher: AnyPublisher<ItemEvent, Never> { native.eventPublisher }
    var rxBufferLoadedRanges: Observable<[ItemLoadedRange]> { native.rxLoadedRanges.observe(on: MainScheduler.instance).map { $0.map { ItemLoadedRange(start: $0.start, duration: $0.duration) } } }
    var rxReadyToPlay: Observable<Void> { native.rxReadyToPlay }
    var rxDidReachEnd: Observable<Void> { native.rxDidReachEnd }
    var rxDidStall: Observable<Void> { native.rxDidStall }
    var rxBitrate: Observable<Int32> { native.rxBitrate }
    var rxError: Observable<any Error> { native.rxError }
    func isPlayable(progress: PlaybackProgress, and ranges: [ItemLoadedRange]) -> Bool { native.isPlayable(progress: progress, ranges: ranges) }
    func load() -> Observable<AudioPlayer.ItemLoadResult> {
        Observable.create { observer in
            let task = Task { @MainActor in
                let result = await self.native.load()
                guard !Task.isCancelled else { return }
                observer.onNext(AudioPlayer.ItemLoadResult(hasProtectedContent: result.hasProtectedContent, isPlayable: result.isPlayable))
                observer.onCompleted()
            }
            return Disposables.create { task.cancel() }
        }
    }
}

@MainActor
final class KitharaAudioPlayer: AudioPlayerProtocol {
    let native: KitharaPlayer
    private let current = CurrentValueSubject<(any AudioPlayerItemProtocol)?, Never>(nil)
    private let failures = PassthroughSubject<PlayerFailure, Never>()
    private var subscriptions = Set<AnyCancellable>()
    private var itemSubscriptions: [Int64: AnyCancellable] = [:]

    init(player: KitharaPlayer) {
        native = player
        native.currentItemRepresentationPublisher(as: KitharaAudioItem.self)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] item in self?.publishCurrent(item) }
            .store(in: &subscriptions)
        native.contextualError.receive(on: DispatchQueue.main).sink { [weak self] error in
            self?.failures.send(PlayerFailure(audioId: error.itemId, message: String(describing: error.underlying)))
        }.store(in: &subscriptions)
    }

    private func publishCurrent(_ item: KitharaAudioItem?) {
        if item == nil || (item?.durationSec ?? 0) > 0 || item?.isLiveStream == true { current.send(item) }
    }

    var currentAudioItem: (any AudioPlayerItemProtocol)? { native.currentItemRepresentation(as: KitharaAudioItem.self) }
    var rxCurrentAudioItem: Observable<(any AudioPlayerItemProtocol)?> { current.eraseToAnyPublisher().demoObservable() }
    var rxRate: Observable<Float> { native.rxRate.startWith(native.currentRate) }
    var rxError: Observable<PlayerFailure> { failures.eraseToAnyPublisher().demoObservable() }
    var eventPublisher: AnyPublisher<PlayerEvent, Never> {
        native.eventPublisher.receive(on: DispatchQueue.main).filter { if case .error = $0 { return false }; return true }
            .merge(with: failures.map { PlayerEvent.error($0.message) })
            .eraseToAnyPublisher()
    }
    var currentTime: Double { native.currentTime }
    var volume: Float { get { native.volume } set { native.volume = newValue } }
    var playingRate: Float { get { native.playingRate } set { native.playingRate = newValue } }
    func items() -> [any AudioPlayerItemProtocol] { native.itemRepresentations(as: KitharaAudioItem.self) }

    func insert(_ item: any AudioPlayerItemProtocol, after: (any AudioPlayerItemProtocol)?) {
        guard let nativeItem = item as? KitharaAudioItem, after == nil || after is KitharaAudioItem else {
            failures.send(PlayerFailure(audioId: item.audioId, message: "The item belongs to another player backend"))
            return
        }
        let item = nativeItem
        let previous = itemSubscriptions[item.uuid]
        do {
            itemSubscriptions[item.uuid] = item.eventPublisher.receive(on: DispatchQueue.main).sink { [weak self, weak item] event in
                guard let self, let item, self.currentAudioItem?.uuid == item.uuid else { return }
                switch event { case .durationChanged, .statusChanged(.readyToPlay): break; default: return }
                self.publishCurrent(item)
            }
            try native.insert(item.native, representing: item, after: (after as? KitharaAudioItem)?.native)
        } catch { itemSubscriptions[item.uuid] = previous }
    }
    func remove(_ item: any AudioPlayerItemProtocol) {
        guard let item = item as? KitharaAudioItem else { return }
        do { try native.remove(item.native); itemSubscriptions[item.uuid] = nil }
        catch { return }
    }
    func advanceToNextItem() {
        do { try native.next(transition: .crossfade) }
        catch { failures.send(PlayerFailure(audioId: currentAudioItem?.audioId, message: String(describing: error))) }
    }
    func removeAllItems() { native.removeAllItems(); itemSubscriptions.removeAll(); current.send(nil) }
    func play() { native.play() }
    func pause() { native.pause() }
    func stop() { native.stop(); itemSubscriptions.removeAll(); current.send(nil) }
    func seek(to: Double, tolerance: Double?, completionHandler: @escaping (Bool) -> Void) {
        native.seek(to: to, tolerance: tolerance, completionHandler: completionHandler)
    }
    func updatePeakBitrate(wifi: Double, cellular: Double) { native.updatePeakBitrate(wifi: wifi, cellular: cellular) }
    func setupNetwork(authToken: String) { native.setupNetwork(authToken: authToken) }
    func setupHlsAes(keyDecryptor: @escaping (Data, String) -> Data?) { native.setupHlsAes(keyDecryptor: keyDecryptor) }
}
