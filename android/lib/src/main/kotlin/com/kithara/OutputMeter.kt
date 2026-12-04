package com.kithara

import com.kithara.ffi.FfiOutputLevels
import com.kithara.ffi.FfiOutputMeter

/**
 * A reader of one player's output peaks, after its volume and mute.
 *
 * The player measures while any reader is open. Each reader keeps its own [poll] cursor.
 * [close] ends its reads; closing the last reader stops the measurement.
 *
 * ```kotlin
 * player.openOutputMeter().use { meter -> meter.poll() }
 * ```
 */
class OutputMeter internal constructor(private val inner: FfiOutputMeter) : AutoCloseable {
    private var open = true

    /** The latest complete window this reader has yet to poll, or null. */
    fun poll(): OutputLevels? = read { inner.poll() }

    /** The latest complete window, without advancing [poll]. */
    fun latest(): OutputLevels? = read { inner.latest() }

    /** Ends this reader; later reads return null. Repeated calls do nothing. */
    @Synchronized
    override fun close() {
        if (open) {
            open = false
            inner.close()
        }
    }

    @Synchronized
    private fun read(levels: () -> FfiOutputLevels?): OutputLevels? =
        if (open) levels()?.let { OutputLevels(it.left, it.right) } else null
}
