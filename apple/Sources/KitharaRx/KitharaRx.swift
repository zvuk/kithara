import Combine
import Foundation
import Kithara
import RxSwift

/// RxSwift bridge over Kithara's Combine publishers.
public extension KitharaPlayer {
    /// Current queue item (`nil` when empty or stopped).
    var rxCurrentAudioItem: Observable<KitharaPlayerItem?> {
        currentItem.asObservable()
    }

    /// Playback rate (`0` paused, `1` normal, negative reverse).
    var rxRate: Observable<Float> {
        rate.asObservable()
    }

    /// Live playback time in seconds.
    var rxCurrentTime: Observable<TimeInterval> {
        currentTimePublisher.asObservable()
    }

    /// Player-wide error stream.
    var rxError: Observable<Error> {
        error.asObservable()
    }
}

public extension KitharaPlayerItem {
    /// Buffered byte ranges as ``ItemLoadedRangeSource``.
    var rxLoadedRanges: Observable<[any ItemLoadedRangeSource]> {
        loadedRanges.asObservable().map { $0 as [any ItemLoadedRangeSource] }
    }

    /// Duration in seconds (`nil` until resolved).
    var rxDuration: Observable<Double?> {
        duration.asObservable()
    }

    /// Effective HLS variant bitrate in bits/sec.
    var rxBitrate: Observable<Int32> {
        bitrate.asObservable()
    }

    /// Discovered HLS variants sorted by ascending bandwidth.
    var rxVariantsDiscovered: Observable<[Variant]> {
        variantsDiscovered.asObservable()
    }

    /// ABR-selected variant (pre-apply).
    var rxVariantSelected: Observable<Variant> {
        variantSelected.asObservable()
    }

    /// Active audible variant (post-apply).
    var rxVariantApplied: Observable<Variant> {
        variantApplied.asObservable()
    }

    /// Fires once when item reaches `readyToPlay`.
    var rxReadyToPlay: Observable<Void> {
        readyToPlay.asObservable()
    }

    /// Fires at natural end (does not auto-advance).
    var rxDidReachEnd: Observable<Void> {
        didReachEnd.asObservable()
    }

    /// Fires when playback stalls waiting on bytes.
    var rxDidStall: Observable<Void> {
        didStall.asObservable()
    }

    /// Item-scoped error stream.
    var rxError: Observable<Error> {
        error.asObservable()
    }
}

private extension AnyPublisher where Failure == Never {
    func asObservable() -> Observable<Output> {
        Observable.create { observer in
            let cancellable = self.sink { value in
                observer.onNext(value)
            }
            return Disposables.create { cancellable.cancel() }
        }
    }
}
