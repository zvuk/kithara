package com.kithara

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineExceptionHandler
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.onSubscription
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertTrue

private const val SUBSCRIBE_TIMEOUT_SECONDS = 2L

/** Debug init shared by the hermetic instrumented classes' static setup. */
fun initializeDebugKithara() {
    val context = ApplicationProvider.getApplicationContext<Context>()
    Kithara.initialize(context, TestTransport.okHttp, logLevel = LogLevel.Debug)
}

/**
 * Opens a player on [cacheName] exactly, collects player events on a fresh
 * Default dispatcher, and runs [body] only after `onSubscription`.
 *
 * The collector job and scope are cancelled in `finally` inside `use`. A
 * failure from the collector is thrown after that cleanup when [body] itself
 * returned.
 */
fun <T> withObservedPlayer(
    cacheName: String,
    onEvent: (KitharaPlayerEvent) -> Unit,
    body: (KitharaPlayer) -> T,
): T {
    val context = ApplicationProvider.getApplicationContext<Context>()
    val cacheDir = File(context.filesDir, cacheName).apply {
        deleteRecursively()
        mkdirs()
    }
    val collectorFailure = AtomicReference<Throwable?>(null)
    return KitharaPlayer(
        config = KitharaPlayer.Config(store = AssetStore(root = cacheDir.absolutePath)),
    ).use { player ->
        val subscribed = CountDownLatch(1)
        val scope = CoroutineScope(
            Dispatchers.Default + CoroutineExceptionHandler { _, error ->
                collectorFailure.compareAndSet(null, error)
            },
        )
        val collectJob = scope.launch {
            player.events.onSubscription { subscribed.countDown() }.collect { event ->
                onEvent(event)
            }
        }
        try {
            assertTrue(
                "the collector must be registered on the event flow before insert(); " +
                    "a status published while loading is otherwise dropped",
                subscribed.await(SUBSCRIBE_TIMEOUT_SECONDS, TimeUnit.SECONDS),
            )
            body(player)
        } finally {
            collectJob.cancel()
            scope.cancel()
            runBlocking { collectJob.join() }
            player.pause()
            player.removeAllItems()
        }.also {
            collectorFailure.get()?.let { error ->
                if (error !is CancellationException) {
                    throw error
                }
            }
        }
    }
}
