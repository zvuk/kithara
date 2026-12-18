package com.kithara

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import java.io.File
import java.net.InetAddress
import java.net.ServerSocket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import kotlin.math.PI
import kotlin.math.sin
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import kotlinx.coroutines.withTimeoutOrNull
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.BeforeClass
import org.junit.Test
import org.junit.runner.RunWith

/** Qualifies the Kotlin facade against the device's ordinary native linked queue. */
@RunWith(AndroidJUnit4::class)
class PreparedQueueSyncTest {
    companion object {
        private const val RATE = 44_100
        private const val TIMEOUT_MS = 20_000L

        @JvmStatic
        @BeforeClass
        fun initialize() {
            Kithara.initialize(ApplicationProvider.getApplicationContext<Context>(), TestTransport.okHttp)
        }
    }

    @Test
    fun equivalentPreparedSourcesReachAppliedSync() = runBlocking {
        val audio = audio(150, 440)
        val json = grid(150)
        val file = File.createTempFile("grid", ".json", audio.parentFile).apply { writeText(json) }
        try {
            GridServer(json).use { server ->
                val sources = listOf(
                    BeatGridSource.InlineJson(json),
                    BeatGridSource.File(file.absolutePath, BeatGridFormat.BeatGridJson),
                    BeatGridSource.Url(server.url, BeatGridFormat.BeatGridJson, mapOf("X-Grid" to "explicit")),
                )
                for ((index, source) in sources.withIndex()) {
                    KitharaPlayer(KitharaPlayer.Config(audioFocusPolicy = AudioFocusPolicy.Disabled)).use { player ->
                        player.setSync(true)
                        val item = KitharaPlayerItem(audio.absolutePath,
                            additionalHeaders = mapOf("X-Audio" to "secret"),
                            audioId = 42uL, uuid = index.toLong(), beatGrid = source)
                        player.append(item)
                        player.play()
                        await("applied prepared source $index") {
                            player.synchronization.tracks.any { it.uuid == item.uuid && it.aligned() }
                        }
                        assertTrue(player.keyLock)
                        assertEquals("42", player.synchronization.tracks.single().audioId)
                        player.pause()
                    }
                }
                server.completed()
                assertEquals("explicit", server.headers["x-grid"])
                assertFalse(server.headers.containsKey("x-audio"))
                assertFalse(server.headers.containsKey("authorization"))
                assertEquals("only the URL variant performs a grid request", 1, server.requests)
            }
        } finally {
            audio.delete()
            file.delete()
        }
    }

    @Test
    fun delayedRemoteGridProjectsWaitingThenAppliedState() = runBlocking {
        val audio = audio(150, 440)
        try {
            GridServer(grid(150), delayed = true).use { server ->
                KitharaPlayer(KitharaPlayer.Config(audioFocusPolicy = AudioFocusPolicy.Disabled)).use { player ->
                    val events = ConcurrentLinkedQueue<PlayerSynchronization>()
                    val collector = launch(Dispatchers.Unconfined) {
                        player.events.collect { event ->
                            if (event is KitharaPlayerEvent.SynchronizationChanged) events.add(event.state)
                        }
                    }
                    try {
                        player.setSync(true)
                        val item = KitharaPlayerItem(audio.absolutePath, uuid = 73,
                            beatGrid = BeatGridSource.Url(server.url, BeatGridFormat.BeatGridJson))
                        player.append(item)
                        player.play()
                        await("remote grid request") { server.requests == 1 }
                        withTimeout(TIMEOUT_MS) {
                            player.state.first { state -> state.synchronization.tracks.any {
                                it.uuid == 73L && it.status == SyncStatus.WaitingForGrid
                            } }
                        }
                        server.release.countDown()
                        withTimeout(TIMEOUT_MS) {
                            player.state.first { state -> state.synchronization.tracks.any {
                                it.uuid == 73L && it.aligned()
                            } }
                        }
                        assertTrue(events.any { it.tracks.any { track -> track.status == SyncStatus.WaitingForGrid } })
                        await("applied sync event") { events.any { it.tracks.any { track -> track.aligned() } } }
                    } finally {
                        player.pause()
                        collector.cancel()
                    }
                }
                server.completed()
            }
        } finally {
            audio.delete()
        }
    }

    @Test
    fun refusedGridsKeepOrdinaryAudioPlayable() = runBlocking {
        val audio = audio(150, 440)
        try {
            GridServer("missing", status = 404).use { server ->
                val refused = listOf(
                    BeatGridSource.InlineJson("{}"),
                    BeatGridSource.File("relative.json", BeatGridFormat.BeatGridJson),
                    BeatGridSource.Url("file:///grid.json", BeatGridFormat.BeatGridJson),
                    BeatGridSource.Url(server.url, BeatGridFormat.BeatGridJson),
                )
                for (source in refused) {
                    KitharaPlayer(KitharaPlayer.Config(audioFocusPolicy = AudioFocusPolicy.Disabled)).use { player ->
                        player.setSync(true)
                        val item = KitharaPlayerItem(audio.absolutePath, beatGrid = source)
                        player.append(item)
                        player.play()
                        await("explicit grid refusal") {
                            player.synchronization.tracks.any {
                                it.uuid == item.uuid && it.status == SyncStatus.Unsyncable && !it.reason.isNullOrBlank()
                            }
                        }
                        await("ordinary audio after grid refusal") { player.currentTime > 0.1 }
                        assertNull(item.error)
                        assertEquals(ItemStatus.ReadyToPlay, item.status)
                        player.pause()
                    }
                }
                server.completed()
            }
        } finally {
            audio.delete()
        }
    }

    @Test
    fun automaticCrossfadeUsesPreparedSyncWithKeyLock() = runBlocking { handover(false) }

    @Test
    fun nextCrossfadeUsesPreparedSyncWithKeyLock() = runBlocking { handover(true) }

    private suspend fun handover(explicit: Boolean) {
        val outgoing = audio(150, 440)
        val incoming = audio(100, 880)
        try {
            KitharaPlayer(KitharaPlayer.Config(audioFocusPolicy = AudioFocusPolicy.Disabled, crossfadeSettings = CrossfadeSettings(
                duration = CrossfadeLength.Bars(1u.toUShort()),
            ))).use { player ->
                val original = player.sessionTempo()
                val events = ConcurrentLinkedQueue<KitharaPlayerEvent>()
                val collector = kotlinx.coroutines.CoroutineScope(Dispatchers.Unconfined).launch {
                    player.events.collect { events.add(it) }
                }
                try {
                    assertFalse(player.synchronization.requested)
                    player.setSessionTempo(121.0)
                    await("intermediate tempo projection") { player.state.value.sessionTempo == 121.0 }
                    player.setSessionTempo(120.0)
                    await("confirmed session tempo") { player.state.value.sessionTempo == 120.0 }
                    player.setSync(true)
                    player.setKeyLock(true)
                    // The same recording ID must not collapse two physical queue occurrences.
                    val first = KitharaPlayerItem(outgoing.absolutePath, audioId = 42uL, uuid = 101,
                        beatGrid = BeatGridSource.InlineJson(grid(150)))
                    val second = KitharaPlayerItem(incoming.absolutePath, audioId = 42uL, uuid = 102,
                        beatGrid = BeatGridSource.InlineJson(grid(100)))
                    player.append(first)
                    player.append(second)
                    player.play()
                    await("outgoing sync") {
                        player.synchronization.tracks.any { it.uuid == 101L && it.aligned() }
                    }
                    if (explicit) {
                        await("outgoing playback") { player.currentTime > 1.0 }
                        player.next(Transition.Crossfade)
                    }
                    await("incoming handover") { player.currentAudioItem?.uuid == 102L }
                    await("incoming sync") {
                        player.synchronization.tracks.any { it.uuid == 102L && it.aligned() }
                    }
                    assertTrue(player.keyLock)
                    assertEquals(120.0, player.sessionTempo(), 0.0)
                    assertEquals(CrossfadeGains(1f, 0f), player.crossfadeGains(0f))
                    assertEquals(CrossfadeGains(0f, 1f), player.crossfadeGains(1f))
                    assertTrue(events.filterIsInstance<KitharaPlayerEvent.SynchronizationChanged>()
                        .any { event -> event.state.tracks.any { it.uuid == 101L && it.audioId == "42" && it.aligned() } })
                    await("incoming sync event") {
                        events.filterIsInstance<KitharaPlayerEvent.SynchronizationChanged>()
                            .any { event -> event.state.tracks.any { it.uuid == 102L && it.audioId == "42" && it.aligned() } }
                    }
                    assertEquals(120.0, player.state.value.sessionTempo!!, 0.0)
                    for (invalid in listOf(Double.NaN, Double.POSITIVE_INFINITY, 0.0, -1.0)) {
                        assertThrows(KitharaError.InvalidArgument::class.java) { player.setSessionTempo(invalid) }
                        assertEquals(120.0, player.sessionTempo(), 0.0)
                    }
                    assertThrows(KitharaError.InvalidArgument::class.java) { player.crossfadeGains(Float.NaN) }
                    player.setKeyLock(false)
                    await("key lock disabled") { player.synchronization.keyLock == false }
                } finally {
                    player.pause()
                    player.setSessionTempo(original)
                    collector.cancel()
                }
            }
        } finally {
            outgoing.delete()
            incoming.delete()
        }
    }

    private fun TrackSynchronization.aligned(): Boolean = status == SyncStatus.On || status == SyncStatus.Correcting

    private suspend fun await(label: String, condition: () -> Boolean) {
        val matched = withTimeoutOrNull(TIMEOUT_MS) {
            while (!condition()) delay(10)
            true
        } ?: false
        assertTrue("Timed out waiting for $label", matched)
    }

    private fun grid(bpm: Int): String {
        val step = 60.0 / bpm
        return """{"v":1,"state":"final","model":"android-$bpm","rev":1,"bpm":$bpm,"dur":${12 * step},"meter":[4,0],"beats":[[0,0.0,$step,12]]}"""
    }

    /** Local PCM fixtures contain distinct pitched carriers and native beat markers. */
    private fun audio(bpm: Int, hz: Int): File {
        val frames = (12 * 60.0 / bpm * RATE).toInt()
        val bytes = ByteBuffer.allocate(44 + frames * 4).order(ByteOrder.LITTLE_ENDIAN)
        bytes.put("RIFF".toByteArray()).putInt(36 + frames * 4).put("WAVEfmt ".toByteArray())
        bytes.putInt(16).putShort(1.toShort()).putShort(2.toShort()).putInt(RATE)
        bytes.putInt(RATE * 4).putShort(4.toShort()).putShort(16.toShort())
        bytes.put("data".toByteArray()).putInt(frames * 4)
        val beat = RATE * 60.0 / bpm
        for (frame in 0 until frames) {
            val gain = if (frame % beat < RATE / 100) 0.1 else 0.5
            val sample = (gain * Short.MAX_VALUE * sin(2 * PI * hz * frame / RATE)).toInt().toShort()
            bytes.putShort(sample).putShort(sample)
        }
        return File.createTempFile("sync-$bpm-", ".wav",
            ApplicationProvider.getApplicationContext<Context>().cacheDir).apply { writeBytes(bytes.array()) }
    }

    /** One actual HTTP response, with a controllable grid-arrival boundary. */
    private class GridServer(body: String, delayed: Boolean = false, status: Int = 200) : AutoCloseable {
        private val socket = ServerSocket(0, 1, InetAddress.getByName("127.0.0.1"))
        val release = CountDownLatch(if (delayed) 1 else 0)
        val headers = java.util.concurrent.ConcurrentHashMap<String, String>()
        @Volatile var requests = 0
            private set
        val url = "http://127.0.0.1:${socket.localPort}/grid"
        private val task = FutureTask<Unit> {
            socket.accept().use { client ->
                client.soTimeout = TIMEOUT_MS.toInt()
                val reader = client.getInputStream().bufferedReader()
                check(reader.readLine().startsWith("GET /grid "))
                while (true) {
                    val line = reader.readLine() ?: error("incomplete request")
                    if (line.isEmpty()) break
                    headers[line.substringBefore(':').lowercase()] = line.substringAfter(':').trim()
                }
                requests++
                check(release.await(TIMEOUT_MS, TimeUnit.MILLISECONDS)) { "grid was never released" }
                val bytes = body.toByteArray()
                val head = "HTTP/1.1 $status Grid\r\nContent-Type: application/json\r\nContent-Length: ${bytes.size}\r\nConnection: close\r\n\r\n"
                client.getOutputStream().apply { write(head.toByteArray()); write(bytes); flush() }
            }
        }
        private val worker = Thread(task, "prepared-grid-server").apply { isDaemon = true; start() }

        fun completed() { task.get(TIMEOUT_MS, TimeUnit.MILLISECONDS) }

        override fun close() {
            release.countDown()
            socket.close()
            worker.join(TIMEOUT_MS)
        }
    }
}
