package com.kithara

import android.util.Log
import androidx.test.ext.junit.runners.AndroidJUnit4
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.BeforeClass
import org.junit.Test
import org.junit.runner.RunWith

/**
 * The path from a network fixture to the device's own player: one MP3 loads,
 * plays, and the position it reports moves.
 */
@RunWith(AndroidJUnit4::class)
class HermeticPlaybackTest {

    companion object {
        private const val TAG = "HermeticPlaybackTest"
        private const val LOADED_TIMEOUT_SECONDS = 20L
        private const val ADVANCE_TIMEOUT_MS = 15_000L
        private const val ADVANCE_POLL_MS = 250L

        @JvmStatic
        @BeforeClass
        fun setUpClass() {
            initializeDebugKithara()
        }
    }

    @Before
    fun serverAnswers() {
        TestServerFixture.requireHealthy()
    }

    @Test
    fun positionAdvancesOnALocalMp3() {
        val loaded = CountDownLatch(1)
        val failure = AtomicReference<String?>(null)
        withObservedPlayer("kithara-cache-playback", { event ->
            if (event is KitharaPlayerEvent.TrackStatusChanged) {
                Log.i(TAG, "status: ${event.itemId} -> ${event.status}")
                when (val status = event.status) {
                    is TrackStatus.Loaded -> loaded.countDown()
                    is TrackStatus.Failed -> {
                        failure.compareAndSet(null, "load failed: ${status.failure.detail}")
                        loaded.countDown()
                    }
                    else -> Unit
                }
            }
        }) { player ->
            player.insert(KitharaPlayerItem(HermeticFixtures.mp3()))
            assertTrue(
                "track must reach a terminal status within ${LOADED_TIMEOUT_SECONDS}s",
                loaded.await(LOADED_TIMEOUT_SECONDS, TimeUnit.SECONDS),
            )
            assertNull(failure.get(), failure.get())

            player.play()
            val advanced = awaitAdvance(player)
            assertNull("player reported ${player.error}", player.error)
            assertNull(failure.get(), failure.get())
            assertTrue(
                "position must move after play(); it stayed at ${player.currentTime}s",
                advanced,
            )
        }
    }

    @Test
    fun outputMeterReadersFollowRenderedPlaybackAndOutliveThePlayer() = runBlocking {
        val orphan = KitharaPlayer().use { player ->
            player.insert(KitharaPlayerItem(HermeticFixtures.outputMeter()))
            player.openOutputMeter().use { meter ->
                val watcher = player.openOutputMeter()
                player.play()
                awaitLevels(meter) { it.left > 0.4f && it.right < 0.01f }
                awaitLevels(meter) { it.left < 0.01f && it.right > 0.2f }
                assertTrue("each reader keeps its own cursor", watcher.poll() != null)
                watcher.close()
                watcher.close()
                assertNull(watcher.poll())
                assertNull(watcher.latest())

                player.stop()
                awaitLevels(meter) { it.left == 0f && it.right == 0f }
            }
            player.openOutputMeter().also { reader ->
                awaitLevels(reader) { it == OutputLevels(0f, 0f) }
            }
        }
        assertNull("a closed player invalidates its readers", orphan.latest())
        orphan.close()
    }

    private suspend fun awaitLevels(
        meter: OutputMeter,
        matches: (OutputLevels) -> Boolean,
    ): OutputLevels {
        var levels = meter.poll()
        val matched = withTimeoutOrNull(20_000L) {
            while (levels == null || !matches(levels)) {
                delay(20)
                levels = meter.poll()
            }
            levels
        }
        assertTrue("timed out after 20000ms waiting for output meter levels; last=$levels", matched != null)
        return matched!!
    }

    private fun awaitAdvance(player: KitharaPlayer): Boolean {
        val start = player.currentTime
        val deadline = System.currentTimeMillis() + ADVANCE_TIMEOUT_MS
        while (System.currentTimeMillis() < deadline) {
            val now = player.currentTime
            if (now > start) {
                Log.i(TAG, "position advanced ${start}s -> ${now}s")
                return true
            }
            Thread.sleep(ADVANCE_POLL_MS)
        }
        return false
    }
}
