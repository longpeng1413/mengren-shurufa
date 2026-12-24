package app.qingjian.inputmethod.service

import android.os.SystemClock

internal object KeyboardVisibility {
    @Volatile
    var visible: Boolean = false
}

internal class KeyboardShowCoordinator(
    private val dedupWindowMs: Long = 800L,
    private val nowMs: () -> Long = { SystemClock.elapsedRealtime() },
) {
    var windowVisible: Boolean = false
        private set

    private var lastSyncedAtMs: Long = Long.MIN_VALUE

    fun onWindowActive(): Boolean {
        windowVisible = true
        val now = nowMs()
        if (lastSyncedAtMs != Long.MIN_VALUE && now >= lastSyncedAtMs && now - lastSyncedAtMs < dedupWindowMs) {
            return false
        }
        lastSyncedAtMs = now
        return true
    }

    fun onWindowHidden() {
        windowVisible = false
    }
}
