package com.kithara.maven.test

import com.kithara.net.HttpTransport
import com.kithara.okhttp.OkHttpTransport
import okhttp3.OkHttpClient

fun transport(client: OkHttpClient): HttpTransport = OkHttpTransport(client)
