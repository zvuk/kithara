package com.kithara

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test

class PositionWaitTest {
    @Test
    fun immediateAdvanceReturnsStartAndAcceptedSample() {
        val positions = listOf(START_POSITION, ADVANCED_POSITION)
        var reads = 0
        val result = PositionWait.awaitAdvance(NONZERO_TIMEOUT_MS, POLL_MS) {
            val position = positions[reads.coerceAtMost(positions.lastIndex)]
            reads += 1
            position
        }

        assertEquals(START_POSITION to ADVANCED_POSITION, result)
        assertEquals(positions.size, reads)
    }

    @Test
    fun zeroTimeoutReadsStartOnceAndReturnsNull() {
        var reads = 0
        val result = PositionWait.awaitAdvance(ZERO_TIMEOUT_MS, POLL_MS) {
            reads += 1
            CONSTANT_POSITION
        }

        assertNull(result)
        assertEquals(1, reads)
    }

    @Test
    fun interruptedPollPropagatesInsteadOfReturningNull() {
        Thread.currentThread().interrupt()
        try {
            assertThrows(InterruptedException::class.java) {
                PositionWait.awaitAdvance(NONZERO_TIMEOUT_MS, POLL_MS) { CONSTANT_POSITION }
            }
        } finally {
            // The flag is test-owned: clear it so later tests on this thread are not interrupted.
            Thread.interrupted()
        }
    }

    companion object {
        private const val START_POSITION = 1.0
        private const val ADVANCED_POSITION = 2.5
        private const val CONSTANT_POSITION = 0.0
        private const val ZERO_TIMEOUT_MS = 0L
        private const val NONZERO_TIMEOUT_MS = 1_000L
        private const val POLL_MS = 1L
    }
}
