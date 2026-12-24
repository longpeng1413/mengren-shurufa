package app.qingjian.inputmethod.voice

import android.content.ComponentCallbacks2
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class VoiceMemoryPolicyTest {
    @Test fun qwen3_never_prewarms_on_android_even_on_high_ram() {
        val ram16g = 16L * 1024 * 1024 * 1024
        val avail8g = 8L * 1024 * 1024 * 1024
        assertFalse(
            VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = true,
                isPrivate = false,
                modelId = VoiceConfig.MODEL_QWEN3,
                totalMemBytes = ram16g,
                availMemBytes = avail8g,
                lowMemory = false,
            ),
        )
        assertFalse(
            VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = true,
                isPrivate = false,
                modelId = "unknown-model",
                totalMemBytes = ram16g,
                availMemBytes = avail8g,
                lowMemory = false,
            ),
        )
    }

    @Test fun sensevoice_prewarms_only_on_high_ram_non_private_devices() {
        val ram12g = VoiceMemoryPolicy.PREWARM_MIN_TOTAL_BYTES
        val ram8g = 8L * 1024 * 1024 * 1024
        val availEnough = VoiceMemoryPolicy.PREWARM_MIN_AVAIL_BYTES
        val availLow = availEnough - 1L

        assertTrue(
            VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = true,
                isPrivate = false,
                modelId = VoiceConfig.MODEL_SENSEVOICE,
                totalMemBytes = ram12g,
                availMemBytes = availEnough,
                lowMemory = false,
            ),
        )
        assertFalse(
            VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = true,
                isPrivate = false,
                modelId = VoiceConfig.MODEL_SENSEVOICE,
                totalMemBytes = ram8g,
                availMemBytes = availEnough,
                lowMemory = false,
            ),
        )
        assertFalse(
            VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = true,
                isPrivate = false,
                modelId = VoiceConfig.MODEL_SENSEVOICE,
                totalMemBytes = ram12g,
                availMemBytes = availLow,
                lowMemory = false,
            ),
        )
        assertFalse(
            VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = true,
                isPrivate = false,
                modelId = VoiceConfig.MODEL_SENSEVOICE,
                totalMemBytes = ram12g,
                availMemBytes = availEnough,
                lowMemory = true,
            ),
        )
        assertFalse(
            VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = true,
                isPrivate = true,
                modelId = VoiceConfig.MODEL_SENSEVOICE,
                totalMemBytes = ram12g,
                availMemBytes = availEnough,
                lowMemory = false,
            ),
        )
        assertFalse(
            VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = false,
                isPrivate = false,
                modelId = VoiceConfig.MODEL_SENSEVOICE,
                totalMemBytes = ram12g,
                availMemBytes = availEnough,
                lowMemory = false,
            ),
        )
    }

    @Suppress("DEPRECATION")
    @Test fun classify_trim_level_handles_running_low_and_critical_below_ui_hidden() {
        assertEquals(
            MemoryTrimAction.GENTLE_VOICE,
            VoiceMemoryPolicy.classifyTrimLevel(ComponentCallbacks2.TRIM_MEMORY_RUNNING_MODERATE),
        )
        assertEquals(
            MemoryTrimAction.AGGRESSIVE,
            VoiceMemoryPolicy.classifyTrimLevel(ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW),
        )
        assertEquals(
            MemoryTrimAction.AGGRESSIVE,
            VoiceMemoryPolicy.classifyTrimLevel(ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL),
        )
        assertEquals(
            MemoryTrimAction.UI_HIDDEN,
            VoiceMemoryPolicy.classifyTrimLevel(ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN),
        )
        assertEquals(
            MemoryTrimAction.AGGRESSIVE,
            VoiceMemoryPolicy.classifyTrimLevel(ComponentCallbacks2.TRIM_MEMORY_BACKGROUND),
        )
        assertEquals(
            MemoryTrimAction.AGGRESSIVE,
            VoiceMemoryPolicy.classifyTrimLevel(ComponentCallbacks2.TRIM_MEMORY_MODERATE),
        )
        assertEquals(
            MemoryTrimAction.AGGRESSIVE,
            VoiceMemoryPolicy.classifyTrimLevel(ComponentCallbacks2.TRIM_MEMORY_COMPLETE),
        )
        assertEquals(MemoryTrimAction.NONE, VoiceMemoryPolicy.classifyTrimLevel(0))
        assertEquals(MemoryTrimAction.AGGRESSIVE, VoiceMemoryPolicy.classifyTrimLevel(90))
    }
}
