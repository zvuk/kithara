package com.kithara.media3

import android.net.Uri

/** Display metadata published to a Media3 [androidx.media3.session.MediaSession] for a queued item. */
data class KitharaTrackMetadata(
    val title: CharSequence? = null,
    val artist: CharSequence? = null,
    val albumTitle: CharSequence? = null,
    val artworkUri: Uri? = null,
)

/**
 * Resolves [KitharaTrackMetadata] for a [com.kithara.KitharaPlayerItem] id and URL
 * without duplicating queue state.
 */
fun interface KitharaMediaMetadataProvider {
    fun resolve(itemId: String, url: String): KitharaTrackMetadata

    companion object {
        /** Fallback provider deriving the track title from the final URL path segment. */
        val Default: KitharaMediaMetadataProvider = KitharaMediaMetadataProvider { _, url ->
            val segment = Uri.parse(url).lastPathSegment?.takeIf { it.isNotBlank() }
                ?: url.substringAfterLast('/').ifBlank { url }
            KitharaTrackMetadata(title = segment)
        }
    }
}
