package com.kithara.media3

import android.app.PendingIntent
import android.content.Context
import android.os.Handler
import android.os.Looper
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.PlaybackParameters
import androidx.media3.common.Player
import androidx.media3.common.SimpleBasePlayer
import androidx.media3.common.SimpleBasePlayer.MediaItemData
import androidx.media3.common.SimpleBasePlayer.PositionSupplier
import androidx.media3.common.SimpleBasePlayer.State
import androidx.media3.session.MediaSession
import com.google.common.util.concurrent.Futures
import com.google.common.util.concurrent.ListenableFuture
import com.kithara.KitharaPlayer
import com.kithara.KitharaPlayerEvent
import com.kithara.PlayerState
import com.kithara.PlayerStatus
import java.util.concurrent.atomic.AtomicInteger
import kotlin.coroutines.CoroutineContext
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch

internal data class QueueTrackSnapshot(
    val id: String,
    val url: String,
    val durationSeconds: Double?,
    val isLiveStream: Boolean,
)

/**
 * Player operations a Media3 session may invoke.
 *
 * Implementations own the queue and playback snapshot. The session reads them
 * and does not keep a second copy.
 */
internal interface MediaSessionTransport {
    val state: StateFlow<PlayerState>
    val events: SharedFlow<KitharaPlayerEvent>
    val currentItemId: String?
    val queueItems: List<QueueTrackSnapshot>
    var volume: Float
    var isMuted: Boolean
    var playingRate: Float

    fun play()
    fun pause()
    fun stop()
    fun seekToSeconds(seconds: Double)
    fun skipToNext()
    fun skipToPrevious()
    fun selectQueueIndex(index: Int)
}

internal class KitharaPlayerTransport(
    private val player: KitharaPlayer,
) : MediaSessionTransport {
    override val state: StateFlow<PlayerState>
        get() = player.state

    override val events: SharedFlow<KitharaPlayerEvent>
        get() = player.events

    override val currentItemId: String?
        get() = player.currentAudioItem?.id

    override val queueItems: List<QueueTrackSnapshot>
        get() = player.items.map { item ->
            QueueTrackSnapshot(
                id = item.id,
                url = item.url,
                durationSeconds = item.duration ?: item.durationSec.takeIf { duration -> duration > 0.0 },
                isLiveStream = item.isLiveStream,
            )
        }

    override var volume: Float
        get() = player.volume
        set(value) {
            player.volume = value
        }

    override var isMuted: Boolean
        get() = player.isMuted
        set(value) {
            player.isMuted = value
        }

    override var playingRate: Float
        get() = player.playingRate
        set(value) {
            player.playingRate = value
        }

    override fun play() {
        player.play()
    }

    override fun pause() {
        player.pause()
    }

    override fun stop() {
        player.stop()
    }

    override fun seekToSeconds(seconds: Double) {
        player.seek(seconds) {}
    }

    override fun skipToNext() {
        player.next()
    }

    override fun skipToPrevious() {
        player.previous()
    }

    override fun selectQueueIndex(index: Int) {
        player.selectItem(index)
    }
}

/**
 * Publishes a [KitharaPlayer] queue through a Media3 [MediaSession].
 *
 * Construct and [close] on the player looper. Playback position, queue contents,
 * and transport commands stay on the player; this type only maps them.
 */
class KitharaMediaSessionAdapter internal constructor(
    context: Context,
    private val transport: MediaSessionTransport,
    sessionId: String = nextDefaultSessionId(),
    sessionActivity: PendingIntent? = null,
    private val metadataProvider: KitharaMediaMetadataProvider = KitharaMediaMetadataProvider.Default,
    private val looper: Looper = Looper.getMainLooper(),
) : AutoCloseable {
    constructor(
        context: Context,
        player: KitharaPlayer,
        sessionId: String = nextDefaultSessionId(),
        sessionActivity: PendingIntent? = null,
        metadataProvider: KitharaMediaMetadataProvider = KitharaMediaMetadataProvider.Default,
        looper: Looper = Looper.getMainLooper(),
    ) : this(
        context,
        KitharaPlayerTransport(player),
        sessionId,
        sessionActivity,
        metadataProvider,
        looper,
    )

    private val handler = Handler(looper)
    private val dispatcher = LooperCoroutineDispatcher(handler, looper)
    private val scope = CoroutineScope(SupervisorJob() + dispatcher)

    @Volatile
    private var closed = false

    private val basePlayer = KitharaSimpleBasePlayer()

    /** Media3 [Player] backed by the Kithara transport. */
    val media3Player: Player = basePlayer

    /** Session bound to [media3Player]. */
    val mediaSession: MediaSession = MediaSession.Builder(context.applicationContext, media3Player)
        .setId(sessionId)
        .apply {
            if (sessionActivity != null) {
                setSessionActivity(sessionActivity)
            }
        }
        .build()

    /** Republishes the current queue metadata on [looper]. */
    fun invalidateMetadata() {
        handler.post { basePlayer.refresh() }
    }

    /** Releases the Media3 session. Safe to call more than once. */
    override fun close() {
        if (closed) {
            return
        }
        closed = true
        scope.cancel()
        mediaSession.release()
    }

    private inner class KitharaSimpleBasePlayer : SimpleBasePlayer(looper) {
        private var queueEnded = false
        private var observedItemId: String? = null
        private var observedRate = 0f

        init {
            scope.launch {
                transport.state.collect { snapshot ->
                    noteState(snapshot)
                    handler.post { refresh() }
                }
            }
            scope.launch {
                transport.events.collect { event ->
                    noteEvent(event)
                    handler.post { refresh() }
                }
            }
        }

        fun refresh() {
            if (!closed) {
                invalidateState()
            }
        }

        override fun getState(): State {
            val snapshot = transport.state.value
            val queue = transport.queueItems
            val index = currentIndex(queue)
            val playlist = queue.map { item ->
                val seconds = if (item.id == transport.currentItemId) {
                    snapshot.duration ?: item.durationSeconds
                } else {
                    item.durationSeconds
                }
                mediaItemData(item, seconds)
            }
            val positionMs = (snapshot.currentTime * 1000.0).toLong().coerceAtLeast(0L)
            val bufferedPositionMs = snapshot.loadedRanges
                .maxOfOrNull { ((it.start + it.duration) * 1000.0).toLong() }
                ?.coerceAtLeast(positionMs)
                ?: positionMs
            val reportedRate = if (snapshot.rate > 0f) snapshot.rate else transport.playingRate
            val speed = reportedRate.takeIf { it.isFinite() && it > 0f } ?: 1f
            val volume = if (transport.isMuted) 0f else transport.volume.coerceIn(0f, 1f)
            return State.Builder()
                .setAvailableCommands(commands(queue.size, index))
                .setPlayWhenReady(snapshot.rate > 0f, Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST)
                .setPlaybackState(playbackState(snapshot, queue.isEmpty()))
                .setPlaylist(playlist)
                .setCurrentMediaItemIndex(index)
                .setContentPositionMs(positionMs)
                .setContentBufferedPositionMs(PositionSupplier.getConstant(bufferedPositionMs))
                .setPlaybackParameters(PlaybackParameters(speed))
                .setVolume(volume)
                .build()
        }

        override fun handleSetPlayWhenReady(playWhenReady: Boolean): ListenableFuture<*> {
            if (playWhenReady) {
                queueEnded = false
                transport.play()
            } else {
                transport.pause()
            }
            return Futures.immediateVoidFuture()
        }

        override fun handleStop(): ListenableFuture<*> {
            transport.stop()
            return Futures.immediateVoidFuture()
        }

        override fun handleSeek(
            mediaItemIndex: Int,
            positionMs: Long,
            seekCommand: Int,
        ): ListenableFuture<*> {
            when (seekCommand) {
                Player.COMMAND_SEEK_TO_NEXT,
                Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM,
                -> transport.skipToNext()
                Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM -> transport.skipToPrevious()
                Player.COMMAND_SEEK_TO_PREVIOUS ->
                    if (currentIndex(transport.queueItems) > 0) {
                        transport.skipToPrevious()
                    } else {
                        transport.seekToSeconds(0.0)
                    }
                else -> seekWithinQueue(mediaItemIndex, positionMs)
            }
            return Futures.immediateVoidFuture()
        }

        override fun handleSetVolume(volume: Float, volumeOperationType: Int): ListenableFuture<*> {
            val clamped = volume.coerceIn(0f, 1f)
            if (clamped > 0f && transport.isMuted) {
                transport.isMuted = false
            }
            transport.volume = clamped
            return Futures.immediateVoidFuture()
        }

        override fun handleSetPlaybackParameters(
            playbackParameters: PlaybackParameters,
        ): ListenableFuture<*> {
            transport.playingRate = playbackParameters.speed
            return Futures.immediateVoidFuture()
        }

        private fun noteState(snapshot: PlayerState) {
            val itemId = transport.currentItemId
            if (itemId != observedItemId) {
                queueEnded = false
                observedItemId = itemId
            }
            if (observedRate <= 0f && snapshot.rate > 0f) {
                queueEnded = false
            }
            observedRate = snapshot.rate
        }

        private fun noteEvent(event: KitharaPlayerEvent) {
            when (event) {
                KitharaPlayerEvent.QueueEnded -> queueEnded = true
                is KitharaPlayerEvent.CurrentItemChanged -> {
                    queueEnded = false
                    observedItemId = event.itemId
                }
                KitharaPlayerEvent.AudioFocusDenied,
                is KitharaPlayerEvent.AudioRouteChanged,
                is KitharaPlayerEvent.TrackMetadataChanged,
                is KitharaPlayerEvent.QueueItemRemoved,
                is KitharaPlayerEvent.TrackStatusChanged,
                is KitharaPlayerEvent.CrossfadeSettingsChanged,
                is KitharaPlayerEvent.PlaybackOrderChanged,
                is KitharaPlayerEvent.ActionAtItemEndChanged,
                is KitharaPlayerEvent.SynchronizationChanged,
                is KitharaPlayerEvent.SessionTempoChanged,
                -> Unit
            }
        }

        private fun seekWithinQueue(mediaItemIndex: Int, positionMs: Long) {
            val queue = transport.queueItems
            val index = currentIndex(queue)
            if (
                mediaItemIndex != C.INDEX_UNSET &&
                mediaItemIndex != index &&
                mediaItemIndex in queue.indices
            ) {
                transport.selectQueueIndex(mediaItemIndex)
                if (positionMs > 0L && positionMs != C.TIME_UNSET) {
                    transport.seekToSeconds(positionMs / 1000.0)
                }
            } else if (positionMs != C.TIME_UNSET) {
                transport.seekToSeconds(positionMs.coerceAtLeast(0L) / 1000.0)
            } else {
                transport.seekToSeconds(0.0)
            }
        }

        private fun currentIndex(queue: List<QueueTrackSnapshot>): Int {
            if (queue.isEmpty()) {
                return C.INDEX_UNSET
            }
            val itemId = transport.currentItemId ?: return 0
            val index = queue.indexOfFirst { it.id == itemId }
            return if (index >= 0) index else 0
        }

        private fun playbackState(snapshot: PlayerState, queueEmpty: Boolean): Int = when {
            queueEnded -> Player.STATE_ENDED
            queueEmpty -> Player.STATE_IDLE
            snapshot.status == PlayerStatus.ReadyToPlay || snapshot.rate > 0f -> Player.STATE_READY
            snapshot.status == PlayerStatus.Failed -> Player.STATE_IDLE
            else -> Player.STATE_BUFFERING
        }

        private fun commands(queueSize: Int, index: Int): Player.Commands {
            val builder = Player.Commands.Builder()
                .addAll(
                    Player.COMMAND_PLAY_PAUSE,
                    Player.COMMAND_STOP,
                    Player.COMMAND_GET_CURRENT_MEDIA_ITEM,
                    Player.COMMAND_GET_TIMELINE,
                    Player.COMMAND_GET_METADATA,
                    Player.COMMAND_GET_VOLUME,
                    Player.COMMAND_SET_VOLUME,
                    Player.COMMAND_SET_SPEED_AND_PITCH,
                )
            if (queueSize == 0) {
                return builder.build()
            }
            builder.addAll(
                Player.COMMAND_SEEK_IN_CURRENT_MEDIA_ITEM,
                Player.COMMAND_SEEK_TO_DEFAULT_POSITION,
                Player.COMMAND_SEEK_TO_MEDIA_ITEM,
                Player.COMMAND_SEEK_TO_PREVIOUS,
                Player.COMMAND_SEEK_TO_NEXT,
            )
            if (index in 0 until queueSize - 1) {
                builder.add(Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM)
            }
            if (index > 0) {
                builder.add(Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM)
            }
            return builder.build()
        }

        private fun mediaItemData(
            item: QueueTrackSnapshot,
            seconds: Double?,
        ): MediaItemData {
            val metadata = metadataFor(item)
            val mediaItem = MediaItem.Builder()
                .setMediaId(item.id)
                .setUri(item.url)
                .setMediaMetadata(metadata)
                .build()
            return MediaItemData.Builder(item.id)
                .setMediaItem(mediaItem)
                .setMediaMetadata(metadata)
                .setDurationUs(durationUs(seconds))
                .apply {
                    if (item.isLiveStream) {
                        setLiveConfiguration(MediaItem.LiveConfiguration.UNSET)
                    }
                }
                .build()
        }

        private fun metadataFor(item: QueueTrackSnapshot): MediaMetadata {
            val resolved = metadataProvider.resolve(item.id, item.url)
            return MediaMetadata.Builder()
                .setTitle(resolved.title)
                .setArtist(resolved.artist)
                .setAlbumTitle(resolved.albumTitle)
                .setArtworkUri(resolved.artworkUri)
                .build()
        }

        private fun durationUs(seconds: Double?): Long {
            if (seconds == null || !seconds.isFinite() || seconds <= 0.0) {
                return C.TIME_UNSET
            }
            return (seconds * 1_000_000.0).toLong()
        }
    }

    private companion object {
        private val NEXT_SESSION_ID = AtomicInteger()

        private fun nextDefaultSessionId(): String =
            "kithara-session-${NEXT_SESSION_ID.incrementAndGet()}"
    }
}

private class LooperCoroutineDispatcher(
    private val handler: Handler,
    private val looper: Looper,
) : CoroutineDispatcher() {
    override fun isDispatchNeeded(context: CoroutineContext): Boolean = Looper.myLooper() != looper

    override fun dispatch(context: CoroutineContext, block: Runnable) {
        handler.post(block)
    }
}
