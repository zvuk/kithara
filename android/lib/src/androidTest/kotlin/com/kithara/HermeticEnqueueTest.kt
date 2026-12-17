package com.kithara

import android.util.Log
import androidx.test.ext.junit.runners.AndroidJUnit4
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.fail
import org.junit.Before
import org.junit.BeforeClass
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Every enqueued track reaches a terminal status against local fixtures: a
 * plain MP3 body, an HLS ladder, and the same ladder behind AES-128.
 */
@RunWith(AndroidJUnit4::class)
class HermeticEnqueueTest {

    companion object {
        private const val TAG = "HermeticEnqueueTest"
        private const val TERMINAL_TIMEOUT_SECONDS = 20L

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
    fun aMissingServerUrlFailsSetup() {
        for (value in listOf(null, "", "   ", "not-a-url", "ftp://example.com/a.mp3")) {
            assertThrows(
                "`$value` must be refused rather than reached",
                TestServerFixture.FixtureException::class.java,
            ) { TestServerFixture.parseBaseUrl(value) }
        }
    }

    @Test
    fun everyFixtureKindReachesLoaded() {
        runEnqueueScenario(
            "all",
            listOf(HermeticFixtures.mp3(), HermeticFixtures.hls(), HermeticFixtures.encryptedHls()),
        )
    }

    @Test
    fun singleMp3ReachesLoaded() {
        runEnqueueScenario("mp3", listOf(HermeticFixtures.mp3()))
    }

    @Test
    fun singleHlsReachesLoaded() {
        runEnqueueScenario("hls", listOf(HermeticFixtures.hls()))
    }

    @Test
    fun singleEncryptedHlsReachesLoaded() {
        runEnqueueScenario("aes", listOf(HermeticFixtures.encryptedHls()))
    }

    private fun runEnqueueScenario(scenario: String, urls: List<String>) {
        val terminal = ConcurrentHashMap<String, TrackStatus>()
        val latest = ConcurrentHashMap<String, TrackStatus>()
        val urlById = ConcurrentHashMap<String, String>()
        val latch = CountDownLatch(urls.size)

        withObservedPlayer("kithara-cache-$scenario", { event ->
            if (event is KitharaPlayerEvent.TrackStatusChanged) {
                val url = urlById[event.itemId] ?: "(unknown)"
                Log.i(TAG, "status: id=${event.itemId} url=$url -> ${event.status}")
                latest[event.itemId] = event.status
                val isTerminal = event.status is TrackStatus.Loaded ||
                    event.status is TrackStatus.Failed
                if (isTerminal && terminal.put(event.itemId, event.status) == null) {
                    latch.countDown()
                }
            }
        }) { player ->
            for (url in urls) {
                val item = KitharaPlayerItem(url)
                urlById[item.id] = url
                player.insert(item)
                Log.i(TAG, "enqueued id=${item.id} url=$url")
            }

            val finished = latch.await(TERMINAL_TIMEOUT_SECONDS, TimeUnit.SECONDS)
            if (!finished) {
                val missing = urls.filter { url -> terminal.none { urlById[it.key] == url } }
                fail(
                    "timeout: missing terminal status for: $missing; " +
                        "last seen=${snapshot(latest, urlById)}",
                )
            }

            val failed = terminal.entries
                .filter { it.value is TrackStatus.Failed }
                .map { (id, st) ->
                    val reason = (st as TrackStatus.Failed).failure.detail
                    "${urlById[id]} -> Failed($reason)"
                }
            assertEquals("tracks must all reach Loaded; got: $failed", emptyList<String>(), failed)
        }
    }

    private fun snapshot(
        statuses: Map<String, TrackStatus>,
        urlById: Map<String, String>,
    ): String =
        statuses.entries.joinToString(", ") { (id, st) -> "${urlById[id] ?: id}=$st" }
}
