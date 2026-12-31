package com.kithara

import com.kithara.ffi.FfiBeatGridFormat
import com.kithara.ffi.FfiBeatGridSource
import com.kithara.ffi.FfiSyncSnapshot
import com.kithara.ffi.FfiSyncStatus

/** Encoding of an external prepared grid document. */
enum class BeatGridFormat {
    TrackAnalysisBinary,
    BeatGridJson;

    internal fun toFfi(): FfiBeatGridFormat = when (this) {
        TrackAnalysisBinary -> FfiBeatGridFormat.TRACK_ANALYSIS_BINARY
        BeatGridJson -> FfiBeatGridFormat.BEAT_GRID_JSON
    }
}

/**
 * A prepared grid, validated by the native owner within its declared variant.
 * Invalid documents report Unsyncable without preventing ordinary playback.
 * URL headers belong only to the grid request; inline JSON does no I/O.
 */
sealed interface BeatGridSource {
    data class File(val path: String, val format: BeatGridFormat) : BeatGridSource
    data class Url(
        val url: String,
        val format: BeatGridFormat,
        val headers: Map<String, String> = emptyMap(),
    ) : BeatGridSource
    data class InlineJson(val value: String) : BeatGridSource
}

internal fun BeatGridSource.toFfi(): FfiBeatGridSource = when (this) {
    is BeatGridSource.File -> FfiBeatGridSource.File(path, format.toFfi())
    is BeatGridSource.Url -> FfiBeatGridSource.Url(url, format.toFfi(), headers.toMap())
    is BeatGridSource.InlineJson -> FfiBeatGridSource.Json(value)
}

/** Only On and Correcting confirm synchronized playback. */
enum class SyncStatus { Off, On, WaitingForGrid, Unsyncable, Correcting, Preparing, Scheduled }

/** A point on the native renderer's accepted crossfade law. */
data class CrossfadeGains(val outgoing: Float, val incoming: Float)

/** One queue occurrence; repeated recordings retain distinct UUIDs. */
data class TrackSynchronization(
    val audioId: String,
    val uuid: Long,
    val status: SyncStatus,
    val reason: String?,
)

/** Applied native snapshot; null keyLock means renderer controls are unavailable. */
data class PlayerSynchronization(
    val requested: Boolean = false,
    val keyLock: Boolean? = null,
    val tracks: List<TrackSynchronization> = emptyList(),
)

internal fun FfiSyncSnapshot.toPublic(items: List<KitharaPlayerItem>): PlayerSynchronization {
    val occurrences = items.associateBy { it.queueId }
    return PlayerSynchronization(requested, keyLock, tracks.mapNotNull { track ->
        occurrences[track.item]?.let { item ->
            TrackSynchronization(item.audioId, item.uuid, track.status.toPublic(), track.reason)
        }
    })
}

private fun FfiSyncStatus.toPublic(): SyncStatus = when (this) {
    FfiSyncStatus.OFF -> SyncStatus.Off
    FfiSyncStatus.ON -> SyncStatus.On
    FfiSyncStatus.WAITING_FOR_GRID -> SyncStatus.WaitingForGrid
    FfiSyncStatus.UNSYNCABLE -> SyncStatus.Unsyncable
    FfiSyncStatus.CORRECTING -> SyncStatus.Correcting
    FfiSyncStatus.PREPARING -> SyncStatus.Preparing
    FfiSyncStatus.SCHEDULED -> SyncStatus.Scheduled
}
