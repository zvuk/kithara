package com.kithara

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.BeforeClass
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class KitharaPlayerTest {

    companion object {
        @JvmStatic
        @BeforeClass
        fun setUpClass() {
            val context = ApplicationProvider.getApplicationContext<Context>()
            Kithara.initialize(context, TestTransport.okHttp)
        }
    }

    @Test
    fun initCreatesPlayerWithUnknownStatus() {
        KitharaPlayer().use { player ->
            assertEquals(PlayerStatus.Unknown, player.status)
            assertEquals(0.0, player.currentTime, 0.0)
            assertNull(player.duration)
            assertNull(player.error)
        }
    }

    @Test
    fun playingRateIsOne() {
        KitharaPlayer().use { player ->
            assertEquals(1.0f, player.playingRate, 0.0f)
        }
    }

    @Test
    fun crossfadeSettingsRoundTripAndRejectInvalidValues() {
        KitharaPlayer().use { player ->
            val settings = CrossfadeSettings(CrossfadeLength.Seconds(2.5f), CrossfadeCurve.Linear, 0.25f, 0.3f)
            player.crossfadeSettings = settings
            assertEquals(settings, player.crossfadeSettings)
            org.junit.Assert.assertThrows(IllegalArgumentException::class.java) {
                CrossfadeSettings(duration = CrossfadeLength.Seconds(-1f))
            }
            org.junit.Assert.assertThrows(IllegalArgumentException::class.java) {
                CrossfadeSettings(depth = Float.NaN)
            }
        }
    }

    @Test
    fun queuePolicyRoundTrips() {
        KitharaPlayer().use { player ->
            player.playbackOrder = PlaybackOrder.Shuffle
            player.actionAtItemEnd = ActionAtItemEnd.Pause
            assertEquals(PlaybackOrder.Shuffle, player.playbackOrder)
            assertEquals(ActionAtItemEnd.Pause, player.actionAtItemEnd)
        }
    }

    @Test
    fun configuredCrossfadeSettingsApplyAtConstruction() {
        val settings = CrossfadeSettings(duration = CrossfadeLength.Seconds(3.5f))
        KitharaPlayer(KitharaPlayer.Config(crossfadeSettings = settings)).use { player ->
            assertEquals(settings, player.crossfadeSettings)
        }
    }

    @Test
    fun itemsStartsEmpty() {
        KitharaPlayer().use { player ->
            assertTrue(player.items.isEmpty())
        }
    }

    @Test
    fun removeAllItemsOnEmptyQueueDoesNotCrash() {
        KitharaPlayer().use { player ->
            player.removeAllItems()

            assertTrue(player.items.isEmpty())
        }
    }

    @Test
    fun removeUpdatesItemsSnapshot() {
        KitharaPlayer().use { player ->
            val item = KitharaPlayerItem("https://example.com/audio.mp3")

            player.insert(item)
            assertEquals(listOf(item.id), player.items.map(KitharaPlayerItem::id))

            player.remove(item)

            assertTrue(player.items.isEmpty())
        }
    }
}
