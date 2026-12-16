package com.kithara

import com.kithara.ffi.FfiException
import com.kithara.ffi.FfiSourceFailure
import com.kithara.ffi.FfiSourceFailureKind

/**
 * Recovery classification of a source, transport, DRM, or media failure.
 */
sealed interface SourceFailureKind {
    data object AuthExpired : SourceFailureKind
    data object Forbidden : SourceFailureKind
    data object Unavailable : SourceFailureKind
    data class RateLimited(val retryAfterSecs: ULong?) : SourceFailureKind
    data object Offline : SourceFailureKind
    data object TransientNetwork : SourceFailureKind
    data object UnsupportedRange : SourceFailureKind
    data object DrmKeyRefused : SourceFailureKind
    data object UnsupportedMedia : SourceFailureKind
    data object Cancelled : SourceFailureKind
    data object Other : SourceFailureKind
}

/**
 * Item load or playback failure with a recovery classification and diagnostic detail.
 *
 * @property kind Recovery classification.
 * @property detail Human-readable diagnostic detail.
 */
data class SourceFailure(
    val kind: SourceFailureKind,
    val detail: String,
)

/**
 * Public Android error type mapped from the Rust FFI layer.
 */
sealed class KitharaError(message: String) : Exception(message) {
    /**
     * Operation requires a prepared item or ready player state.
     */
    data object NotReady : KitharaError("player not ready")

    /**
     * Item playback or loading failed.
     *
     * @property failure Typed source failure.
     */
    data class ItemFailed(val failure: SourceFailure) : KitharaError(failure.detail)

    /**
     * Seek request failed.
     *
     * @property reason Human-readable failure reason.
     */
    data class SeekFailed(val reason: String) : KitharaError(reason)

    /**
     * Player engine is not running.
     */
    data object EngineNotRunning : KitharaError("engine not running")

    /**
     * Supplied argument is invalid for the requested operation.
     *
     * @property reason Human-readable validation error.
     */
    data class InvalidArgument(val reason: String) : KitharaError(reason)

    /**
     * Unexpected internal failure propagated from the native layer.
     *
     * @property description Human-readable error description.
     */
    data class Internal(val description: String) : KitharaError(description)

    companion object {
        internal fun fromFfi(error: FfiException): KitharaError = when (error) {
            is FfiException.NotReady -> NotReady
            is FfiException.ItemFailed -> ItemFailed(error.failure.toPublic())
            is FfiException.SeekFailed -> SeekFailed(error.reason)
            is FfiException.EngineNotRunning -> EngineNotRunning
            is FfiException.InvalidArgument -> InvalidArgument(error.reason)
            is FfiException.Internal -> Internal(error.description)
        }

    }
}

internal fun FfiSourceFailureKind.toPublic(): SourceFailureKind = when (this) {
    is FfiSourceFailureKind.AuthExpired -> SourceFailureKind.AuthExpired
    is FfiSourceFailureKind.Forbidden -> SourceFailureKind.Forbidden
    is FfiSourceFailureKind.Unavailable -> SourceFailureKind.Unavailable
    is FfiSourceFailureKind.RateLimited -> SourceFailureKind.RateLimited(retryAfterSecs)
    is FfiSourceFailureKind.Offline -> SourceFailureKind.Offline
    is FfiSourceFailureKind.TransientNetwork -> SourceFailureKind.TransientNetwork
    is FfiSourceFailureKind.UnsupportedRange -> SourceFailureKind.UnsupportedRange
    is FfiSourceFailureKind.DrmKeyRefused -> SourceFailureKind.DrmKeyRefused
    is FfiSourceFailureKind.UnsupportedMedia -> SourceFailureKind.UnsupportedMedia
    is FfiSourceFailureKind.Cancelled -> SourceFailureKind.Cancelled
    is FfiSourceFailureKind.Other -> SourceFailureKind.Other
}

internal fun FfiSourceFailure.toPublic(): SourceFailure =
    SourceFailure(kind = kind.toPublic(), detail = detail)
