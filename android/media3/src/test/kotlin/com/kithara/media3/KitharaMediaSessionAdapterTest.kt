package com.kithara.media3

import android.app.Application
import android.net.Uri
import android.os.Bundle
import android.os.Looper
import androidx.media3.common.Player
import androidx.media3.session.MediaSession
import androidx.test.core.app.ApplicationProvider
import com.kithara.ItemLoadedRange
import com.kithara.KitharaPlayerEvent
import com.kithara.PlayerState
import com.kithara.PlayerStatus
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class KitharaMediaSessionAdapterTest {
    private val closeables = mutableListOf<AutoCloseable>()
    private lateinit var application: Application

    @Before
    fun setUp() {
        application = ApplicationProvider.getApplicationContext()
    }

    @After
    fun tearDown() {
        closeables.asReversed().forEach { it.close() }
        closeables.clear()
        idle()
    }

    @Test
    fun playerStatePropagatesIntoMedia3Player() {
        val transport = FakeTransport()
        val first = track("alpha", "focus-track.mp3")
        val second = track("beta", "next-track.mp3")
        transport.show(
            items = listOf(first, second),
            currentId = first.id,
            snapshot = PlayerState(status = PlayerStatus.Unknown),
        )
        val player = openAdapter(transport).media3Player
        assertEquals(Player.STATE_BUFFERING, player.playbackState)
        assertFalse(player.isPlaying)
        assertEquals(2, player.mediaItemCount)

        transport.publish(
            PlayerState(
                loadedRanges = listOf(ItemLoadedRange(start = 0.0, duration = 20.0)),
                currentTime = 12.0,
                duration = 180.0,
                rate = 1f,
                status = PlayerStatus.ReadyToPlay,
            ),
        )
        idle()

        assertTrue(player.isPlaying)
        assertEquals(Player.STATE_READY, player.playbackState)
        assertEquals(12_000L, player.currentPosition)
        assertEquals(180_000L, player.duration)
        assertEquals(20_000L, player.bufferedPosition)
        assertEquals(2, player.mediaItemCount)
        assertEquals("focus-track.mp3", player.currentMediaItem?.mediaMetadata?.title?.toString())

        transport.emit(KitharaPlayerEvent.QueueEnded)
        transport.publish(transport.state.value.copy(rate = 0f))
        idle()
        assertEquals(Player.STATE_ENDED, player.playbackState)
        assertFalse(player.isPlaying)

        player.play()
        idle()
        assertEquals(Player.STATE_READY, player.playbackState)
        assertTrue(player.isPlaying)
    }

    @Test
    fun media3CommandsRouteToTheTransport() {
        val transport = FakeTransport()
        val items = listOf(
            track("alpha", "one.mp3"),
            track("beta", "two.mp3"),
            track("gamma", "three.mp3"),
        )
        transport.show(items, items[0].id, PlayerState(status = PlayerStatus.ReadyToPlay))
        val adapter = openAdapter(transport)
        val player = adapter.media3Player

        player.play()
        idle()
        assertEquals(1, transport.playCount)
        assertEquals(1f, transport.state.value.rate, 0f)
        assertTrue(player.isPlaying)

        player.pause()
        idle()
        assertEquals(1, transport.pauseCount)
        assertEquals(0f, transport.state.value.rate, 0f)
        assertFalse(player.isPlaying)

        player.seekTo(42_000L)
        idle()
        assertEquals(42.0, transport.seeks.single(), 0.0)
        assertEquals(42_000L, player.currentPosition)
        assertEquals(42.0, transport.state.value.currentTime, 0.0)

        player.seekToNext()
        idle()
        assertEquals(1, transport.nextCount)
        assertEquals(items[1].id, player.currentMediaItem?.mediaId)

        player.seekToPrevious()
        idle()
        assertEquals(1, transport.previousCount)
        assertEquals(items[0].id, player.currentMediaItem?.mediaId)

        player.seekTo(2, 0L)
        idle()
        assertEquals(listOf(2), transport.selectedIndices)
        assertEquals(2, player.currentMediaItemIndex)
        assertEquals(items[2].id, transport.currentItemId)

        player.volume = 0.5f
        idle()
        assertEquals(0.5f, transport.volume, 0f)
        assertEquals(0.5f, player.volume, 0f)

        player.setPlaybackSpeed(1.5f)
        idle()
        assertEquals(1.5f, transport.playingRate, 0f)
        assertEquals(1.5f, player.playbackParameters.speed, 0f)

        player.stop()
        idle()
        assertEquals(1, transport.stopCount)
        assertTrue(transport.queueItems.isEmpty())
        assertEquals(0, player.mediaItemCount)
        assertEquals(Player.STATE_IDLE, player.playbackState)
    }

    @Test
    fun metadataProviderUpdatesCurrentItem() {
        val transport = FakeTransport()
        val item = track("alpha", "focus-track.mp3")
        transport.show(listOf(item), item.id, PlayerState(status = PlayerStatus.ReadyToPlay))
        var metadata = KitharaTrackMetadata(
            title = "First",
            artist = "Ada",
            albumTitle = "Album",
            artworkUri = Uri.parse("https://cdn.example/art.png"),
        )
        val adapter = openAdapter(transport, KitharaMediaMetadataProvider { _, _ -> metadata })
        val mediaMetadata = { adapter.media3Player.currentMediaItem?.mediaMetadata }

        assertEquals("First", mediaMetadata()?.title?.toString())
        assertEquals("Ada", mediaMetadata()?.artist?.toString())
        assertEquals("Album", mediaMetadata()?.albumTitle?.toString())
        assertEquals(Uri.parse("https://cdn.example/art.png"), mediaMetadata()?.artworkUri)

        metadata = metadata.copy(
            title = "Second",
            artist = "Grace",
            albumTitle = "Live",
            artworkUri = Uri.parse("https://cdn.example/art-2.png"),
        )
        adapter.invalidateMetadata()
        idle()

        assertEquals("Second", mediaMetadata()?.title?.toString())
        assertEquals("Grace", mediaMetadata()?.artist?.toString())
        assertEquals("Live", mediaMetadata()?.albumTitle?.toString())
        assertEquals(Uri.parse("https://cdn.example/art-2.png"), mediaMetadata()?.artworkUri)
    }

    @Test
    fun foregroundControllerRegistersSessionAndStartsService() {
        val transport = FakeTransport()
        val item = track("alpha", "focus-track.mp3")
        transport.show(listOf(item), item.id, PlayerState(status = PlayerStatus.ReadyToPlay))
        val adapter = openAdapter(transport)
        val controller = KitharaForegroundServiceController(
            application,
            TestKitharaMediaSessionService::class.java,
            adapter,
        )
        closeables += controller
        val service = TestKitharaMediaSessionService()

        assertSame(adapter.mediaSession, KitharaMediaSessionRegistry.activeSession())
        assertSame(adapter.mediaSession, service.onGetSession(testControllerInfo()))
        assertFalse(startedServiceNames().contains(serviceClassName()))

        adapter.media3Player.play()
        idle()
        assertTrue(startedServiceNames().contains(serviceClassName()))

        controller.close()
        idle()
        assertNull(KitharaMediaSessionRegistry.activeSession())
        assertNull(service.onGetSession(testControllerInfo()))
        assertEquals(
            serviceClassName(),
            Shadows.shadowOf(application).nextStoppedService?.component?.className,
        )
        controller.close()
    }

    private fun openAdapter(
        transport: MediaSessionTransport,
        metadataProvider: KitharaMediaMetadataProvider = KitharaMediaMetadataProvider.Default,
    ): KitharaMediaSessionAdapter {
        val adapter = KitharaMediaSessionAdapter(
            application,
            transport,
            metadataProvider = metadataProvider,
        )
        closeables += adapter
        idle()
        return adapter
    }

    private fun startedServiceNames(): List<String?> =
        Shadows.shadowOf(application).allStartedServices.map { it.component?.className }

    private fun serviceClassName(): String = TestKitharaMediaSessionService::class.java.name

    private fun idle() {
        Shadows.shadowOf(Looper.getMainLooper()).idle()
    }

    private fun testControllerInfo(): MediaSession.ControllerInfo =
        MediaSession.ControllerInfo.createTestOnlyControllerInfo(
            "com.kithara.media3.test",
            1,
            1,
            1,
            1,
            true,
            Bundle.EMPTY,
            true,
        )

    private class TestKitharaMediaSessionService : KitharaMediaSessionService()

    private class FakeTransport : MediaSessionTransport {
        private val stateFlow = MutableStateFlow(PlayerState())
        private val eventsFlow = MutableSharedFlow<KitharaPlayerEvent>(extraBufferCapacity = 16)
        private val queue = mutableListOf<QueueTrackSnapshot>()
        private var currentId: String? = null

        var playCount = 0
        var pauseCount = 0
        var stopCount = 0
        var nextCount = 0
        var previousCount = 0
        val seeks = mutableListOf<Double>()
        val selectedIndices = mutableListOf<Int>()

        override val state: StateFlow<PlayerState> = stateFlow.asStateFlow()
        override val events: SharedFlow<KitharaPlayerEvent> = eventsFlow.asSharedFlow()
        override val currentItemId: String?
            get() = currentId
        override val queueItems: List<QueueTrackSnapshot>
            get() = queue.toList()
        override var volume: Float = 1f
        override var isMuted: Boolean = false
        override var playingRate: Float = 1f

        fun show(items: List<QueueTrackSnapshot>, currentId: String?, snapshot: PlayerState) {
            queue.clear()
            queue.addAll(items)
            this.currentId = currentId
            stateFlow.value = snapshot
        }

        fun publish(snapshot: PlayerState) {
            stateFlow.value = snapshot
        }

        fun emit(event: KitharaPlayerEvent) {
            check(eventsFlow.tryEmit(event))
        }

        override fun play() {
            playCount += 1
            stateFlow.value = stateFlow.value.copy(
                rate = playingRate,
                status = PlayerStatus.ReadyToPlay,
            )
        }

        override fun pause() {
            pauseCount += 1
            stateFlow.value = stateFlow.value.copy(rate = 0f)
        }

        override fun stop() {
            stopCount += 1
            queue.clear()
            currentId = null
            stateFlow.value = PlayerState()
        }

        override fun seekToSeconds(seconds: Double) {
            seeks += seconds
            stateFlow.value = stateFlow.value.copy(currentTime = seconds)
        }

        override fun skipToNext() {
            nextCount += 1
            move(1)
        }

        override fun skipToPrevious() {
            previousCount += 1
            move(-1)
        }

        override fun selectQueueIndex(index: Int) {
            selectedIndices += index
            currentId = queue.getOrNull(index)?.id
            check(eventsFlow.tryEmit(KitharaPlayerEvent.CurrentItemChanged(currentId)))
        }

        private fun move(delta: Int) {
            val index = queue.indexOfFirst { it.id == currentId }
            val target = index + delta
            if (target !in queue.indices) {
                return
            }
            currentId = queue[target].id
            check(eventsFlow.tryEmit(KitharaPlayerEvent.CurrentItemChanged(currentId)))
        }
    }

    private companion object {
        private fun track(id: String, file: String): QueueTrackSnapshot = QueueTrackSnapshot(
            id = id,
            url = "https://cdn.example/audio/$file",
            durationSeconds = 180.0,
            isLiveStream = false,
        )
    }
}
