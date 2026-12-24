package com.kithara

import com.kithara.ffi.AudioPlayer as FfiAudioPlayer
import com.kithara.ffi.FfiException
import com.kithara.ffi.FfiActionAtItemEnd
import com.kithara.ffi.FfiCrossfadeCurve
import com.kithara.ffi.FfiCrossfadeLength
import com.kithara.ffi.FfiCrossfadeSettings
import com.kithara.ffi.FfiInterruptionKind
import com.kithara.ffi.FfiKeyOptions
import com.kithara.ffi.FfiKeyProcessor
import com.kithara.ffi.FfiKeyRule
import com.kithara.ffi.FfiPlayerConfig
import com.kithara.ffi.FfiPlayerEvent
import com.kithara.ffi.FfiPlaybackOrder
import com.kithara.ffi.FfiPlayerStatus
import com.kithara.ffi.FfiTrackStatus
import com.kithara.ffi.FfiTransition
import com.kithara.ffi.PlayerObserver
import com.kithara.ffi.SeekCallback
import com.kithara.ffi.drmLowercaseHexSalt
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/**
 * Queue-based audio player.
 *
 * Observe [state] for reactive updates, or read convenience accessors for the
 * latest snapshot. Call [Kithara.initialize] before creating any instance.
 * Close the player when it is no longer needed, or manage its lifetime with `use`.
 *
 * ```kotlin
 * val player = KitharaPlayer()
 * val item = KitharaPlayerItem("https://example.com/audio.mp3")
 * player.insert(item)
 * player.play()
 * ```
 */
class KitharaPlayer(config: Config = Config()) : AutoCloseable {
    /**
     * A DRM rule binding a key processor to domain patterns (exact
     * `"example.com"`, wildcard `"*.example.com"`, or `"*"`). It can also set
     * headers and query params for matching key requests, and a salt for
     * [KeyProcessor.processKey].
     */
    data class KeyRule(
        val processor: KeyProcessor,
        val domains: List<String>,
        val headers: Map<String, String>? = null,
        val queryParams: Map<String, String>? = null,
        val salt: String? = null,
    ) {
        companion object {
            /** A match-any rule carrying a freshly generated lowercase-hex salt. */
            @JvmStatic
            fun wildcard(processor: KeyProcessor): KeyRule =
                KeyRule(processor = processor, domains = listOf("*"), salt = drmLowercaseHexSalt())
        }
    }

    /** Configuration for [KitharaPlayer] creation. */
    data class Config(
        val eqBandCount: Int = 10,
        val keyRules: List<KeyRule> = emptyList(),
        /** Shared asset store used by every item created by this player. */
        val store: AssetStore = Kithara.defaultStore,
        val authToken: String = "",
        val playingRate: Float = 1.0f,
        val playbackOrder: PlaybackOrder = PlaybackOrder.Sequential,
        val actionAtItemEnd: ActionAtItemEnd = ActionAtItemEnd.Advance,
        val crossfadeSettings: CrossfadeSettings = CrossfadeSettings(),
        /** Audio-focus ownership for this player. */
        val audioFocusPolicy: AudioFocusPolicy = AudioFocusPolicy.Auto,
        /** When false, the player never requests audio focus. */
        val audioFocusEnabled: Boolean = true,
        /** Pause when the audio output is about to become noisy, such as headphones unplugging. */
        val pauseOnBecomingNoisy: Boolean = true,
        /** Multiplier applied to the user volume while another app ducks this player. Finite, from 0 to 1. */
        val duckVolumeFactor: Float = 0.2f,
    ) {
        init {
            require(duckVolumeFactor.isFinite() && duckVolumeFactor in 0f..1f) {
                "duckVolumeFactor must be finite and in 0..1"
            }
        }
    }

    private val inner: FfiAudioPlayer = FfiAudioPlayer(
        config.toFfi()
    )
    private val eventsFlow = MutableSharedFlow<KitharaPlayerEvent>(extraBufferCapacity = 16)
    private val stateFlow = MutableStateFlow(PlayerState())

    @Volatile
    private var playActive: Boolean = false

    @Volatile
    private var closed: Boolean = false

    private val audioLifecycle = AudioLifecycleController(
        audioFocusPolicy = config.audioFocusPolicy,
        audioFocusEnabled = config.audioFocusEnabled,
        pauseOnBecomingNoisy = config.pauseOnBecomingNoisy,
        duckVolumeFactor = config.duckVolumeFactor,
        platform = Kithara.applicationContext?.let(::SystemAndroidAudioPlatform),
        hooks = PlayerAudioHooks(),
        initialUserVolume = inner.volume().takeIf { it.isFinite() }?.coerceIn(0f, 1f) ?: 1.0f,
    )
    private val observer = PlayerObserverBridge()

    init {
        inner.setObserver(observer)
    }

    /** Releases the native player and its Host slot. Safe to call more than once. */
    @Synchronized
    override fun close() {
        if (closed) return
        closed = true
        try {
            audioLifecycle.onClose()
        } finally {
            inner.close()
        }
    }

    /**
     * Full player state as a single observable snapshot.
     */
    val state: StateFlow<PlayerState> = stateFlow.asStateFlow()

    /**
     * One-shot player events: item changes, playback completion, and failures.
     */
    val events: SharedFlow<KitharaPlayerEvent> = eventsFlow.asSharedFlow()

    /** Current playback time in seconds. */
    val currentTime: Double
        get() = state.value.currentTime

    /** Current playback rate. */
    val rate: Float
        get() = state.value.rate

    /** Current player status. */
    val status: PlayerStatus
        get() = state.value.status

    /** Current item duration in seconds, if known. */
    val duration: Double?
        get() = state.value.duration

    /**
     * Playing item, or `null` if the queue is empty. Mirrors
     * the iOS `AudioPlayerProtocol.currentAudioItem`.
     */
    val currentAudioItem: KitharaPlayerItem?
        get() = inner.currentItem()?.let { KitharaPlayerItem(it) }

    /** Last loaded ranges reported by the underlying resource. */
    val loadedRanges: List<ItemLoadedRange>
        get() = state.value.loadedRanges

    /** Last player error, if any. */
    val error: KitharaError?
        get() = state.value.error

    /**
     * Current queue in native order.
     *
     * @throws IllegalStateException once [close] has returned.
     */
    val items: List<KitharaPlayerItem>
        get() {
            check(!closed) { "player is closed" }
            return liveItems()
        }

    /**
     * Queue snapshot for internal readers that can run after [close]. A close
     * races the native observer callbacks, and a throw from a callback becomes a
     * native unexpected-error status, so those readers observe an empty queue.
     */
    private fun liveItems(): List<KitharaPlayerItem> =
        if (closed) emptyList() else inner.items().map { KitharaPlayerItem(it) }

    /**
     * Target playback speed used by [play]. While the player is
     * playing, [rate] equals this; on pause [rate] falls to `0`.
     * Mirrors the iOS `AudioPlayerProtocol.playingRate`. Setting a rate the
     * player refuses, such as one that is not a finite number, throws
     * [KitharaError] and leaves the value as it was.
     */
    var playingRate: Float
        get() = inner.playingRate()
        set(value) {
            ffiCall { inner.setPlayingRate(value) }
        }

    /** Applied per-occurrence alignment from the native linked owner. */
    val synchronization: PlayerSynchronization
        get() = inner.syncSnapshot().toPublic(items)

    /** Applied pitch holding; false when renderer controls are unavailable. */
    val keyLock: Boolean
        get() = inner.syncSnapshot().keyLock ?: false

    /** Requests alignment on this queue. Synchronization starts off by default. */
    @Throws(KitharaError::class)
    fun setSync(enabled: Boolean) {
        try {
            inner.setSync(enabled)
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
    }

    /** Reads the shared Host's confirmed tempo in BPM. */
    @Throws(KitharaError::class)
    fun sessionTempo(): Double = try {
        inner.sessionTempo()
    } catch (error: FfiException) {
        throw KitharaError.fromFfi(error)
    }

    /** Changes the process Host tempo, independently of track selection. */
    @Throws(KitharaError::class)
    fun setSessionTempo(beatsPerMinute: Double) {
        try {
            inner.setSessionTempo(beatsPerMinute)
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
    }

    /** Changes pitch holding for current and later items. */
    @Throws(KitharaError::class)
    fun setKeyLock(enabled: Boolean) {
        try {
            inner.setKeyLock(enabled)
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
    }

    /** Samples the native renderer's accepted crossfade gain law. */
    @Throws(KitharaError::class)
    fun crossfadeGains(progress: Float): CrossfadeGains = try {
        inner.crossfadeGains(progress).let { CrossfadeGains(it.outgoing, it.incoming) }
    } catch (error: FfiException) {
        throw KitharaError.fromFfi(error)
    }

    var crossfadeSettings: CrossfadeSettings
        get() = inner.crossfadeSettings().toPublic()
        set(value) { inner.setCrossfadeSettings(value.toFfi()) }

    var playbackOrder: PlaybackOrder
        get() = inner.playbackOrder().toPublic()
        set(value) { inner.setPlaybackOrder(value.toFfi()) }

    var actionAtItemEnd: ActionAtItemEnd
        get() = inner.actionAtItemEnd().toPublic()
        set(value) { inner.setActionAtItemEnd(value.toFfi()) }

    /**
     * User volume scalar from 0.0 to 1.0.
     * While ducked, the engine hears a scaled value and this property stays at the user level.
     * A refused change throws [KitharaError].
     */
    var volume: Float
        get() = audioLifecycle.userVolume
        set(value) {
            ffiCall {
                audioLifecycle.updateUserVolume(value) { effective ->
                    inner.setVolume(effective)
                }
            }
        }

    /** Opens a reader of this player's output peaks, after its volume and mute. Close it when done. */
    @Throws(KitharaError::class)
    fun openOutputMeter(): OutputMeter =
        ffiCall { OutputMeter(inner.openOutputMeter()) }

    /** Mute state; a refused change throws [KitharaError]. */
    var isMuted: Boolean
        get() = inner.isMuted()
        set(value) {
            ffiCall { inner.setMuted(value) }
        }

    /** Starts or resumes playback, requesting audio focus when that policy is enabled. */
    fun play() {
        audioLifecycle.onUserPlay()
    }

    /** Pauses playback. */
    fun pause() {
        audioLifecycle.onUserPause()
    }

    /**
     * Stop playback, clear the queue, and reset the current-item slot.
     * Mirrors `AVPlayer.stop` semantics.
     */
    fun stop() {
        audioLifecycle.onUserStop()
        inner.stop()
    }

    /**
     * Get EQ gain for a specific band.
     * @param band The band index (0-based).
     */
    fun getEqGain(band: Int): Float {
        return inner.eqGain(band.toUInt())
    }

    /**
     * Set EQ gain for a specific band.
     * @param band The band index (0-based).
     * @param gainDb The gain in decibels.
     */
    @Throws(KitharaError::class)
    fun setEqGain(band: Int, gainDb: Float) {
        ffiCall { inner.setEqGain(band.toUInt(), gainDb) }
    }

    /**
     * Reset all EQ bands to 0 dB.
     */
    @Throws(KitharaError::class)
    fun resetEq() {
        ffiCall { inner.resetEq() }
    }

    /**
     * Set the ABR mode.
     */
    fun setAbrMode(mode: com.kithara.ffi.FfiAbrMode) {
        inner.setAbrMode(mode)
    }

    /**
     * Skip to the next item in the queue. No-op if already on the last
     * item or the queue is empty.
     */
    @Throws(KitharaError::class)
    fun next(transition: Transition = Transition.Cut) {
        mutateQueue { inner.next(transition.toFfi()) }
    }

    @Throws(KitharaError::class)
    fun previous() {
        mutateQueue { inner.returnToPreviousItem() }
    }

    /**
     * Configure the auth token sent on every player HTTP request. Pass
     * an empty string to clear.
     */
    fun setupNetwork(authToken: String) {
        inner.setupNetwork(authToken)
    }

    /**
     * Per-network bitrate ceilings (bits/sec). Pass `0.0` for either
     * argument to lift that limit.
     */
    fun updatePeakBitrate(wifi: Double, cellular: Double) {
        inner.updatePeakBitrate(wifi, cellular)
    }

    /**
     * Register a runtime DRM key decryptor on every host (default
     * `"*"` wildcard). The lambda receives the encrypted key bytes
     * plus the player-generated salt that was attached to outgoing
     * requests under `X-Encrypted-Key`. Returning `null` preserves
     * the input ciphertext unchanged.
     */
    fun setupHlsAes(keyDecryptor: (key: ByteArray, salt: String) -> ByteArray?) {
        inner.setupHlsAes(BridgedKeyProcessor(keyDecryptor))
    }

    /**
     * Register a runtime DRM key processor with explicit rule control.
     */
    fun setupHlsAes(rule: KeyRule) {
        inner.setupHlsAesWithRule(rule.toFfiKeyRule())
    }

    /**
     * Seek the current item to the given position in seconds.
     *
     * @param seconds Target playback position in seconds from the item start.
     * @param tolerance Optional landing-tolerance (advisory).
     * @param onComplete Called with `true` if seek succeeded, `false` otherwise.
     */
    fun seek(seconds: Double, tolerance: Double? = null, onComplete: (Boolean) -> Unit) {
        inner.seek(seconds, tolerance, SeekCallbackAdapter(onComplete))
    }

    /**
     * Inserts an item after [after], or at the head of the queue when
     * [after] is null. Use [append] to add to the tail.
     */
    @Throws(KitharaError::class)
    fun insert(item: KitharaPlayerItem, after: KitharaPlayerItem? = null) {
        mutateQueue { inner.insert(item.inner, after?.inner) }
    }

    /** Adds an item to the tail of the queue. */
    @Throws(KitharaError::class)
    fun append(item: KitharaPlayerItem) {
        mutateQueue { inner.append(item.inner) }
    }

    /** Removes an item from the queue. */
    @Throws(KitharaError::class)
    fun remove(item: KitharaPlayerItem) {
        mutateQueue { inner.remove(item.inner) }
    }

    /** Clears the queue. */
    fun removeAllItems() {
        inner.removeAllItems()
        refreshQueueSnapshot()
    }

    /** Select the item at the given position of [items]. */
    @Throws(KitharaError::class)
    fun selectItem(at: Int, transition: Transition = Transition.Cut) {
        val item = items.getOrNull(at)
            ?: throw KitharaError.InvalidArgument("item index $at out of range")
        selectItem(item, transition)
    }

    /** Select an item by identity (AVQueuePlayer-style). */
    @Throws(KitharaError::class)
    fun selectItem(item: KitharaPlayerItem, transition: Transition = Transition.Cut) {
        mutateQueue { inner.select(item.inner, transition.toFfi()) }
    }

    private inline fun <T> ffiCall(block: () -> T): T {
        try {
            return block()
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
    }

    private inline fun ffiIgnore(block: () -> Unit) {
        try {
            block()
        } catch (_: FfiException) {
        }
    }

    private inline fun mutateQueue(block: () -> Unit) {
        ffiCall(block)
        refreshQueueSnapshot()
    }

    private fun refreshQueueSnapshot() {
        stateFlow.update { it.copy(items = liveItems()) }
    }

    private inner class PlayerAudioHooks : AudioPlayerHooks {
        override val isCurrentlyPlaying: Boolean
            get() = playActive || state.value.rate > 0f

        override fun startEnginePlayback() {
            playActive = true
            inner.play()
        }

        override fun pauseEnginePlayback() {
            playActive = false
            inner.pause()
        }

        override fun applyEngineVolume(effectiveVolume: Float) {
            ffiIgnore { inner.setVolume(effectiveVolume) }
        }

        override fun onInterruptionBegan() {
            inner.notifyInterruption(FfiInterruptionKind.Began)
        }

        override fun onInterruptionEnded(shouldResume: Boolean) {
            inner.notifyInterruption(FfiInterruptionKind.Ended(shouldResume))
        }

        override fun onAudioRouteChanged(reason: String) {
            ffiIgnore { inner.notifyAudioRouteChanged(reason) }
            eventsFlow.tryEmit(KitharaPlayerEvent.AudioRouteChanged(reason))
        }

        override fun onAudioFocusDenied() {
            playActive = false
            eventsFlow.tryEmit(KitharaPlayerEvent.AudioFocusDenied)
        }
    }

    private inner class PlayerObserverBridge : PlayerObserver {
        override fun onEvent(event: FfiPlayerEvent) {
            when (event) {
                is FfiPlayerEvent.TimeChanged ->
                    stateFlow.update { it.copy(currentTime = event.seconds) }

                is FfiPlayerEvent.RateChanged -> {
                    stateFlow.update { it.copy(rate = event.rate) }
                    if (event.rate > 0f) {
                        playActive = true
                    }
                }

                is FfiPlayerEvent.DurationChanged ->
                    stateFlow.update { it.copy(duration = event.seconds) }

                is FfiPlayerEvent.BufferedDurationChanged ->
                    stateFlow.update {
                        it.copy(
                            loadedRanges = listOf(
                                ItemLoadedRange(start = 0.0, duration = event.seconds)
                            )
                        )
                    }

                is FfiPlayerEvent.StatusChanged -> {
                    stateFlow.update { it.copy(status = event.status.toPlayerStatus()) }
                    if (event.status == FfiPlayerStatus.FAILED) {
                        playActive = false
                        audioLifecycle.onPlaybackEnded()
                    }
                }

                is FfiPlayerEvent.Error ->
                    stateFlow.update { it.copy(error = KitharaError.Internal(event.error)) }

                is FfiPlayerEvent.CurrentItemChanged -> {
                    refreshQueueSnapshot()
                    eventsFlow.tryEmit(KitharaPlayerEvent.CurrentItemChanged(event.itemId?.toString()))
                }

                is FfiPlayerEvent.TrackMetadataChanged ->
                    eventsFlow.tryEmit(KitharaPlayerEvent.TrackMetadataChanged(event.itemId.toString()))

                is FfiPlayerEvent.TrackStatusChanged ->
                    eventsFlow.tryEmit(
                        KitharaPlayerEvent.TrackStatusChanged(
                            event.itemId.toString(),
                            event.status.toTrackStatus(),
                        )
                    )

                is FfiPlayerEvent.QueueEnded -> {
                    playActive = false
                    audioLifecycle.onPlaybackEnded()
                    refreshQueueSnapshot()
                    eventsFlow.tryEmit(KitharaPlayerEvent.QueueEnded)
                }

                is FfiPlayerEvent.CrossfadeSettingsChanged ->
                    eventsFlow.tryEmit(KitharaPlayerEvent.CrossfadeSettingsChanged(event.settings.toPublic()))

                is FfiPlayerEvent.PlaybackOrderChanged ->
                    eventsFlow.tryEmit(KitharaPlayerEvent.PlaybackOrderChanged(event.order.toPublic()))

                is FfiPlayerEvent.ActionAtItemEndChanged ->
                    eventsFlow.tryEmit(KitharaPlayerEvent.ActionAtItemEndChanged(event.action.toPublic()))

                is FfiPlayerEvent.TrackAdded,
                is FfiPlayerEvent.TrackRemoved,
                is FfiPlayerEvent.CurrentItemAdvanced -> refreshQueueSnapshot()

                is FfiPlayerEvent.SynchronizationChanged -> {
                    val synchronization = event.state.toPublic(liveItems())
                    stateFlow.update { it.copy(synchronization = synchronization) }
                    eventsFlow.tryEmit(KitharaPlayerEvent.SynchronizationChanged(synchronization))
                }

                is FfiPlayerEvent.SessionTempoChanged -> {
                    stateFlow.update { it.copy(sessionTempo = event.beatsPerMinute) }
                    eventsFlow.tryEmit(KitharaPlayerEvent.SessionTempoChanged(event.beatsPerMinute))
                }

                // Per-track failure is surfaced via TrackStatusChanged(Failed) and item-side DidFail.
                is FfiPlayerEvent.ItemDidFail,
                is FfiPlayerEvent.TimeControlStatusChanged,
                is FfiPlayerEvent.VolumeChanged,
                is FfiPlayerEvent.MuteChanged,
                is FfiPlayerEvent.ItemDidPlayToEnd,
                is FfiPlayerEvent.CrossfadeStarted,
                is FfiPlayerEvent.TrackLoadFailed,
                is FfiPlayerEvent.RepeatModeChanged,
                is FfiPlayerEvent.NextTrackReady,
                is FfiPlayerEvent.EngineStarted,
                is FfiPlayerEvent.EngineStopped,
                is FfiPlayerEvent.CrossfadeCompleted,
                is FfiPlayerEvent.CrossfadeCancelled,
                is FfiPlayerEvent.MasterVolumeChanged,
                is FfiPlayerEvent.AudioRouteChanged,
                is FfiPlayerEvent.DjBpmDetected,
                is FfiPlayerEvent.DjKeylockChanged,
                is FfiPlayerEvent.DjStretchBackendChanged,
                is FfiPlayerEvent.AssetCommitted,
                is FfiPlayerEvent.AssetFailed,
                is FfiPlayerEvent.AssetEvicted -> Unit
            }
        }
    }

    private class SeekCallbackAdapter(
        private val callback: (Boolean) -> Unit,
    ) : SeekCallback {
        override fun onComplete(finished: Boolean) {
            callback(finished)
        }
    }
}

private fun FfiPlayerStatus.toPlayerStatus(): PlayerStatus = when (this) {
    FfiPlayerStatus.READY_TO_PLAY -> PlayerStatus.ReadyToPlay
    FfiPlayerStatus.FAILED -> PlayerStatus.Failed
    FfiPlayerStatus.UNKNOWN -> PlayerStatus.Unknown
}

private fun FfiTrackStatus.toTrackStatus(): TrackStatus = when (this) {
    is FfiTrackStatus.Pending -> TrackStatus.Pending
    is FfiTrackStatus.Loading -> TrackStatus.Loading
    is FfiTrackStatus.Slow -> TrackStatus.Slow
    is FfiTrackStatus.Loaded -> TrackStatus.Loaded
    is FfiTrackStatus.Failed -> TrackStatus.Failed(failure.toPublic())
    is FfiTrackStatus.Consumed -> TrackStatus.Consumed
    is FfiTrackStatus.Cancelled -> TrackStatus.Cancelled
}

private fun Transition.toFfi(): FfiTransition = when (this) {
    is Transition.Cut -> FfiTransition.Cut
    is Transition.Crossfade -> FfiTransition.Crossfade
    is Transition.CrossfadeWith -> FfiTransition.CrossfadeWith(settings.toFfi())
}

internal fun CrossfadeLength.toFfi(): FfiCrossfadeLength = when (this) {
    is CrossfadeLength.Seconds -> FfiCrossfadeLength.Seconds(value)
    is CrossfadeLength.Bars -> FfiCrossfadeLength.Bars(value)
}
private fun FfiCrossfadeLength.toPublic(): CrossfadeLength = when (this) {
    is FfiCrossfadeLength.Seconds -> CrossfadeLength.Seconds(v1)
    is FfiCrossfadeLength.Bars -> CrossfadeLength.Bars(v1)
}
private fun CrossfadeSettings.toFfi() = FfiCrossfadeSettings(duration.toFfi(), curve.toFfi(), depth, position)
private fun FfiCrossfadeSettings.toPublic() = CrossfadeSettings(duration.toPublic(), curve.toPublic(), depth, position)
private fun CrossfadeCurve.toFfi() = when (this) {
    CrossfadeCurve.Linear -> FfiCrossfadeCurve.LINEAR
    CrossfadeCurve.EqualPower -> FfiCrossfadeCurve.EQUAL_POWER
}
private fun FfiCrossfadeCurve.toPublic() = when (this) {
    FfiCrossfadeCurve.LINEAR -> CrossfadeCurve.Linear
    FfiCrossfadeCurve.EQUAL_POWER -> CrossfadeCurve.EqualPower
    FfiCrossfadeCurve.UNKNOWN -> unknownFfi("crossfade curve")
}
private fun PlaybackOrder.toFfi() = when (this) {
    PlaybackOrder.Sequential -> FfiPlaybackOrder.SEQUENTIAL
    PlaybackOrder.Shuffle -> FfiPlaybackOrder.SHUFFLE
}
private fun FfiPlaybackOrder.toPublic() = when (this) {
    FfiPlaybackOrder.SEQUENTIAL -> PlaybackOrder.Sequential
    FfiPlaybackOrder.SHUFFLE -> PlaybackOrder.Shuffle
    FfiPlaybackOrder.UNKNOWN -> unknownFfi("playback order")
}
private fun ActionAtItemEnd.toFfi() = when (this) {
    ActionAtItemEnd.Advance -> FfiActionAtItemEnd.ADVANCE
    ActionAtItemEnd.Pause -> FfiActionAtItemEnd.PAUSE
    ActionAtItemEnd.None -> FfiActionAtItemEnd.NONE
}
private fun FfiActionAtItemEnd.toPublic() = when (this) {
    FfiActionAtItemEnd.ADVANCE -> ActionAtItemEnd.Advance
    FfiActionAtItemEnd.PAUSE -> ActionAtItemEnd.Pause
    FfiActionAtItemEnd.NONE -> ActionAtItemEnd.None
    FfiActionAtItemEnd.UNKNOWN -> unknownFfi("item-end action")
}

private fun unknownFfi(label: String): Nothing =
    throw IllegalStateException("unknown $label")

/**
 * Callback for processing (decrypting) HLS encryption keys.
 *
 * `salt` is the player-generated value attached to outgoing requests
 * under `X-Encrypted-Key`. Implementations that hold a pre-built
 * cipher can ignore the argument; implementations that derive the
 * cipher per-session must rebuild it from `salt` on every call.
 */
fun interface KeyProcessor {
    fun processKey(key: ByteArray, salt: String): ByteArray
}

private class BridgedKeyProcessor(
    private val process: (ByteArray, String) -> ByteArray?,
) : FfiKeyProcessor {
    constructor(processor: KeyProcessor) : this(process = processor::processKey)

    override fun processKey(key: ByteArray, salt: String): ByteArray = process(key, salt) ?: key
}

private fun KitharaPlayer.KeyRule.toFfiKeyRule(): FfiKeyRule = FfiKeyRule(
    processor = BridgedKeyProcessor(processor),
    headers = headers,
    queryParams = queryParams,
    domains = domains,
    salt = salt,
)

internal fun KitharaPlayer.Config.toFfi(): FfiPlayerConfig {
    return FfiPlayerConfig(
        keyOptions = FfiKeyOptions(rules = keyRules.map { it.toFfiKeyRule() }),
        store = store.inner,
        eqBandCount = eqBandCount.toUInt(),
        authToken = authToken,
        playingRate = playingRate,
        playbackOrder = playbackOrder.toFfi(),
        actionAtItemEnd = actionAtItemEnd.toFfi(),
        crossfadeSettings = crossfadeSettings.toFfi(),
    )
}
