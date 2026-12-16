@preconcurrency import AVFoundation
import Combine
import Foundation
import Kithara
import RxSwift

@MainActor
final class AVAudioItem: AudioPlayerItemProtocol {
    let native: AVPlayerItem
    let audioId: TrackId
    let uuid: Int64
    let url: URL
    private let events = PassthroughSubject<ItemEvent, Never>()
    private(set) var hasReachedEnd = false
    private var observations: [NSKeyValueObservation] = []
    private var notifications: [AnyCancellable] = []

    init(url: URL, audioId: TrackId, uuid: Int64) {
        self.url = url
        self.audioId = audioId
        self.uuid = uuid
        native = AVPlayerItem(url: url)
        observations = [
            native.observe(\.status, options: [.initial, .new]) { [weak self] _, _ in
                Task { @MainActor in self?.statusChanged() }
            },
            native.observe(\.duration, options: [.new]) { [weak self] _, _ in
                Task { @MainActor in self?.durationChanged() }
            },
            native.observe(\.loadedTimeRanges, options: [.new]) { [weak self] _, _ in
                Task { @MainActor in self?.rangesChanged() }
            },
        ]
        observe(.AVPlayerItemDidPlayToEndTime) { item in
            guard !item.hasReachedEnd else { return }
            item.hasReachedEnd = true
            item.events.send(.didReachEnd)
        }
        observe(.AVPlayerItemPlaybackStalled) { $0.events.send(.didStall) }
        observe(.AVPlayerItemFailedToPlayToEndTime) { $0.reportError() }
        observe(.AVPlayerItemNewAccessLogEntry) { item in
            guard let bitrate = item.native.accessLog()?.events.last?.indicatedBitrate,
                  bitrate.isFinite, bitrate > 0, let bits = UInt64(exactly: bitrate.rounded()) else { return }
            item.events.send(.variantApplied(variant: .init(name: nil, index: 0, bandwidthBps: bits)))
        }
    }

    func prepareForQueue() { hasReachedEnd = false }

    private func observe(_ name: Notification.Name, action: @escaping @MainActor (AVAudioItem) -> Void) {
        notifications.append(Self.observeNotification(name, item: native) { [weak self] _ in
            Task { @MainActor in guard let self else { return }; action(self) }
        })
    }
    private nonisolated static func observeNotification(
        _ name: Notification.Name,
        item: AVPlayerItem,
        action: @escaping @Sendable (Notification) -> Void
    ) -> AnyCancellable {
        let token = NotificationCenter.default.addObserver(forName: name, object: item, queue: .main, using: action)
        return AnyCancellable { NotificationCenter.default.removeObserver(token) }
    }
    var durationSec: Double { native.duration.seconds.isFinite ? max(0, native.duration.seconds) : 0 }
    var isLiveStream: Bool { native.status == .readyToPlay && native.duration.isIndefinite }
    var eventPublisher: AnyPublisher<ItemEvent, Never> { events.eraseToAnyPublisher() }
    private func durationChanged() {
        if durationSec > 0 { events.send(.durationChanged(seconds: durationSec)) }
    }
    private func rangesChanged() {
        events.send(.loadedRangesChanged(ranges: native.loadedTimeRanges.map {
            .init(durationSeconds: $0.timeRangeValue.duration.seconds, startSeconds: $0.timeRangeValue.start.seconds)
        }))
    }
    private func statusChanged() {
        switch native.status {
        case .readyToPlay:
            durationChanged()
            events.send(.statusChanged(status: .readyToPlay))
        case .failed: reportError()
        default: break
        }
    }
    private func reportError() {
        events.send(.error(failure: .init(
            kind: .other,
            detail: native.error?.localizedDescription ?? "AVPlayer could not play this item"
        )))
        events.send(.statusChanged(status: .failed))
        events.send(.didFail)
    }
    func load() -> Observable<AudioPlayer.ItemLoadResult> {
        Observable.create { observer in
            let task = Task { @MainActor in
                do {
                    let playable = try await self.native.asset.load(.isPlayable)
                    let protected = try await self.native.asset.load(.hasProtectedContent)
                    guard !Task.isCancelled else { return }
                    observer.onNext(AudioPlayer.ItemLoadResult(hasProtectedContent: protected, isPlayable: playable))
                    observer.onCompleted()
                } catch { if !Task.isCancelled { observer.onError(error) } }
            }
            return Disposables.create { task.cancel() }
        }
    }
}
