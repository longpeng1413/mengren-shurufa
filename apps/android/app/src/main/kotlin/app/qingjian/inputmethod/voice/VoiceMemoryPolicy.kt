package app.qingjian.inputmethod.voice

import android.app.ActivityManager
import android.content.ComponentCallbacks2
import android.content.Context

internal enum class MemoryTrimAction {
    NONE,
    GENTLE_VOICE,
    UI_HIDDEN,
    AGGRESSIVE,
}

internal data class DeviceMemorySnapshot(
    val totalBytes: Long,
    val availBytes: Long,
    val lowMemory: Boolean,
)

internal object VoiceMemoryPolicy {
    const val HIDE_GRACE_MS = 15_000L
    const val IDLE_MIN_AGE_MS = 12_000L
    const val PREWARM_MIN_TOTAL_BYTES = 12L * 1024 * 1024 * 1024
    const val PREWARM_MIN_AVAIL_BYTES = 3_500L * 1024 * 1024

    fun shouldPrewarmOnShow(
        isOffline: Boolean,
        isPrivate: Boolean,
        modelId: String,
        totalMemBytes: Long,
        availMemBytes: Long,
        lowMemory: Boolean,
    ): Boolean {
        if (!isOffline || isPrivate || lowMemory) return false
        if (modelId != VoiceConfig.MODEL_SENSEVOICE) return false
        return totalMemBytes >= PREWARM_MIN_TOTAL_BYTES && availMemBytes >= PREWARM_MIN_AVAIL_BYTES
    }

    // Android RUNNING_LOW(10)/CRITICAL(15) 小于 UI_HIDDEN(20)
    @Suppress("DEPRECATION")
    fun classifyTrimLevel(level: Int): MemoryTrimAction = when (level) {
        ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW,
        ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL,
        ComponentCallbacks2.TRIM_MEMORY_BACKGROUND,
        ComponentCallbacks2.TRIM_MEMORY_MODERATE,
        ComponentCallbacks2.TRIM_MEMORY_COMPLETE,
        -> MemoryTrimAction.AGGRESSIVE
        ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN -> MemoryTrimAction.UI_HIDDEN
        ComponentCallbacks2.TRIM_MEMORY_RUNNING_MODERATE -> MemoryTrimAction.GENTLE_VOICE
        else -> if (level >= ComponentCallbacks2.TRIM_MEMORY_BACKGROUND) {
            MemoryTrimAction.AGGRESSIVE
        } else {
            MemoryTrimAction.NONE
        }
    }

    fun queryDeviceMemory(context: Context): DeviceMemorySnapshot {
        val manager = context.getSystemService(ActivityManager::class.java)
            ?: return DeviceMemorySnapshot(0L, 0L, true)
        return runCatching {
            val info = ActivityManager.MemoryInfo()
            manager.getMemoryInfo(info)
            DeviceMemorySnapshot(info.totalMem, info.availMem, info.lowMemory)
        }.getOrElse { DeviceMemorySnapshot(0L, 0L, true) }
    }
}
