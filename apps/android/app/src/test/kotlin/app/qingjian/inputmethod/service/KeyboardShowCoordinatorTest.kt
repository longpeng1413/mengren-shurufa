package app.qingjian.inputmethod.service

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyboardShowCoordinatorTest {
    @Test fun dedups_start_input_view_and_window_shown_within_window() {
        var now = 0L
        val coordinator = KeyboardShowCoordinator(dedupWindowMs = 800L, nowMs = { now })

        assertFalse(coordinator.windowVisible)
        assertTrue(coordinator.onWindowActive())
        assertTrue(coordinator.windowVisible)

        now = 50L
        assertFalse(coordinator.onWindowActive())
        assertTrue(coordinator.windowVisible)

        now = 799L
        assertFalse(coordinator.onWindowActive())
        assertTrue(coordinator.windowVisible)
    }

    @Test fun allows_sync_again_after_dedup_window_and_tracks_visibility() {
        var now = 100L
        val coordinator = KeyboardShowCoordinator(dedupWindowMs = 800L, nowMs = { now })

        assertTrue(coordinator.onWindowActive())
        assertTrue(coordinator.windowVisible)

        coordinator.onWindowHidden()
        assertFalse(coordinator.windowVisible)

        now = 500L
        assertFalse(coordinator.onWindowActive())
        assertTrue(coordinator.windowVisible)

        now = 900L
        assertTrue(coordinator.onWindowActive())
        assertTrue(coordinator.windowVisible)

        coordinator.onWindowHidden()
        assertFalse(coordinator.windowVisible)
    }
}
