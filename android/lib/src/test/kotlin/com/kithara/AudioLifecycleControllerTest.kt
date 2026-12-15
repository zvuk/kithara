package com.kithara

import android.app.Application
import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Looper
import androidx.test.core.app.ApplicationProvider
import kotlin.math.abs
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.AudioDeviceInfoBuilder
import org.robolectric.util.ReflectionHelpers

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class AudioLifecycleControllerTest {
    @Test
    fun playRequestsAudioFocusGainAndRefusesPlaybackWhenDenied() {
        val app = ApplicationProvider.getApplicationContext<Application>()
        val audioManager = app.getSystemService(Context.AUDIO_SERVICE) as AudioManager
        val shadow = shadowOf(audioManager)
        shadow.setNextFocusRequestResponse(AudioManager.AUDIOFOCUS_REQUEST_GRANTED)

        val grantedHooks = RecordingHooks()
        val granted = controller(SystemAndroidAudioPlatform(app), grantedHooks)
        granted.onUserPlay()

        assertEquals(1, grantedHooks.startCount)
        assertEquals(0, grantedHooks.focusDeniedCount)
        assertTrue(grantedHooks.playing)
        val stored = checkNotNull(shadow.getLastAudioFocusRequest())
        assertEquals(AudioManager.AUDIOFOCUS_GAIN, stored.durationHint)
        val request = checkNotNull(stored.audioFocusRequest)
        assertEquals(AudioManager.AUDIOFOCUS_GAIN, request.focusGain)
        assertFalse(request.willPauseWhenDucked())
        assertFalse(request.acceptsDelayedFocusGain())
        assertEquals(AudioAttributes.USAGE_MEDIA, request.audioAttributes.usage)
        assertEquals(AudioAttributes.CONTENT_TYPE_MUSIC, request.audioAttributes.contentType)

        val receiversWhileGranted = noisyReceiverCount(app)
        assertEquals(1, receiversWhileGranted)
        shadow.setNextFocusRequestResponse(AudioManager.AUDIOFOCUS_REQUEST_FAILED)
        val deniedHooks = RecordingHooks()
        val denied = controller(SystemAndroidAudioPlatform(app), deniedHooks)
        denied.onUserPlay()
        assertEquals(1, deniedHooks.focusDeniedCount)
        assertEquals(0, deniedHooks.startCount)
        assertFalse(deniedHooks.playing)
        assertEquals(receiversWhileGranted, noisyReceiverCount(app))

        val platform = FakeAudioPlatform().apply { grantFocus = false }
        val hooks = RecordingHooks()
        val retried = controller(platform, hooks)
        retried.onUserPlay()
        retried.onUserPlay()
        assertEquals(2, platform.requestCount)
        assertEquals(2, hooks.focusDeniedCount)
        assertEquals(0, hooks.startCount)
        assertEquals(0, platform.noisyRegisterCount)
        assertEquals(0, platform.deviceRegisterCount)
    }

    @Test
    fun permanentFocusLossDoesNotResumeWhenFocusReturns() {
        val platform = FakeAudioPlatform()
        val hooks = RecordingHooks()
        val lifecycle = controller(platform, hooks)
        lifecycle.onUserPlay()
        val listener = checkNotNull(platform.focusListener)

        listener(AudioManager.AUDIOFOCUS_LOSS)

        assertFalse(hooks.playing)
        assertEquals(1, hooks.pauseCount)
        assertEquals(1, hooks.interruptionBeganCount)
        assertEquals(1, platform.abandonCount)
        assertEquals(1, platform.noisyUnregisterCount)
        assertEquals(1, platform.deviceUnregisterCount)

        listener(AudioManager.AUDIOFOCUS_GAIN)

        assertEquals(1, hooks.startCount)
        assertFalse(hooks.playing)
        assertTrue(hooks.interruptionsEnded.isEmpty())
        assertTrue(hooks.routes.isEmpty())

        lifecycle.onUserPlay()
        assertEquals(2, platform.requestCount)
        assertEquals(2, hooks.startCount)
        assertTrue(hooks.playing)
    }

    @Test
    fun transientFocusLossResumesWhenFocusReturns() {
        val platform = FakeAudioPlatform()
        val hooks = RecordingHooks()
        val lifecycle = controller(platform, hooks)
        lifecycle.onUserPlay()
        val listener = checkNotNull(platform.focusListener)

        listener(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)
        assertFalse(hooks.playing)
        assertEquals(1, hooks.interruptionBeganCount)
        assertEquals(0, platform.abandonCount)
        assertEquals(1, platform.deviceUnregisterCount)

        platform.grantFocus = false
        lifecycle.onUserPlay()
        assertEquals(2, platform.requestCount)
        assertEquals(1, hooks.focusDeniedCount)
        assertFalse(hooks.playing)

        val recoveryPlatform = FakeAudioPlatform()
        val recoveryHooks = RecordingHooks()
        val recovery = controller(recoveryPlatform, recoveryHooks)
        recovery.onUserPlay()
        val recoveryListener = checkNotNull(recoveryPlatform.focusListener)
        recoveryListener(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)
        recoveryListener(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)
        recoveryListener(AudioManager.AUDIOFOCUS_GAIN)

        assertEquals(listOf(true), recoveryHooks.interruptionsEnded)
        assertEquals(listOf("AudioManager.audioFocusGain"), recoveryHooks.routes)
        assertTrue(recoveryHooks.playing)
        assertEquals(2, recoveryHooks.startCount)
        assertEquals(2, recoveryPlatform.noisyRegisterCount)
        assertEquals(2, recoveryPlatform.deviceRegisterCount)
    }

    @Test
    fun userPauseDuringTransientLossSuppressesResume() {
        val platform = FakeAudioPlatform()
        val hooks = RecordingHooks()
        val lifecycle = controller(platform, hooks)
        lifecycle.onUserPlay()
        val listener = checkNotNull(platform.focusListener)

        listener(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)
        lifecycle.onUserPause()
        listener(AudioManager.AUDIOFOCUS_GAIN)

        assertEquals(listOf(false), hooks.interruptionsEnded)
        assertEquals(listOf("AudioManager.audioFocusGain"), hooks.routes)
        assertFalse(hooks.playing)
        assertEquals(1, hooks.startCount)
    }

    @Test
    fun userStopDuringTransientLossAbandonsFocusAndDoesNotResume() {
        val platform = FakeAudioPlatform()
        val hooks = RecordingHooks()
        val lifecycle = controller(platform, hooks)
        lifecycle.onUserPlay()
        val listener = checkNotNull(platform.focusListener)

        listener(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)
        lifecycle.onUserStop()

        assertEquals(1, platform.abandonCount)
        assertEquals(1, platform.deviceUnregisterCount)
        assertEquals(1, platform.deviceRegisterCount)

        listener(AudioManager.AUDIOFOCUS_GAIN)

        assertFalse(hooks.playing)
        assertEquals(1, hooks.startCount)
        assertTrue(hooks.interruptionsEnded.isEmpty())

        lifecycle.onUserPlay()
        assertEquals(2, platform.requestCount)
        assertEquals(2, hooks.startCount)
        assertTrue(hooks.playing)
    }

    @Test
    fun transientLossWhileAlreadyPausedDoesNotArmResume() {
        val platform = FakeAudioPlatform()
        val hooks = RecordingHooks()
        val lifecycle = controller(platform, hooks)
        lifecycle.onUserPlay()
        lifecycle.onUserPause()
        val listener = checkNotNull(platform.focusListener)

        listener(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)
        listener(AudioManager.AUDIOFOCUS_GAIN)

        assertEquals(0, hooks.interruptionBeganCount)
        assertTrue(hooks.interruptionsEnded.isEmpty())
        assertFalse(hooks.playing)
        assertEquals(1, hooks.startCount)
    }

    @Test
    fun duckLowersEngineVolumeUntilFocusGainRestoresIt() {
        val platform = FakeAudioPlatform()
        val hooks = RecordingHooks()
        val lifecycle = controller(platform, hooks, initialUserVolume = 0.8f)
        lifecycle.onUserPlay()
        val listener = checkNotNull(platform.focusListener)

        listener(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK)

        assertClose(0.8f, lifecycle.userVolume)
        assertClose(0.16f, hooks.engineVolumes.last())
        lifecycle.updateUserVolume(0.5f) { hooks.applyEngineVolume(it) }
        assertClose(0.5f, lifecycle.userVolume)
        assertClose(0.1f, hooks.engineVolumes.last())

        lifecycle.onUserPause()
        lifecycle.onUserPlay()
        lifecycle.updateUserVolume(0.5f) { hooks.applyEngineVolume(it) }
        assertClose(0.1f, hooks.engineVolumes.last())

        listener(AudioManager.AUDIOFOCUS_GAIN)

        assertClose(0.5f, lifecycle.userVolume)
        assertClose(0.5f, hooks.engineVolumes.last())
        assertTrue(hooks.playing)
        assertEquals(2, hooks.startCount)

        val idle = FakeAudioPlatform()
        val idleHooks = RecordingHooks()
        val idleLifecycle = controller(idle, idleHooks)
        idleLifecycle.onUserPlay()
        idleLifecycle.onUserPause()
        idleHooks.engineVolumes.clear()
        checkNotNull(idle.focusListener).invoke(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK)
        assertTrue(idleHooks.engineVolumes.isEmpty())
        idleLifecycle.updateUserVolume(1f) { idleHooks.applyEngineVolume(it) }
        assertClose(1f, idleHooks.engineVolumes.single())

        val plain = FakeAudioPlatform()
        val plainHooks = RecordingHooks()
        val plainLifecycle = controller(plain, plainHooks, initialUserVolume = 0.7f)
        plainLifecycle.onUserPlay()
        plainHooks.engineVolumes.clear()
        val plainListener = checkNotNull(plain.focusListener)
        plainListener(AudioManager.AUDIOFOCUS_GAIN)
        plainListener(AudioManager.AUDIOFOCUS_GAIN)
        assertEquals(2, plainHooks.engineVolumes.size)
        assertClose(0.7f, plainHooks.engineVolumes[0])
        assertClose(0.7f, plainHooks.engineVolumes[1])
    }

    @Test
    fun becomingNoisyPausesPlaybackUntilTheReceiverIsUnregistered() {
        val app = ApplicationProvider.getApplicationContext<Application>()
        val platform = SystemAndroidAudioPlatform(app)
        val hooks = RecordingHooks()
        val lifecycle = controller(platform, hooks)

        lifecycle.onUserPlay()
        lifecycle.onUserPlay()
        assertEquals(1, noisyReceiverCount(app))
        assertTrue(hooks.playing)

        app.sendBroadcast(Intent(Intent.ACTION_HEADSET_PLUG))
        shadowOf(Looper.getMainLooper()).idle()
        assertTrue(hooks.playing)
        assertEquals(0, hooks.pauseCount)

        sendNoisy(app)
        assertFalse(hooks.playing)
        assertEquals(1, hooks.pauseCount)
        assertEquals(0, noisyReceiverCount(app))

        sendNoisy(app)
        assertEquals(1, hooks.pauseCount)

        lifecycle.onUserPlay()
        assertTrue(hooks.playing)
        assertEquals(1, noisyReceiverCount(app))
        lifecycle.onUserPause()
        assertEquals(0, noisyReceiverCount(app))
        val pausesAfterUserPause = hooks.pauseCount
        sendNoisy(app)
        assertEquals(pausesAfterUserPause, hooks.pauseCount)

        lifecycle.onUserPlay()
        lifecycle.onUserStop()
        assertEquals(0, noisyReceiverCount(app))
        val pausesAfterStop = hooks.pauseCount
        sendNoisy(app)
        assertEquals(pausesAfterStop, hooks.pauseCount)
        assertNotNull(shadowOf(app.getSystemService(Context.AUDIO_SERVICE) as AudioManager)
            .getLastAbandonedAudioFocusRequest())

        lifecycle.onUserPlay()
        lifecycle.onClose()
        lifecycle.onClose()
        assertEquals(0, noisyReceiverCount(app))
        val pausesAfterClose = hooks.pauseCount
        sendNoisy(app)
        assertEquals(pausesAfterClose, hooks.pauseCount)
        platform.unregisterBecomingNoisy()
        platform.unregisterBecomingNoisy()
    }

    @Test
    fun disabledFocusStillPausesWhenOutputBecomesNoisy() {
        val disabledPlatform = FakeAudioPlatform()
        val disabledHooks = RecordingHooks()
        val disabled = controller(
            disabledPlatform,
            disabledHooks,
            policy = AudioFocusPolicy.Disabled,
        )
        disabled.onUserPlay()
        assertEquals(0, disabledPlatform.requestCount)
        assertTrue(disabledHooks.playing)
        assertEquals(1, disabledPlatform.noisyRegisterCount)
        disabledPlatform.emitNoisy()
        assertFalse(disabledHooks.playing)
        assertEquals(1, disabledHooks.pauseCount)

        val offPlatform = FakeAudioPlatform()
        val offHooks = RecordingHooks()
        val off = controller(offPlatform, offHooks, audioFocusEnabled = false)
        off.onUserPlay()
        assertEquals(0, offPlatform.requestCount)
        assertTrue(offHooks.playing)
        offPlatform.emitNoisy()
        assertFalse(offHooks.playing)
    }

    @Test
    fun deviceCallbackIgnoresInitialSnapshotAndForwardsSinkChanges() {
        val app = ApplicationProvider.getApplicationContext<Application>()
        val audioManager = app.getSystemService(Context.AUDIO_SERVICE) as AudioManager
        val shadow = shadowOf(audioManager)
        shadow.addOutputDevice(audioDevice(AudioDeviceInfo.TYPE_BUILTIN_SPEAKER, sink = true), false)

        val hooks = RecordingHooks()
        val lifecycle = controller(SystemAndroidAudioPlatform(app), hooks)
        lifecycle.onUserPlay()
        lifecycle.onUserPlay()
        assertTrue(hooks.routes.isEmpty())

        val headphones = audioDevice(AudioDeviceInfo.TYPE_WIRED_HEADPHONES, sink = true)
        shadow.addOutputDevice(headphones, true)
        assertEquals(listOf("AudioDeviceCallback.devicesAdded"), hooks.routes)

        shadow.removeOutputDevice(headphones, true)
        assertEquals(
            listOf(
                "AudioDeviceCallback.devicesAdded",
                "AudioDeviceCallback.devicesRemoved",
            ),
            hooks.routes,
        )

        shadow.addInputDevice(audioDevice(AudioDeviceInfo.TYPE_BUILTIN_MIC, sink = false), true)
        assertEquals(2, hooks.routes.size)

        lifecycle.onUserStop()
        shadow.addOutputDevice(audioDevice(AudioDeviceInfo.TYPE_BLUETOOTH_A2DP, sink = true), true)
        assertEquals(2, hooks.routes.size)

        hooks.routes.clear()
        lifecycle.onUserPlay()
        assertTrue(hooks.routes.isEmpty())
        shadow.addOutputDevice(audioDevice(AudioDeviceInfo.TYPE_USB_HEADSET, sink = true), true)
        assertEquals(listOf("AudioDeviceCallback.devicesAdded"), hooks.routes)

        lifecycle.onClose()
        shadow.addOutputDevice(audioDevice(AudioDeviceInfo.TYPE_HDMI, sink = true), true)
        assertEquals(listOf("AudioDeviceCallback.devicesAdded"), hooks.routes)
    }

    private fun controller(
        platform: AndroidAudioPlatform?,
        hooks: RecordingHooks,
        policy: AudioFocusPolicy = AudioFocusPolicy.Auto,
        audioFocusEnabled: Boolean = true,
        pauseOnBecomingNoisy: Boolean = true,
        duckVolumeFactor: Float = 0.2f,
        initialUserVolume: Float = 1.0f,
    ) = AudioLifecycleController(
        audioFocusPolicy = policy,
        audioFocusEnabled = audioFocusEnabled,
        pauseOnBecomingNoisy = pauseOnBecomingNoisy,
        duckVolumeFactor = duckVolumeFactor,
        platform = platform,
        hooks = hooks,
        initialUserVolume = initialUserVolume,
    )

    private fun sendNoisy(app: Application) {
        app.sendBroadcast(Intent(AudioManager.ACTION_AUDIO_BECOMING_NOISY))
        shadowOf(Looper.getMainLooper()).idle()
    }

    private fun noisyReceiverCount(app: Application): Int =
        shadowOf(app).registeredReceivers.count { wrapper ->
            wrapper.intentFilter.hasAction(AudioManager.ACTION_AUDIO_BECOMING_NOISY)
        }

    private fun assertClose(expected: Float, actual: Float) {
        assertTrue(abs(expected - actual) < 0.0001f)
    }
}

private var nextDeviceId = 1

private fun audioDevice(type: Int, sink: Boolean): AudioDeviceInfo {
    val device = AudioDeviceInfoBuilder.newBuilder().setType(type).build()
    val port = ReflectionHelpers.getField<Any>(device, "mPort")
    val handle = ReflectionHelpers.getField<Any>(port, "mHandle")
    ReflectionHelpers.setField(handle, "mId", nextDeviceId++)
    ReflectionHelpers.setField(port, "mRole", if (sink) 2 else 1)
    check(device.isSink() == sink) { "expected isSink=$sink for device type $type" }
    return device
}

private class RecordingHooks : AudioPlayerHooks {
    var playing: Boolean = false
    var startCount: Int = 0
    var pauseCount: Int = 0
    var focusDeniedCount: Int = 0
    var interruptionBeganCount: Int = 0
    val engineVolumes = mutableListOf<Float>()
    val interruptionsEnded = mutableListOf<Boolean>()
    val routes = mutableListOf<String>()

    override val isCurrentlyPlaying: Boolean
        get() = playing

    override fun startEnginePlayback() {
        playing = true
        startCount += 1
    }

    override fun pauseEnginePlayback() {
        playing = false
        pauseCount += 1
    }

    override fun applyEngineVolume(effectiveVolume: Float) {
        engineVolumes += effectiveVolume
    }

    override fun onInterruptionBegan() {
        interruptionBeganCount += 1
    }

    override fun onInterruptionEnded(shouldResume: Boolean) {
        interruptionsEnded += shouldResume
    }

    override fun onAudioRouteChanged(reason: String) {
        routes += reason
    }

    override fun onAudioFocusDenied() {
        focusDeniedCount += 1
    }
}

private class FakeAudioPlatform : AndroidAudioPlatform {
    var grantFocus: Boolean = true
    var requestCount: Int = 0
    var abandonCount: Int = 0
    var noisyRegisterCount: Int = 0
    var noisyUnregisterCount: Int = 0
    var deviceRegisterCount: Int = 0
    var deviceUnregisterCount: Int = 0
    var focusListener: ((Int) -> Unit)? = null
    private var noisyListener: (() -> Unit)? = null
    private var deviceRegistered: Boolean = false

    override fun requestAudioFocus(onFocusChange: (Int) -> Unit): Boolean {
        requestCount += 1
        focusListener = onFocusChange
        return grantFocus
    }

    override fun abandonAudioFocus() {
        abandonCount += 1
    }

    override fun registerBecomingNoisy(onBecomingNoisy: () -> Unit) {
        if (noisyListener != null) {
            return
        }
        noisyRegisterCount += 1
        noisyListener = onBecomingNoisy
    }

    override fun unregisterBecomingNoisy() {
        if (noisyListener == null) {
            return
        }
        noisyUnregisterCount += 1
        noisyListener = null
    }

    override fun registerDeviceCallback(onRouteChanged: (String) -> Unit) {
        if (deviceRegistered) {
            return
        }
        deviceRegistered = true
        deviceRegisterCount += 1
    }

    override fun unregisterDeviceCallback() {
        if (!deviceRegistered) {
            return
        }
        deviceRegistered = false
        deviceUnregisterCount += 1
    }

    fun emitNoisy() {
        noisyListener?.invoke()
    }
}
