package com.kithara

/**
 * Linear absolute sample peaks of one complete stereo output window.
 *
 * Values are amplitudes, not dBFS: `1.0` is full scale and louder output reads above it.
 */
data class OutputLevels(val left: Float, val right: Float)
