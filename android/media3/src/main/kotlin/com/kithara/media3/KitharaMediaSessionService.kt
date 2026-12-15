package com.kithara.media3

import android.content.Context
import android.content.Intent
import android.os.Handler
import android.os.Looper
import androidx.media3.common.Player
import androidx.media3.session.MediaSession
import androidx.media3.session.MediaSessionService
import java.util.ArrayDeque

/**
 * Sessions a [KitharaMediaSessionService] can hand to a connecting controller.
 *
 * The most recently registered session that is still registered is the active one.
 */
object KitharaMediaSessionRegistry {
    private val lock = Any()
    private val sessions = ArrayDeque<MediaSession>()

    /** Makes [session] the active session. */
    fun register(session: MediaSession) {
        synchronized(lock) {
            sessions.remove(session)
            sessions.addLast(session)
        }
    }

    /** Removes [session] if it is registered. */
    fun unregister(session: MediaSession) {
        synchronized(lock) {
            sessions.remove(session)
        }
    }

    /** The session most recently passed to [register] and not yet removed. */
    fun activeSession(): MediaSession? = synchronized(lock) { sessions.lastOrNull() }
}

/**
 * [MediaSessionService] that exposes [KitharaMediaSessionRegistry.activeSession].
 *
 * Apps that want a media-button or notification entry point declare a concrete
 * subclass in their own manifest.
 */
abstract class KitharaMediaSessionService : MediaSessionService() {
    override fun onGetSession(controllerInfo: MediaSession.ControllerInfo): MediaSession? =
        provideMediaSession(controllerInfo)

    /** Session offered to [controllerInfo]. Defaults to the registry's active session. */
    protected open fun provideMediaSession(controllerInfo: MediaSession.ControllerInfo): MediaSession? =
        KitharaMediaSessionRegistry.activeSession()
}

/**
 * Starts [serviceClass] while [adapter] is playing and stops it on [close].
 *
 * [close] runs on the player looper. If the platform refuses a background start,
 * that failure is ignored.
 */
class KitharaForegroundServiceController(
    context: Context,
    private val serviceClass: Class<out MediaSessionService>,
    private val adapter: KitharaMediaSessionAdapter,
    looper: Looper = Looper.getMainLooper(),
) : AutoCloseable {
    private val appContext = context.applicationContext
    private val callbackLooper = looper
    private val handler = Handler(callbackLooper)
    private val listener = object : Player.Listener {
        override fun onIsPlayingChanged(isPlaying: Boolean) {
            if (!isPlaying || started || closed) {
                return
            }
            try {
                appContext.startForegroundService(Intent(appContext, serviceClass))
                started = true
            } catch (_: IllegalStateException) {
                started = false
            } catch (_: SecurityException) {
                started = false
            }
        }
    }

    @Volatile
    private var started = false

    @Volatile
    private var closed = false

    init {
        KitharaMediaSessionRegistry.register(adapter.mediaSession)
        adapter.media3Player.addListener(listener)
    }

    /** Unregisters the session and stops the service if this controller started it. */
    override fun close() {
        if (closed) {
            return
        }
        closed = true
        val finish = Runnable {
            adapter.media3Player.removeListener(listener)
            KitharaMediaSessionRegistry.unregister(adapter.mediaSession)
            if (started) {
                appContext.stopService(Intent(appContext, serviceClass))
            }
        }
        if (Looper.myLooper() == callbackLooper) {
            finish.run()
        } else {
            handler.post(finish)
        }
    }
}
