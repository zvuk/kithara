package com.kithara

/**
 * Polls a caller-supplied playback position until it moves forward or the wait budget ends.
 *
 * The deadline is the wall-clock instant `System.currentTimeMillis() + timeoutMs`. Each poll
 * reads the position, accepts the first sample strictly greater than the start sample, and
 * otherwise sleeps `pollMs` before the next check. [Thread.sleep] is not caught: an
 * [InterruptedException] propagates to the caller. No in-loop sample is accepted once the
 * deadline has expired. With `timeoutMs == 0` the start position is read once and the poll
 * loop never runs.
 */
internal object PositionWait {
    /**
     * Waits until [read] returns a position strictly greater than its first sample.
     *
     * @return `start to accepted` when a later sample advances past the start sample, or
     * `null` when the wall-clock deadline passes with no advance. [InterruptedException]
     * from the poll sleep is not caught, wrapped, or turned into a null timeout.
     */
    fun awaitAdvance(timeoutMs: Long, pollMs: Long, read: () -> Double): Pair<Double, Double>? {
        val start = read()
        val deadline = System.currentTimeMillis() + timeoutMs
        while (System.currentTimeMillis() < deadline) {
            val current = read()
            if (current > start) return start to current
            Thread.sleep(pollMs)
        }
        return null
    }
}
