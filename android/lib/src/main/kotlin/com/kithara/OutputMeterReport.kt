package com.kithara

/** Linear sample peaks for one complete stereo window. [sequence] changes with each window. */
data class OutputMeterReport(val left: Float, val right: Float, val sequence: ULong)
