package com.kithara.okhttp

import java.io.IOException
import java.net.UnknownServiceException
import java.security.cert.CertificateException
import javax.net.ssl.SSLHandshakeException
import javax.net.ssl.SSLPeerUnverifiedException

/**
 * Returns true if retrying [error] cannot help. Matches failures OkHttp does
 * not retry: cleartext policy, unverified peer, or rejected trust handshake.
 */
internal fun isPermanent(error: IOException): Boolean =
    error is UnknownServiceException ||
        error is SSLPeerUnverifiedException ||
        (error is SSLHandshakeException &&
            generateSequence(error.cause) { it.cause }.any { it is CertificateException })
