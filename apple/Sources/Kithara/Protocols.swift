import Combine
import Foundation
import KitharaFFI

// MARK: - KitharaPlayerItemProtocol

/// Protocol matching Kithara's Swift item surface.
public protocol KitharaPlayerItemProtocol: AnyObject, Identifiable, Sendable {
    /// Caller-facing content track id.
    var audioId: TrackId { get }

    /// Unique queue-item handle (distinct when the same track is inserted twice).
    var uuid: Int64 { get }

    /// Source URL (`file://...` for local paths).
    var url: URL { get }

    /// Whether the source is an endless live stream.
    var isLiveStream: Bool { get }

    /// Cached duration in seconds. `0` until duration metadata arrives.
    var durationSec: TimeInterval { get }

    /// Preferred peak bitrate for HLS (0 = no limit), frozen at creation.
    var preferredPeakBitrate: Double { get }

    /// Preferred peak bitrate for expensive networks, frozen at creation.
    var preferredPeakBitrateForExpensiveNetworks: Double { get }

    /// Buffered byte ranges. Each emission is the full set of buffered ranges.
    var loadedRanges: AnyPublisher<[ItemLoadedRange], Never> { get }

    /// Item duration publisher (seconds). Emits `nil` while unknown.
    var duration: AnyPublisher<Double?, Never> { get }

    /// Error publisher.
    var error: AnyPublisher<Error, Never> { get }

    /// Current bitrate in bits/sec (latest applied variant).
    var bitrate: AnyPublisher<Int32, Never> { get }

    /// Fires once the metadata layer reports `ReadyToPlay`.
    var readyToPlay: AnyPublisher<Void, Never> { get }

    /// Fires when the item plays out to its natural end.
    var didReachEnd: AnyPublisher<Void, Never> { get }

    /// Fires when playback stalls.
    var didStall: AnyPublisher<Void, Never> { get }

    /// Resolves once the item's metadata layer reports playable state.
    func load() async -> ItemLoadResult

    /// True if playable at `progress` for `ranges`; live streams are always playable.
    func isPlayable(progress: Double, ranges: [ItemLoadedRange]) -> Bool

    /// Whether the item is playable for structured queue progress.
    func isPlayable(progress: PlaybackProgress, ranges: [ItemLoadedRange]) -> Bool

    /// True if playable for `progress` with start tolerance.
    func isPlayable(
        progress: PlaybackProgress,
        ranges: [ItemLoadedRange],
        startTolerance: TimeInterval
    ) -> Bool

    /// `and:`-labeled variant of ``isPlayable(progress:ranges:)``.
    func isPlayable(progress: Double, and ranges: [ItemLoadedRange]) -> Bool
}

public extension KitharaPlayerItemProtocol {
    func isPlayable<ProgressSource: PlaybackProgressSource, RangeSource: ItemLoadedRangeSource>(
        progress: ProgressSource,
        ranges: [RangeSource]
    ) -> Bool {
        isPlayable(progress: progress, ranges: ranges, startTolerance: .zero)
    }

    func isPlayable<ProgressSource: PlaybackProgressSource, RangeSource: ItemLoadedRangeSource>(
        progress: ProgressSource,
        ranges: [RangeSource],
        startTolerance: TimeInterval
    ) -> Bool {
        isPlayable(
            progress: PlaybackProgress(progress),
            ranges: ranges.map { ItemLoadedRange($0) },
            startTolerance: startTolerance
        )
    }
}

// MARK: - KitharaPlayerProtocol

/// Protocol matching Kithara's queue-based playback surface.
public protocol KitharaPlayerProtocol: AnyObject, Sendable {
    /// Concrete item type driven by this player.
    associatedtype Item: KitharaPlayerItemProtocol

    /// Playback volume (0.0-1.0, clamped).
    var volume: Float { get set }

    /// Target playback speed; ``rate`` equals this while playing, `0` when paused.
    var playingRate: Float { get set }

    var playbackOrder: PlaybackOrder { get }
    var actionAtItemEnd: ActionAtItemEnd { get }
    var crossfadeSettings: CrossfadeSettings { get }

    /// Current playback time in seconds (`0` when no item).
    var currentTime: TimeInterval { get }

    /// Current queue item, or `nil` when empty.
    var currentAudioItem: Item? { get }

    /// Current item publisher.
    var currentItem: AnyPublisher<Item?, Never> { get }

    /// Live playback rate publisher.
    var rate: AnyPublisher<Float, Never> { get }

    /// Error publisher.
    var error: AnyPublisher<Error, Never> { get }

    /// Current playback queue.
    func items() -> [Item]

    /// Resolve item metadata using the player's store, headers, and key config.
    func load(_ item: Item) async -> ItemLoadResult

    /// Insert item; `afterItem == nil` inserts at head (not AVQueuePlayer append).
    func insert(_ item: Item, after afterItem: Item?) throws

    /// Remove an item from the queue.
    func remove(_ item: Item) throws

    /// Skip to next item; no-op at end or when empty.
    func next(transition: Transition) throws
    func previous() throws

    /// Remove all items from the queue.
    func removeAllItems()

    /// Pause playback and remove the current item, preserving following items.
    func stop()

    /// Start or resume playback.
    func play()

    /// Pause playback.
    func pause()

    /// Notify Kithara that the platform audio route changed.
    func notifyAudioRouteChanged(reason: String)

    /// Seek to a position with optional landing tolerance (advisory).
    func seek(
        to: Double,
        tolerance: Double?,
        completionHandler: @escaping SeekCompletionHandler
    )

    /// Per-network bitrate ceilings (bits/sec); `0` removes the limit.
    func updatePeakBitrate(wifi: Double, cellular: Double)

    /// Replace auth token for future player HTTP requests.
    func setupNetwork(authToken: String)
}
