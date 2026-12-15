package com.kithara

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Handler
import android.os.Looper

/** Playback and event operations the audio lifecycle controller asks the player to perform. */
internal interface AudioPlayerHooks {
    val isCurrentlyPlaying: Boolean
    fun startEnginePlayback()
    fun pauseEnginePlayback()
    fun applyEngineVolume(effectiveVolume: Float)
    fun onInterruptionBegan()
    fun onInterruptionEnded(shouldResume: Boolean)
    fun onAudioRouteChanged(reason: String)
    fun onAudioFocusDenied()
}

/** Android audio-focus, becoming-noisy, and output-device operations. */
internal interface AndroidAudioPlatform {
    fun requestAudioFocus(onFocusChange: (Int) -> Unit): Boolean
    fun abandonAudioFocus()
    fun registerBecomingNoisy(onBecomingNoisy: () -> Unit)
    fun unregisterBecomingNoisy()
    fun registerDeviceCallback(onRouteChanged: (String) -> Unit)
    fun unregisterDeviceCallback()
}

/** [AndroidAudioPlatform] backed by [AudioManager]. */
internal class SystemAndroidAudioPlatform(context: Context) : AndroidAudioPlatform {
    private val appContext = context.applicationContext
    private val audioManager = appContext.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    private val lock = Any()
    private var focusRequest: AudioFocusRequest? = null
    private var becomingNoisyReceiver: BroadcastReceiver? = null
    private var becomingNoisyRegistered = false
    private var deviceCallback: AudioDeviceCallback? = null
    private var deviceCallbackRegistered = false
    private var initialSnapshotSkipped = false

    override fun requestAudioFocus(onFocusChange: (Int) -> Unit): Boolean {
        val listener = AudioManager.OnAudioFocusChangeListener(onFocusChange)
        val request = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build(),
            )
            .setWillPauseWhenDucked(false)
            .setAcceptsDelayedFocusGain(false)
            .setOnAudioFocusChangeListener(listener, Handler(Looper.getMainLooper()))
            .build()
        val granted = audioManager.requestAudioFocus(request) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
        if (granted) {
            synchronized(lock) {
                focusRequest = request
            }
        }
        return granted
    }

    override fun abandonAudioFocus() {
        val request = synchronized(lock) {
            focusRequest.also { focusRequest = null }
        } ?: return
        audioManager.abandonAudioFocusRequest(request)
    }

    override fun registerBecomingNoisy(onBecomingNoisy: () -> Unit) {
        synchronized(lock) {
            if (becomingNoisyRegistered) {
                return
            }
            val receiver = object : BroadcastReceiver() {
                override fun onReceive(context: Context?, intent: Intent?) {
                    if (intent?.action == AudioManager.ACTION_AUDIO_BECOMING_NOISY) {
                        onBecomingNoisy()
                    }
                }
            }
            appContext.registerReceiver(receiver, IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY))
            becomingNoisyReceiver = receiver
            becomingNoisyRegistered = true
        }
    }

    override fun unregisterBecomingNoisy() {
        val receiver = synchronized(lock) {
            if (!becomingNoisyRegistered) {
                return
            }
            becomingNoisyRegistered = false
            becomingNoisyReceiver.also { becomingNoisyReceiver = null }
        } ?: return
        try {
            appContext.unregisterReceiver(receiver)
        } catch (_: IllegalArgumentException) {
        }
    }

    override fun registerDeviceCallback(onRouteChanged: (String) -> Unit) {
        synchronized(lock) {
            if (deviceCallbackRegistered) {
                return
            }
            initialSnapshotSkipped = false
            val callback = object : AudioDeviceCallback() {
                override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>) {
                    val current = this
                    val forward = synchronized(lock) {
                        if (!isCurrentDeviceCallback(current)) {
                            false
                        } else if (!initialSnapshotSkipped) {
                            initialSnapshotSkipped = true
                            false
                        } else {
                            addedDevices.any { it.isSink }
                        }
                    }
                    if (forward) {
                        onRouteChanged("AudioDeviceCallback.devicesAdded")
                    }
                }

                override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>) {
                    val current = this
                    val forward = synchronized(lock) {
                        isCurrentDeviceCallback(current) && removedDevices.any { it.isSink }
                    }
                    if (forward) {
                        onRouteChanged("AudioDeviceCallback.devicesRemoved")
                    }
                }
            }
            deviceCallback = callback
            deviceCallbackRegistered = true
            audioManager.registerAudioDeviceCallback(callback, Handler(Looper.getMainLooper()))
        }
    }

    override fun unregisterDeviceCallback() {
        val callback = synchronized(lock) {
            if (!deviceCallbackRegistered) {
                return
            }
            deviceCallbackRegistered = false
            initialSnapshotSkipped = false
            deviceCallback.also { deviceCallback = null }
        } ?: return
        audioManager.unregisterAudioDeviceCallback(callback)
    }

    private fun isCurrentDeviceCallback(callback: AudioDeviceCallback): Boolean =
        deviceCallbackRegistered && deviceCallback === callback
}

/**
 * Applies audio focus, headphone disconnect, and output-route changes to one player.
 *
 * Focus handling runs only when [audioFocusEnabled] is true, [audioFocusPolicy] is
 * [AudioFocusPolicy.Auto], and [platform] is present.
 */
internal class AudioLifecycleController(
    private val audioFocusPolicy: AudioFocusPolicy,
    private val audioFocusEnabled: Boolean,
    private val pauseOnBecomingNoisy: Boolean,
    private val duckVolumeFactor: Float,
    private val platform: AndroidAudioPlatform?,
    private val hooks: AudioPlayerHooks,
    initialUserVolume: Float = 1.0f,
) {
    private val lock = Any()
    private var closed = false
    private var focusRequestActive = false
    private var hasAudioFocus = false
    private var pausedByTransientLoss = false
    private var userPausedDuringInterruption = false
    private var duckedByFocus = false
    private var currentUserVolume = initialUserVolume.coerceIn(0f, 1f)

    val userVolume: Float
        get() = synchronized(lock) { currentUserVolume }

    fun updateUserVolume(rawVolume: Float, writeToEngine: (Float) -> Unit) {
        synchronized(lock) {
            val clamped = if (rawVolume.isNaN()) 1f else rawVolume.coerceIn(0f, 1f)
            val effective = if (rawVolume.isFinite()) {
                if (duckedByFocus) {
                    (clamped * duckVolumeFactor).coerceIn(0f, 1f)
                } else {
                    clamped
                }
            } else {
                rawVolume
            }
            writeToEngine(effective)
            currentUserVolume = clamped
        }
    }

    fun onUserPlay() {
        synchronized(lock) {
            if (closed) {
                return
            }
            pausedByTransientLoss = false
            userPausedDuringInterruption = false
            if (managesAudioFocus() && !hasAudioFocus) {
                val granted = platform?.requestAudioFocus(::onAudioFocusChange) == true
                if (!granted) {
                    focusRequestActive = false
                    hasAudioFocus = false
                    hooks.onAudioFocusDenied()
                    return
                }
                focusRequestActive = true
                hasAudioFocus = true
                if (duckedByFocus) {
                    duckedByFocus = false
                    hooks.applyEngineVolume(currentUserVolume)
                }
            }
            if (pauseOnBecomingNoisy) {
                platform?.registerBecomingNoisy(::onBecomingNoisy)
            }
            platform?.registerDeviceCallback(::onDeviceRouteChanged)
            hooks.startEnginePlayback()
        }
    }

    fun onUserPause() {
        synchronized(lock) {
            if (closed) {
                return
            }
            if (pausedByTransientLoss) {
                userPausedDuringInterruption = true
                pausedByTransientLoss = false
            }
            platform?.unregisterBecomingNoisy()
            platform?.unregisterDeviceCallback()
            hooks.pauseEnginePlayback()
        }
    }

    fun onUserStop() {
        synchronized(lock) {
            if (closed) {
                return
            }
            pausedByTransientLoss = false
            userPausedDuringInterruption = false
            if (duckedByFocus) {
                duckedByFocus = false
                hooks.applyEngineVolume(currentUserVolume)
            }
            platform?.unregisterBecomingNoisy()
            platform?.unregisterDeviceCallback()
            if (focusRequestActive || hasAudioFocus) {
                focusRequestActive = false
                hasAudioFocus = false
                platform?.abandonAudioFocus()
            }
        }
    }

    fun onPlaybackEnded() {
        synchronized(lock) {
            pausedByTransientLoss = false
            userPausedDuringInterruption = false
            platform?.unregisterBecomingNoisy()
            platform?.unregisterDeviceCallback()
        }
    }

    fun onClose() {
        synchronized(lock) {
            if (closed) {
                return
            }
            closed = true
            pausedByTransientLoss = false
            userPausedDuringInterruption = false
            duckedByFocus = false
            platform?.unregisterBecomingNoisy()
            platform?.unregisterDeviceCallback()
            if (focusRequestActive || hasAudioFocus) {
                focusRequestActive = false
                hasAudioFocus = false
                platform?.abandonAudioFocus()
            }
        }
    }

    private fun managesAudioFocus(): Boolean =
        audioFocusEnabled && audioFocusPolicy == AudioFocusPolicy.Auto && platform != null

    private fun onAudioFocusChange(focusChange: Int) {
        synchronized(lock) {
            if (closed || !focusRequestActive) {
                return
            }
            when (focusChange) {
                AudioManager.AUDIOFOCUS_LOSS -> {
                    val wasPlaying = hooks.isCurrentlyPlaying
                    pausedByTransientLoss = false
                    userPausedDuringInterruption = false
                    focusRequestActive = false
                    hasAudioFocus = false
                    val wasDucked = duckedByFocus
                    duckedByFocus = false
                    platform?.unregisterBecomingNoisy()
                    platform?.unregisterDeviceCallback()
                    platform?.abandonAudioFocus()
                    if (wasDucked) {
                        hooks.applyEngineVolume(currentUserVolume)
                    }
                    hooks.pauseEnginePlayback()
                    if (wasPlaying) {
                        hooks.onInterruptionBegan()
                    }
                }
                AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> {
                    val wasPlaying = hooks.isCurrentlyPlaying
                    hasAudioFocus = false
                    val wasDucked = duckedByFocus
                    duckedByFocus = false
                    if (wasPlaying && !userPausedDuringInterruption) {
                        pausedByTransientLoss = true
                    }
                    platform?.unregisterBecomingNoisy()
                    platform?.unregisterDeviceCallback()
                    if (wasDucked) {
                        hooks.applyEngineVolume(currentUserVolume)
                    }
                    if (wasPlaying) {
                        hooks.pauseEnginePlayback()
                        hooks.onInterruptionBegan()
                    }
                }
                AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK -> {
                    if (hooks.isCurrentlyPlaying) {
                        duckedByFocus = true
                        hooks.applyEngineVolume(
                            (currentUserVolume * duckVolumeFactor).coerceIn(0f, 1f),
                        )
                    }
                }
                AudioManager.AUDIOFOCUS_GAIN -> {
                    hasAudioFocus = true
                    duckedByFocus = false
                    hooks.applyEngineVolume(currentUserVolume)
                    val wasInterrupted = pausedByTransientLoss || userPausedDuringInterruption
                    val shouldResume = pausedByTransientLoss && !userPausedDuringInterruption
                    pausedByTransientLoss = false
                    userPausedDuringInterruption = false
                    if (wasInterrupted) {
                        hooks.onInterruptionEnded(shouldResume)
                        hooks.onAudioRouteChanged("AudioManager.audioFocusGain")
                    }
                    if (shouldResume) {
                        if (pauseOnBecomingNoisy) {
                            platform?.registerBecomingNoisy(::onBecomingNoisy)
                        }
                        platform?.registerDeviceCallback(::onDeviceRouteChanged)
                        hooks.startEnginePlayback()
                    }
                }
            }
        }
    }

    private fun onBecomingNoisy() {
        synchronized(lock) {
            if (closed || !pauseOnBecomingNoisy) {
                return
            }
            if (hooks.isCurrentlyPlaying) {
                pausedByTransientLoss = false
                platform?.unregisterBecomingNoisy()
                hooks.pauseEnginePlayback()
            }
        }
    }

    private fun onDeviceRouteChanged(reason: String) {
        synchronized(lock) {
            if (closed) {
                return
            }
            hooks.onAudioRouteChanged(reason)
        }
    }
}
