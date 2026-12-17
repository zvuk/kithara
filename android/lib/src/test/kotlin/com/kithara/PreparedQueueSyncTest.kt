package com.kithara

import com.kithara.ffi.FfiBeatGridFormat
import com.kithara.ffi.FfiBeatGridSource
import com.kithara.ffi.FfiCrossfadeLength
import com.kithara.ffi.FfiException
import com.kithara.ffi.FfiSyncSnapshot
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test

class PreparedQueueSyncTest {
    @Test
    fun gridSourcesPreserveTheirDeclaredVariantAndEncoding() {
        for (format in BeatGridFormat.entries) {
            val native = when (format) {
                BeatGridFormat.TrackAnalysisBinary -> FfiBeatGridFormat.TRACK_ANALYSIS_BINARY
                BeatGridFormat.BeatGridJson -> FfiBeatGridFormat.BEAT_GRID_JSON
            }
            // Refused inputs stay in their declared variant for native per-item reporting.
            assertEquals(FfiBeatGridSource.File("relative.json", native),
                BeatGridSource.File("relative.json", format).toFfi())
            val headers = mutableMapOf("X-Grid" to "only")
            val source = BeatGridSource.Url("https://example.test/grid", format, headers).toFfi()
            headers["Authorization"] = "audio-secret"
            assertEquals(FfiBeatGridSource.Url("https://example.test/grid", native,
                mapOf("X-Grid" to "only")), source)
        }
        val json = "https://example.test/not-a-url-source"
        assertEquals(FfiBeatGridSource.Json(json), BeatGridSource.InlineJson(json).toFfi())
    }

    @Test
    fun barsArePassedWithoutConvertingToSeconds() {
        assertEquals(FfiCrossfadeLength.Bars(2u.toUShort()),
            CrossfadeLength.Bars(2u.toUShort()).toFfi())
        assertThrows(IllegalArgumentException::class.java) {
            CrossfadeSettings(duration = CrossfadeLength.Bars(0u.toUShort()))
        }
    }

    @Test
    fun nativeArgumentRefusalsBecomePublicErrors() {
        for (reason in listOf("tempo must be positive", "progress must be finite")) {
            assertEquals(KitharaError.InvalidArgument(reason),
                KitharaError.fromFfi(FfiException.InvalidArgument(reason)))
        }
    }

    @Test
    fun nativeSnapshotProjectionKeepsIntentSeparateAndDropsUnknownOccurrences() {
        val snapshot = FfiSyncSnapshot(true, null, listOf(
            com.kithara.ffi.FfiTrackSync(42uL, com.kithara.ffi.FfiSyncStatus.ON, null),
        ))
        val projected = snapshot.toPublic(emptyList())
        assertEquals(PlayerSynchronization(requested = true), projected)
        assertNull(projected.keyLock)
        assertEquals(emptyList<TrackSynchronization>(), projected.tracks)
        assertFalse(PlayerState().synchronization.requested)
        assertNull(PlayerState().sessionTempo)
    }
}
