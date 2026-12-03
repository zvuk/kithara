package com.kithara.example.ui.player

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.kithara.OutputMeterReport
import com.kithara.example.ui.player.components.StereoOutputMeter
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.collectLatest

@Composable
internal fun PlayerRoute(viewModel: PlayerViewModel) {
    val uiState by viewModel.uiState.collectAsStateWithLifecycle()

    val reports = remember(viewModel) { viewModel.observeOutputMeter() }
    PlayerScreen(
        uiState = uiState,
        onEvent = viewModel::onEvent,
        volumeMeter = { VisibleOutputMeter(reports) },
    )
}

@Composable
internal fun VisibleOutputMeter(reports: Flow<OutputMeterReport?>) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var placed by remember { mutableStateOf(false) }
    var report by remember { mutableStateOf<OutputMeterReport?>(null) }
    LaunchedEffect(lifecycle, reports) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            snapshotFlow { placed }.collectLatest { visible ->
                if (visible) {
                    try {
                        reports.collect { report = it }
                    } finally {
                        report = null
                    }
                }
            }
        }
    }
    StereoOutputMeter(
        report,
        Modifier.onGloballyPositioned { position ->
            val bounds = position.boundsInWindow()
            placed = bounds.width > 0f && bounds.height > 0f
        },
    )
}
