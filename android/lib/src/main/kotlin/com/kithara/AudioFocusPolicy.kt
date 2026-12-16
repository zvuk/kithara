package com.kithara

/**
 * Whether [KitharaPlayer] takes Android audio focus for playback.
 */
enum class AudioFocusPolicy {
    /** Request focus on play and abandon it on stop, permanent loss, or close. */
    Auto,

    /** Do not request or abandon audio focus. */
    Disabled,
}
