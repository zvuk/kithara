package com.kithara.example.ui

import android.view.inputmethod.InputMethodManager
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.hasScrollToIndexAction
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollToNode
import androidx.compose.ui.test.performTextReplacement
import androidx.test.platform.app.InstrumentationRegistry
import com.kithara.OutputMeterReport
import com.kithara.example.MainActivity
import com.kithara.example.ui.player.VisibleOutputMeter
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.flow.flow
import org.junit.Rule
import org.junit.Test

class PlayerOutputMeterTest {
    @get:Rule
    val compose = createAndroidComposeRule<MainActivity>()

    @Test
    fun volumeMeterShowsLeftRightPauseAndSilence() {
        val fixture = "output_meter_wav_sequence.wav"
        val base = requireNotNull(InstrumentationRegistry.getArguments().getString("KITHARA_TEST_SERVER_URL"))
        compose.onNode(hasSetTextAction()).performTextReplacement("${base.trimEnd('/')}/signal/$fixture")
        compose.onNodeWithText("Add").performClick()
        val activity = compose.activity
        compose.runOnIdle {
            val ime = activity.getSystemService(InputMethodManager::class.java)
            ime.hideSoftInputFromWindow(activity.window.decorView.windowToken, 0)
        }
        compose.onNode(hasScrollToIndexAction()).performScrollToNode(hasText(fixture))
        compose.onNodeWithText(fixture).performClick()

        compose.waitUntil(20_000) { level("Left output") > 0.4f && level("Right output") < 0.01f }
        compose.waitUntil(8_000) { level("Left output") < 0.01f && level("Right output") > 0.2f }
        compose.onNodeWithContentDescription("Pause").performClick()
        compose.waitUntil(2_000) { level("Left output") == 0f && level("Right output") == 0f }
        compose.onNodeWithContentDescription("Play").performClick()
        compose.waitUntil(3_000) { level("Right output") > 0.2f }
        compose.waitUntil(8_000) { level("Left output") == 0f && level("Right output") == 0f }
    }

    private fun level(channel: String): Float =
        compose.onNodeWithContentDescription(channel)
            .fetchSemanticsNode().config[SemanticsProperties.ProgressBarRangeInfo].current
}

class OutputMeterVisibilityTest {
    @get:Rule
    val compose = createComposeRule()

    @Test
    fun removingTheMeterCancelsItsOnlyReader() {
        val visible = mutableStateOf(true)
        val collecting = AtomicBoolean(false)
        val reports = flow {
            collecting.set(true)
            try {
                emit(OutputMeterReport(0.5f, 0f, 1uL))
                awaitCancellation()
            } finally {
                collecting.set(false)
            }
        }
        compose.setContent {
            if (visible.value) VisibleOutputMeter(reports)
        }
        compose.waitUntil(5_000) { collecting.get() }
        compose.onNodeWithContentDescription("Left output").assertExists()

        compose.runOnIdle { visible.value = false }
        compose.waitUntil(5_000) { !collecting.get() }
        compose.onNodeWithContentDescription("Left output").assertDoesNotExist()
    }
}
