package com.kithara.net

import java.nio.ByteBuffer

/**
 * HTTP transport that runs every Kithara request on Android.
 *
 * 1. Return immediately from every method.
 * 2. Call [HttpCallback.onResponse] once after redirects, for any status.
 * 3. Answer each [HttpCall.read] with [HttpCallback.onRead] or [HttpCallback.onEnd].
 * 4. Write buffers only until that answer; never touch them after completion.
 * 5. End every call, including cancelled ones, with `onEnd` or `onFailed`.
 * 6. Mark permanent failures so Kithara skips retries.
 * 7. Leave trust, proxies, cookies, timeouts, pooling, and coding to the client.
 *
 * Two callbacks for one call never overlap.
 */
interface HttpTransport {

    /**
     * Start one request without blocking and return its handle.
     *
     * @param method HTTP method in upper case: `GET`, `HEAD` or `POST`.
     * @param url absolute request URL.
     * @param headers request headers as flattened name and value pairs, to
     *   send as given.
     * @param body request body of a `POST`, a direct buffer readable until the
     *   terminal callback; null for every other method.
     * @param callback receives the response, every read and the end of the
     *   call.
     */
    fun start(
        method: String,
        url: String,
        headers: Array<String>,
        body: ByteBuffer?,
        callback: HttpCallback,
    ): HttpCall
}
