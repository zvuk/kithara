import Foundation
import KitharaFFI

// MARK: - Player Status

/// Playback readiness state of the player.
public enum PlayerStatus: Sendable {
    /// The player has not yet reported a stable readiness state.
    case unknown
    /// The player is ready to start or continue playback.
    case readyToPlay
    /// The player entered a failed state and cannot continue without recovery.
    case failed
}

// MARK: - Item Status

/// Loading state of a player item.
public enum ItemStatus: Sendable {
    /// The item has not yet reported a stable readiness state.
    case unknown
    /// The item is ready for playback.
    case readyToPlay
    /// Item loading or preparation failed.
    case failed
}

// MARK: - Time Control Status

/// Whether playback is actively producing audio.
public enum TimeControlStatus: Sendable {
    /// Playback is paused.
    case paused
    /// The player is waiting to accumulate enough data before playing.
    case waitingToPlay
    /// Playback is in progress and producing audio.
    case playing
}

// MARK: - Source Failure

/// Recovery classification of a source, transport, DRM, or media failure.
public enum SourceFailureKind: Sendable, Equatable, Hashable {
    /// Credentials were rejected because they expired.
    case authExpired
    /// The source refused access.
    case forbidden
    /// The source is missing or no longer available.
    case unavailable
    /// The source asked the client to slow down.
    ///
    /// `retryAfterSecs` is the delay the source supplied, when it supplied one.
    case rateLimited(retryAfterSecs: UInt64?)
    /// The device has no usable network path.
    case offline
    /// A network failure that can succeed on retry.
    case transientNetwork
    /// The source cannot satisfy a byte-range request.
    case unsupportedRange
    /// DRM key retrieval or processing was refused.
    case drmKeyRefused
    /// The media cannot be decoded or played.
    case unsupportedMedia
    /// Loading or playback was cancelled.
    case cancelled
    /// A failure outside the more specific classifications.
    case other

    /// Convert an FFI failure kind into the Swift-side enum.
    public init(ffi: FfiSourceFailureKind) {
        switch ffi {
        case .authExpired:
            self = .authExpired
        case .forbidden:
            self = .forbidden
        case .unavailable:
            self = .unavailable
        case .rateLimited(let retryAfterSecs):
            self = .rateLimited(retryAfterSecs: retryAfterSecs)
        case .offline:
            self = .offline
        case .transientNetwork:
            self = .transientNetwork
        case .unsupportedRange:
            self = .unsupportedRange
        case .drmKeyRefused:
            self = .drmKeyRefused
        case .unsupportedMedia:
            self = .unsupportedMedia
        case .cancelled:
            self = .cancelled
        case .other:
            self = .other
        }
    }
}

/// Item load or playback failure: a recovery classification plus diagnostic detail.
public struct SourceFailure: Error, Sendable, Equatable, Hashable {
    /// Recovery classification.
    public let kind: SourceFailureKind
    /// Human-readable diagnostic detail.
    public let detail: String

    /// Creates a failure with an explicit classification and diagnostic detail.
    public init(kind: SourceFailureKind, detail: String) {
        self.kind = kind
        self.detail = detail
    }

    /// Convert an FFI failure into the Swift-side value.
    public init(ffi: FfiSourceFailure) {
        self.kind = SourceFailureKind(ffi: ffi.kind)
        self.detail = ffi.detail
    }
}

// MARK: - Kithara Error

/// Public error type surfaced by the Kithara Swift layer.
public enum KitharaError: Error, Sendable {
    /// Operation requires a prepared item or a ready player state.
    case notReady
    /// Item playback or loading failed.
    case itemFailed(SourceFailure)
    /// Seek request failed. The associated value is a human-readable reason.
    case seekFailed(String)
    /// The audio engine is not running.
    case engineNotRunning
    /// Supplied argument is invalid. The associated value is a human-readable reason.
    case invalidArgument(String)
    /// Unexpected internal failure propagated from the native layer.
    case `internal`(String)
}

/// Player-level error with optional queue-item attribution.
public enum KitharaPlayerError: Error, Sendable {
    case playback(PlayerError, itemId: TrackId?)
    case command(KitharaError, itemId: TrackId?)

    /// The queue item this error is attributed to, if any.
    public var itemId: TrackId? {
        switch self {
        case .playback(_, let itemId),
             .command(_, let itemId):
            return itemId
        }
    }

    /// The wrapped error - a ``PlayerError`` for `.playback`, a
    /// ``KitharaError`` for `.command`.
    public var underlying: Error {
        switch self {
        case .playback(let error, _):
            return error
        case .command(let error, _):
            return error
        }
    }
}

// MARK: - Player Error (async event stream)

/// Error surfaced on the player / item error publishers
/// (``KitharaPlayer/error`` and ``KitharaPlayerItem/error``).
///
/// Distinct from ``KitharaError`` - that one is thrown synchronously
/// from imperative APIs (`insert`, `remove`, `selectItem`). `PlayerError`
/// is what reactive Combine subscribers see when a problem is observed
/// during playback or item loading.
public enum PlayerError: Error, Sendable, Equatable {
    /// An item failed mid-load or mid-playback.
    case itemFailed(SourceFailure)
    /// A player-wide error was reported (decoder / pipeline). The
    /// reason is the native-side error string.
    case playerError(String)
    /// Playback stalled (waiting for more data). Emitted by item-level
    /// stalls; surface this in UIs that want to show a buffering chip.
    case stalled
}

// MARK: - ABR

/// HLS variant descriptor.
public struct Variant: Identifiable, Sendable, Equatable {
    /// Variant index in the master playlist.
    public let index: Int
    /// Bandwidth in bits per second.
    public let bandwidthBps: UInt64
    /// Human-readable name, if available.
    public let name: String?

    /// Stable identity for `Identifiable` - the variant ``index``.
    public var id: Int { index }

    init(ffi: FfiVariant) {
        self.index = Int(ffi.index)
        self.bandwidthBps = ffi.bandwidthBps
        self.name = ffi.name
    }
}

/// ABR (Adaptive Bitrate) mode.
public enum AbrMode: Sendable {
    /// Automatic quality selection based on throughput.
    case auto
    /// Fixed to a specific variant.
    case manual(variantIndex: Int)
}

/// The order the queue moves through its items.
public enum PlaybackOrder: Sendable, Equatable {
    /// Queue order.
    case sequential
    /// A random order that plays every item once before any repeats.
    case shuffle
}

/// What the player does when the current item ends or fails to load.
public enum ActionAtItemEnd: Sendable, Equatable {
    /// Move on to the next item.
    case advance
    /// Pause on the item that ended.
    case pause
    /// Leave the player as it is.
    case none
}

/// The gain law of a crossfade.
public enum CrossfadeCurve: Sendable, Equatable {
    /// Moves amplitude linearly; unrelated tracks can dip in perceived power
    /// in the middle.
    case linear
    /// Keeps the power of unrelated tracks roughly constant; correlated
    /// material can sum louder.
    case equalPower
}

/// Authored physical or musical overlap length.
public enum CrossfadeLength: Sendable, Equatable {
    case seconds(Float)
    case bars(UInt16)
}

/// How one item fades into the next.
public struct CrossfadeSettings: Sendable, Equatable {
    /// One second on the equal-power curve at full depth, pivoting halfway.
    public static let `default` = CrossfadeSettings(
        validatedDuration: .seconds(1),
        curve: .equalPower,
        depth: 1,
        position: 0.5
    )
    /// Authored length of the overlap.
    public let duration: CrossfadeLength
    /// Gain law the fade follows.
    public let curve: CrossfadeCurve
    /// How far the gains follow ``curve`` rather than a linear ramp, from `0`
    /// (linear) to `1` (the curve itself).
    public let depth: Float
    /// Fraction of the fade, strictly inside `0...1`, at which both items
    /// play at the midpoint gain.
    public let position: Float

    /// Validates and creates crossfade settings.
    ///
    /// - Throws: ``KitharaError/invalidArgument(_:)`` when `duration` is
    ///   negative or not finite, `depth` is outside `0...1`, or `position` is
    ///   not strictly inside `0...1`.
    public init(
        duration: CrossfadeLength = .seconds(1),
        curve: CrossfadeCurve = .equalPower,
        depth: Float = 1,
        position: Float = 0.5
    ) throws {
        switch duration {
        case .seconds(let seconds):
            guard seconds.isFinite, seconds >= 0 else {
                throw KitharaError.invalidArgument("crossfade seconds must be finite and non-negative")
            }
        case .bars(let bars):
            guard bars > 0 else {
                throw KitharaError.invalidArgument("crossfade bars must be positive")
            }
        }
        guard depth.isFinite, (0...1).contains(depth) else {
            throw KitharaError.invalidArgument("crossfade depth must be finite and in 0...1")
        }
        guard position.isFinite, position > 0, position < 1 else {
            throw KitharaError.invalidArgument("crossfade position must be finite and inside 0...1")
        }
        self.duration = duration
        self.curve = curve
        self.depth = depth
        self.position = position
    }

    private init(
        validatedDuration duration: CrossfadeLength,
        curve: CrossfadeCurve,
        depth: Float,
        position: Float
    ) {
        self.duration = duration
        self.curve = curve
        self.depth = depth
        self.position = position
    }
}

/// How far the whole session output drops under a competing sound.
public enum DuckingMode: Sendable, Equatable {
    /// Full level.
    case off
    /// Lowered to 40%.
    case soft
    /// Lowered to 20%.
    case hard
}

// MARK: - Public type aliases (avoid `import KitharaFFI` in consumer code)

/// Item event from Rust - use with ``KitharaPlayerItem/eventPublisher``.
public typealias ItemEvent = FfiItemEvent

/// Sanitized track tags resolved by the decoder.
public typealias TrackMetadata = FfiTrackMetadata

/// Loading/playback status of a track inside the queue.
///
/// Surfaced through `PlayerEvent.trackStatusChanged(itemId:status:)`.
public typealias TrackStatus = FfiTrackStatus

/// Caller-facing track identifier.
///
/// For integrations that already have domain track ids, pass the content id
/// into ``KitharaPlayerItem`` at construction.
/// If omitted, Kithara uses the internally allocated queue id converted to
/// `Int`.
public typealias TrackId = Int

/// Player event dispatched through ``KitharaPlayer/eventPublisher``.
public enum PlayerEvent: Sendable, Equatable {
    case synchronizationChanged(PlayerSynchronization)
    case sessionTempoChanged(beatsPerMinute: Double)
    case timeChanged(seconds: Double)
    case rateChanged(rate: Float)
    case currentItemChanged(itemId: TrackId?)
    case statusChanged(status: PlayerStatus)
    case timeControlStatusChanged(status: TimeControlStatus)
    case error(String)
    case durationChanged(seconds: Double)
    case bufferedDurationChanged(seconds: Double)
    case volumeChanged(volume: Float)
    case muteChanged(muted: Bool)
    case itemDidPlayToEnd
    case itemDidFail(itemId: TrackId?, failure: SourceFailure)
    case trackMetadataChanged(itemId: TrackId)
    case trackStatusChanged(itemId: TrackId, status: TrackStatus)
    case queueEnded
    case crossfadeStarted(settings: CrossfadeSettings)
    case crossfadeSettingsChanged(settings: CrossfadeSettings)
    case playbackOrderChanged(order: PlaybackOrder)
    case actionAtItemEndChanged(action: ActionAtItemEnd)
}

// MARK: - Transition

/// Transition style for a track switch.
///
/// Mirrors Apple namespace-struct conventions (for example `UIBlurEffect.Style`):
/// - ``cut`` - immediate cut. Matches AVQueuePlayer's user-initiated
///   selection idiom (tap an item in a list).
/// - ``crossfade`` - use the player's configured crossfade duration.
///   Typical for Next/Prev buttons and auto-advance at track end.
/// - ``crossfade(settings:)`` - explicit profile override.
public struct Transition: Sendable, Equatable {
    /// Immediate cut.
    public static let cut = Transition(ffi: .cut)

    /// Use the player's configured crossfade duration.
    public static let crossfade = Transition(ffi: .crossfade)

    /// Use an explicit crossfade profile.
    public static func crossfade(settings: CrossfadeSettings) -> Transition {
        Transition(ffi: .crossfadeWith(settings: settings.ffi))
    }

    let ffi: FfiTransition

    init(ffi: FfiTransition) {
        self.ffi = ffi
    }
}

/// Snapshot of the player state - use with ``KitharaPlayer/snapshot``.
public typealias PlayerSnapshot = FfiPlayerSnapshot

/// Seek completion handler - use with
/// ``KitharaPlayer/seek(to:tolerance:completionHandler:)``.
public typealias SeekCompletionHandler = (Bool) -> Void

// MARK: - Internal conversions

extension TrackId {
    init(ffi id: KitharaFFI.TrackId) {
        guard let converted = TrackId(exactly: id) else {
            preconditionFailure("KitharaFFI TrackId \(id) exceeds Int.max")
        }
        self = converted
    }
}

extension PlayerStatus {
    /// Convert an FFI status from a ``PlayerEvent`` payload into the
    /// Swift-side enum.
    public init(ffi: FfiPlayerStatus) {
        switch ffi {
        case .readyToPlay: self = .readyToPlay
        case .failed: self = .failed
        case .unknown: self = .unknown
        }
    }
}

extension ItemStatus {
    /// Convert an FFI item status from an ``ItemEvent`` payload into
    /// the Swift-side enum.
    public init(ffi: FfiItemStatus) {
        switch ffi {
        case .readyToPlay: self = .readyToPlay
        case .failed: self = .failed
        case .unknown: self = .unknown
        }
    }
}

extension TimeControlStatus {
    /// Convert an FFI time-control status from a ``PlayerEvent``
    /// payload into the Swift-side enum.
    public init(ffi: FfiTimeControlStatus) {
        switch ffi {
        case .paused: self = .paused
        case .waitingToPlay: self = .waitingToPlay
        case .playing: self = .playing
        }
    }
}

extension DuckingMode {
    var ffi: FfiDuckingMode {
        switch self {
        case .off:
            .off
        case .soft:
            .soft
        case .hard:
            .hard
        }
    }
}

extension PlaybackOrder {
    init(ffi: FfiPlaybackOrder) {
        switch ffi {
        case .sequential: self = .sequential
        case .shuffle: self = .shuffle
        case .unknown: preconditionFailure("unknown playback order")
        }
    }
    var ffi: FfiPlaybackOrder { self == .sequential ? .sequential : .shuffle }
}

extension ActionAtItemEnd {
    init(ffi: FfiActionAtItemEnd) {
        switch ffi {
        case .advance: self = .advance
        case .pause: self = .pause
        case .none: self = .none
        case .unknown: preconditionFailure("unknown item-end action")
        }
    }
    var ffi: FfiActionAtItemEnd {
        switch self { case .advance: .advance; case .pause: .pause; case .none: .none }
    }
}

extension CrossfadeCurve {
    init(ffi: FfiCrossfadeCurve) {
        switch ffi {
        case .linear: self = .linear
        case .equalPower: self = .equalPower
        case .unknown: preconditionFailure("unknown crossfade curve")
        }
    }
    var ffi: FfiCrossfadeCurve { self == .linear ? .linear : .equalPower }
}

extension CrossfadeLength {
    init(ffi: FfiCrossfadeLength) {
        switch ffi {
        case .seconds(let seconds): self = .seconds(seconds)
        case .bars(let bars): self = .bars(bars)
        }
    }
    var ffi: FfiCrossfadeLength {
        switch self {
        case .seconds(let seconds): .seconds(seconds)
        case .bars(let bars): .bars(bars)
        }
    }
}

extension CrossfadeSettings {
    init(ffi: FfiCrossfadeSettings) {
        self.duration = CrossfadeLength(ffi: ffi.duration)
        self.curve = CrossfadeCurve(ffi: ffi.curve)
        self.depth = ffi.depth
        self.position = ffi.position
    }
    var ffi: FfiCrossfadeSettings {
        FfiCrossfadeSettings(duration: duration.ffi, curve: curve.ffi, depth: depth, position: position)
    }
}

extension KitharaError {
    /// Convert an FFI error from a throwing player call into the
    /// Swift-side enum so consumers can pattern-match without
    /// importing `KitharaFFI`.
    public init(ffi: FfiError) {
        switch ffi {
        case .NotReady:
            self = .notReady
        case let .ItemFailed(failure):
            self = .itemFailed(SourceFailure(ffi: failure))
        case let .SeekFailed(reason):
            self = .seekFailed(reason)
        case .EngineNotRunning:
            self = .engineNotRunning
        case let .InvalidArgument(reason):
            self = .invalidArgument(reason)
        case let .Internal(message):
            self = .internal(message)
        }
    }
}
