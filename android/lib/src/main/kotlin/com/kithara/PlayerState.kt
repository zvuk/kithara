package com.kithara

/** Sanitized track tags resolved by the decoder. */
typealias TrackMetadata = com.kithara.ffi.FfiTrackMetadata

/**
 * Playback readiness state exposed to Android clients.
 */
enum class PlayerStatus {
    /** Player has not reported a stable readiness state yet. */
    Unknown,

    /** Player is ready to start or continue playback. */
    ReadyToPlay,

    /** Player entered a failed state and cannot continue without recovery. */
    Failed,
}

/**
 * Loading state for a single queued item.
 */
enum class ItemStatus {
    /** Item has not reported a stable readiness state yet. */
    Unknown,

    /** Item is ready to start playback. */
    ReadyToPlay,

    /** Item loading or playback preparation failed. */
    Failed,
}

/**
 * Snapshot of player state for Compose, ViewModel, or Flow consumers.
 *
 * @property metadata Resolved track tags, absent before the first snapshot.
 * @property loadedRanges Buffered ranges expressed as `[start, start + duration)`.
 * @property currentTime Current playback position in seconds.
 * @property duration Total item duration in seconds, if known.
 * @property error Last reported player error, if any.
 * @property rate Current playback rate.
 * @property status Current player readiness status.
 * @property items Current queue in playback order.
 * @property synchronization Applied native alignment for each queue occurrence.
 * @property sessionTempo Last confirmed Host tempo event, if observed.
 */
data class PlayerState(
    val loadedRanges: List<ItemLoadedRange> = emptyList(),
    val currentTime: Double = 0.0,
    val duration: Double? = null,
    val error: KitharaError? = null,
    val rate: Float = 0f,
    val status: PlayerStatus = PlayerStatus.Unknown,
    val items: List<KitharaPlayerItem> = emptyList(),
    val synchronization: PlayerSynchronization = PlayerSynchronization(),
    val sessionTempo: Double? = null,
)

/**
 * Snapshot of item state for Flow consumers.
 *
 * @property loadedRanges Buffered ranges expressed as `[start, start + duration)`.
 * @property duration Total item duration in seconds, if known.
 * @property error Last reported item error, if any.
 * @property status Current item readiness status.
 */
data class ItemState(
    val metadata: TrackMetadata? = null,
    val loadedRanges: List<ItemLoadedRange> = emptyList(),
    val duration: Double? = null,
    val error: KitharaError? = null,
    val status: ItemStatus = ItemStatus.Unknown,
)

/**
 * Queue-level loading lifecycle of a track.
 *
 * Mirrors the Rust `TrackStatus` enum. Tracks progress through
 * `Pending → Loading → Loaded → Consumed`, with `Slow` and `Failed`
 * as transient/terminal branches.
 */
sealed interface TrackStatus {
    data object Pending : TrackStatus
    data object Loading : TrackStatus
    data object Slow : TrackStatus
    data object Loaded : TrackStatus
    data class Failed(val failure: SourceFailure) : TrackStatus
    data object Consumed : TrackStatus
    data object Cancelled : TrackStatus
}

data class KitharaVariant(
    val index: UInt,
    val bandwidthBps: Long,
    val name: String?
)

sealed interface KitharaItemEvent {
    data class TrackMetadataChanged(val metadata: TrackMetadata) : KitharaItemEvent
    data class VariantsDiscovered(val variants: List<KitharaVariant>) : KitharaItemEvent
    data class VariantSelected(val variant: KitharaVariant) : KitharaItemEvent
    data class VariantApplied(val variant: KitharaVariant) : KitharaItemEvent
    data class DurationChanged(val seconds: Double) : KitharaItemEvent
    data class Error(val failure: SourceFailure) : KitharaItemEvent
}

/**
 * One-shot player events delivered through [KitharaPlayer.events].
 *
 * Distinct from [PlayerState], which carries continuously-updated snapshot data.
 */
sealed interface KitharaPlayerEvent {
    /** The current item changed; [itemId] is null when the queue becomes empty. */
    data class CurrentItemChanged(val itemId: String?) : KitharaPlayerEvent

    /** An item was removed from the queue outside an explicit client-side remove call. */
    data class QueueItemRemoved(val itemId: String) : KitharaPlayerEvent

    /** Tags for a queued track changed. */
    data class TrackMetadataChanged(val itemId: String) : KitharaPlayerEvent

    /** The loading/playback status of a queued track changed. */
    data class TrackStatusChanged(val itemId: String, val status: TrackStatus) : KitharaPlayerEvent

    /** Queue reached the end (no more tracks to play). */
    data object QueueEnded : KitharaPlayerEvent

    /** Audio focus was denied, so playback did not start. */
    data object AudioFocusDenied : KitharaPlayerEvent

    /** Output devices changed. [reason] names the Android callback that reported it. */
    data class AudioRouteChanged(val reason: String) : KitharaPlayerEvent

    data class CrossfadeSettingsChanged(val settings: CrossfadeSettings) : KitharaPlayerEvent
    data class PlaybackOrderChanged(val order: PlaybackOrder) : KitharaPlayerEvent
    data class ActionAtItemEndChanged(val action: ActionAtItemEnd) : KitharaPlayerEvent
    data class SynchronizationChanged(val state: PlayerSynchronization) : KitharaPlayerEvent
    data class SessionTempoChanged(val beatsPerMinute: Double) : KitharaPlayerEvent
}

enum class PlaybackOrder { Sequential, Shuffle }

enum class ActionAtItemEnd { Advance, Pause, None }

enum class CrossfadeCurve { Linear, EqualPower }

sealed interface CrossfadeLength {
    data class Seconds(val value: Float) : CrossfadeLength
    data class Bars(val value: UShort) : CrossfadeLength
}

data class CrossfadeSettings(
    val duration: CrossfadeLength = CrossfadeLength.Seconds(1f),
    val curve: CrossfadeCurve = CrossfadeCurve.EqualPower,
    val depth: Float = 1f,
    val position: Float = 0.5f,
) {
    init {
        when (duration) {
            is CrossfadeLength.Seconds -> require(duration.value.isFinite() && duration.value >= 0f) {
                "seconds must be finite and non-negative"
            }
            is CrossfadeLength.Bars -> require(duration.value > 0u) { "bars must be positive" }
        }
        require(depth.isFinite() && depth in 0f..1f) { "depth must be finite and in 0..1" }
        require(position.isFinite() && position > 0f && position < 1f) {
            "position must be finite and inside 0..1"
        }
    }
}

/**
 * Transition style for a track switch.
 *
 * Mirrors the Apple-idiomatic namespace-struct pattern:
 * - [None] - immediate cut. Matches AVQueuePlayer's user-initiated
 *   selection idiom (tap on a track in a list).
 * - [Crossfade] - use the player's configured crossfade settings.
 *   Typical for Next/Prev buttons and auto-advance at track end.
 * - [CrossfadeWith] - explicit override.
 */
sealed interface Transition {
    /** Immediate cut. */
    data object Cut : Transition

    /** Use the player's configured crossfade settings. */
    data object Crossfade : Transition

    /** Use an explicit crossfade profile. */
    data class CrossfadeWith(val settings: CrossfadeSettings) : Transition
}
