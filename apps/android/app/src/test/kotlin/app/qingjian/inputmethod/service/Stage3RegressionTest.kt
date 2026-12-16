package app.qingjian.inputmethod.service

import app.qingjian.inputmethod.service.input.BackspaceNotifyBudget
import app.qingjian.inputmethod.service.input.hasComplexTail
import app.qingjian.inputmethod.service.input.isExpectedBackspace
import app.qingjian.inputmethod.settings.GameKeyboard
import app.qingjian.inputmethod.settings.Settings
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class Stage3RegressionTest {
    @Test fun learnedCommitNotifiesAndPunctuationDoesNotClearBudget() {
        val budget = BackspaceNotifyBudget()
        var notifications = 0
        budget.addCommit("你好")
        budget.addPlainText("。")
        budget.notifyBackspace { notifications++ }
        assertEquals(0, notifications)
        repeat(500) { budget.notifyBackspace { notifications++ } }
        assertEquals(2, notifications)
    }

    @Test fun heightAndGameOpacityAreUserSettings() {
        assertFalse(ServiceExternalSync.isRuntimeSettingKey(Settings.KEY_HEIGHT))
        assertFalse(ServiceExternalSync.isRuntimeSettingKey(GameKeyboard.KEY_TRANSPARENCY))
        assertTrue(ServiceExternalSync.isRuntimeSettingKey(Settings.KEY_LANGUAGE))
    }

    @Test fun compoundTailRequiresFreshEditorContext() {
        for (text in listOf("❤️", "👩‍💻", "🇨🇳", "👍🏽", "a\u0301")) assertTrue(hasComplexTail(text))
        assertFalse(hasComplexTail("普通字😀"))
    }
    @Test fun externalSelectionJumpInvalidatesPredictedBackspace() {
        assertTrue(isExpectedBackspace(9, 9, 8, 8, 1))
        assertFalse(isExpectedBackspace(9, 9, 3, 3, 1))
        assertFalse(isExpectedBackspace(9, 9, 8, 9, 1))
        assertFalse(isExpectedBackspace(9, 9, 8, 8, 0))
    }

}
