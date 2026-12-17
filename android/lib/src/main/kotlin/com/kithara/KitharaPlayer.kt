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
     * A single DRM rule: a key processor bound to one or more domain
     * patterns (exact `"example.com"`, wildcard subdomain
     * `"*.example.com"`, or match-any `"*"`), plus optional headers /
     * query params sent with matching key requests, and an optional
     * per-rule salt forwarded to [KeyProcessor.processKey].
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
    override fun close() {
        audioLifecycle.onClose()
        inner.close()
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
     * Currently playing item, or `null` if the queue is empty. Mirrors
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

    /** Current queue in native order. */
    val items: List<KitharaPlayerItem>
        get() = inner.items().map { KitharaPlayerItem(it) }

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
            try {
                inner.setPlayingRate(value)
            } catch (error: FfiException) {
                throw KitharaError.fromFfi(error)
            }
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
        set(value) {
            inner.setCrossfadeSettings(value.toFfi())
        }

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
            try {
                audioLifecycle.updateUserVolume(value) { effective ->
                    inner.setVolume(effective)
                }
            } catch (error: FfiException) {
                throw KitharaError.fromFfi(error)
            }
        }

    /** Opens a reader of this player's output peaks, after its volume and mute. Close it when done. */
    @Throws(KitharaError::class)
    fun openOutputMeter(): OutputMeter =
        try {
            OutputMeter(inner.openOutputMeter())
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }

    /** Mute state; a refused change throws [KitharaError]. */
    var isMuted: Boolean
        get() = inner.isMuted()
        set(value) {
            try {
                inner.setMuted(value)
            } catch (error: FfiException) {
                throw KitharaError.fromFfi(error)
            }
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
        try {
            inner.setEqGain(band.toUInt(), gainDb)
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
    }

    /**
     * Reset all EQ bands to 0 dB.
     */
    @Throws(KitharaError::class)
    fun resetEq() {
        try {
            inner.resetEq()
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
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
        try { inner.next(transition.toFfi()) } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
        refreshQueueSnapshot()
    }

    @Throws(KitharaError::class)
    fun previous() {
        try { inner.returnToPreviousItem() } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
        refreshQueueSnapshot()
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
        inner.setupHlsAes(ClosureKeyProcessorBridge(keyDecryptor))
    }

    /**
     * Register a runtime DRM key processor with explicit rule control.
     */
    fun setupHlsAes(rule: KeyRule) {
        inner.setupHlsAesWithRule(
            FfiKeyRule(
                processor = KeyProcessorBridge(rule.processor),
                headers = rule.headers,
                queryParams = rule.queryParams,
                domains = rule.domains,
                salt = rule.salt,
            )
        )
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
        try {
            inner.insert(item.inner, after?.inner)
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
        refreshQueueSnapshot()
    }

    /** Adds an item to the tail of the queue. */
    @Throws(KitharaError::class)
    fun append(item: KitharaPlayerItem) {
        try {
            inner.append(item.inner)
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
        refreshQueueSnapshot()
    }

    /** Removes an item from the queue. */
    @Throws(KitharaError::class)
    fun remove(item: KitharaPlayerItem) {
        try {
            inner.remove(item.inner)
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
        refreshQueueSnapshot()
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
        try {
            inner.select(item.inner, transition.toFfi())
        } catch (error: FfiException) {
            throw KitharaError.fromFfi(error)
        }
        refreshQueueSnapshot()
    }

    private fun refreshQueueSnapshot() {
        stateFlow.update { it.copy(items = items) }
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
            try {
                inner.setVolume(effectiveVolume)
            } catch (_: FfiException) {
            }
        }

        override fun onInterruptionBegan() {
            inner.notifyInterruption(FfiInterruptionKind.Began)
        }

        override fun onInterruptionEnded(shouldResume: Boolean) {
            inner.notifyInterruption(FfiInterruptionKind.Ended(shouldResume))
        }

        override fun onAudioRouteChanged(reason: String) {
            try {
                inner.notifyAudioRouteChanged(reason)
            } catch (_: FfiException) {
            }
            eventsFlow.tryEmit(KitharaPlayerEvent.AudioRouteChanged(reason))
        }

        override fun onAudioFocusDenied() {
            playActive = false
            eventsFlow.tryEmit(KitharaPlayerEvent.AudioFocusDenied)
        }
    }

    private inner class PlayerObserverBridge : PlayerObserver {
        private fun updateState(update: (PlayerState) -> PlayerState) {
            stateFlow.update(update)
        }

        override fun onEvent(event: FfiPlayerEvent) {
            when (event) {
                is FfiPlayerEvent.TimeChanged ->
                    updateState { it.copy(currentTime = event.seconds) }

                is FfiPlayerEvent.RateChanged -> {
                    updateState { it.copy(rate = event.rate) }
                    if (event.rate > 0f) {
                        playActive = true
                    }
                }

                is FfiPlayerEvent.DurationChanged ->
                    updateState { it.copy(duration = event.seconds) }

                is FfiPlayerEvent.BufferedDurationChanged ->
                    updateState {
                        it.copy(
                            loadedRanges = listOf(
                                ItemLoadedRange(start = 0.0, duration = event.seconds)
                            )
                        )
                    }

                is FfiPlayerEvent.StatusChanged -> {
                    updateState { it.copy(status = event.status.toPlayerStatus()) }
                    if (event.status == FfiPlayerStatus.FAILED) {
                        playActive = false
                        audioLifecycle.onPlaybackEnded()
                    }
                }

                is FfiPlayerEvent.Error ->
                    updateState { it.copy(error = KitharaError.Internal(event.error)) }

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
                    val synchronization = event.state.toPublic(items)
                    updateState { it.copy(synchronization = synchronization) }
                    eventsFlow.tryEmit(KitharaPlayerEvent.SynchronizationChanged(synchronization))
                }

                is FfiPlayerEvent.SessionTempoChanged -> {
                    updateState { it.copy(sessionTempo = event.beatsPerMinute) }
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
    FfiCrossfadeCurve.UNKNOWN -> throw IllegalStateException("unknown crossfade curve")
}
private fun PlaybackOrder.toFfi() = when (this) {
    PlaybackOrder.Sequential -> FfiPlaybackOrder.SEQUENTIAL
    PlaybackOrder.Shuffle -> FfiPlaybackOrder.SHUFFLE
}
private fun FfiPlaybackOrder.toPublic() = when (this) {
    FfiPlaybackOrder.SEQUENTIAL -> PlaybackOrder.Sequential
    FfiPlaybackOrder.SHUFFLE -> PlaybackOrder.Shuffle
    FfiPlaybackOrder.UNKNOWN -> throw IllegalStateException("unknown playback order")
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
    FfiActionAtItemEnd.UNKNOWN -> throw IllegalStateException("unknown item-end action")
}

/**
 * Callback for processing (decrypting) HLS encryption keys.
 *
 * `salt` is the player-generated value attached to outgoing requests
 * under `X-Encrypted-Key`. Implementations that hold a pre-built
 * cipher can ignore the argument; implementations that derive the
 * cipher per-session should rebuild it from `salt` on every call.
 */
fun interface KeyProcessor {
    fun processKey(key: ByteArray, salt: String): ByteArray
}

private class KeyProcessorBridge(private val processor: KeyProcessor) : FfiKeyProcessor {
    override fun processKey(key: ByteArray, salt: String): ByteArray =
        processor.processKey(key, salt)
}

private class ClosureKeyProcessorBridge(
    private val decrypt: (ByteArray, String) -> ByteArray?,
) : FfiKeyProcessor {
    override fun processKey(key: ByteArray, salt: String): ByteArray =
        decrypt(key, salt) ?: key
}

internal fun KitharaPlayer.Config.toFfi(): FfiPlayerConfig {
    val ffiRules = keyRules.map { rule ->
        FfiKeyRule(
            processor = KeyProcessorBridge(rule.processor),
            headers = rule.headers,
            queryParams = rule.queryParams,
            domains = rule.domains,
            salt = rule.salt,
        )
    }
    return FfiPlayerConfig(
        keyOptions = FfiKeyOptions(rules = ffiRules),
        store = store.inner,
        eqBandCount = eqBandCount.toUInt(),
        authToken = authToken,
        playingRate = playingRate,
        playbackOrder = playbackOrder.toFfi(),
        actionAtItemEnd = actionAtItemEnd.toFfi(),
        crossfadeSettings = crossfadeSettings.toFfi(),
    )
}
