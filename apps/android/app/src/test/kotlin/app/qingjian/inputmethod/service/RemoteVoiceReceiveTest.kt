package app.qingjian.inputmethod.service

import android.view.inputmethod.InputConnection
import app.qingjian.inputmethod.clipboard.sync.normalizeVoiceTextEvent
import java.lang.reflect.Proxy
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class RemoteVoiceReceiveTest {
    private class CommitRecorder {
        val committed = mutableListOf<Pair<String, Int>>()

        val connection: InputConnection = Proxy.newProxyInstance(
            InputConnection::class.java.classLoader,
            arrayOf(InputConnection::class.java),
        ) { _, method, args ->
            when (method.name) {
                "commitText" -> {
                    committed += (args[0]?.toString().orEmpty()) to (args[1] as Int)
                    true
                }
                else -> when (method.returnType) {
                    java.lang.Boolean.TYPE -> false
                    java.lang.Integer.TYPE -> 0
                    else -> null
                }
            }
        } as InputConnection
    }

    @Test fun extractVoiceTextReadsValidPayloadAndRejectsBlankOrOtherEvents() {
        assertEquals("电脑语音直输", normalizeVoiceTextEvent("voice_text", true, "电脑语音直输"))
        assertNull(normalizeVoiceTextEvent("voice_text", true, "   "))
        assertNull(normalizeVoiceTextEvent("voice_text", false, null))
        assertNull(normalizeVoiceTextEvent("finished", true, "普通剪贴板"))
    }

    @Test fun commitRemoteVoiceOnlyCommitsWhenActiveAndNonPassword() {
        val recorder = CommitRecorder()
        var prepared = 0
        val extracted = normalizeVoiceTextEvent("voice_text", true, "远程语音上屏")

        assertTrue(
            commitRemoteVoiceIfAllowed(
                text = extracted,
                inputViewShown = true,
                voiceBlocked = false,
                passwordField = false,
                hasFloatingEditor = false,
                connection = recorder.connection,
                beforeCommit = { prepared++ },
            ),
        )
        assertEquals(listOf("远程语音上屏" to 1), recorder.committed)
        assertEquals(1, prepared)

        // 键盘未弹出激活：静默丢弃
        assertFalse(
            commitRemoteVoiceIfAllowed(
                text = "不应上屏1",
                inputViewShown = false,
                voiceBlocked = false,
                passwordField = false,
                hasFloatingEditor = false,
                connection = recorder.connection,
                beforeCommit = { prepared++ },
            ),
        )
        // 私密输入拦截（voiceBlocked = true）：静默丢弃
        assertFalse(
            commitRemoteVoiceIfAllowed(
                text = "不应上屏2",
                inputViewShown = true,
                voiceBlocked = true,
                passwordField = false,
                hasFloatingEditor = false,
                connection = recorder.connection,
                beforeCommit = { prepared++ },
            ),
        )
        // 密码框（passwordField = true）：静默丢弃
        assertFalse(
            commitRemoteVoiceIfAllowed(
                text = "不应上屏3",
                inputViewShown = true,
                voiceBlocked = false,
                passwordField = true,
                hasFloatingEditor = false,
                connection = recorder.connection,
                beforeCommit = { prepared++ },
            ),
        )
        // 浮层编辑条开启中：静默丢弃
        assertFalse(
            commitRemoteVoiceIfAllowed(
                text = "不应上屏4",
                inputViewShown = true,
                voiceBlocked = false,
                passwordField = false,
                hasFloatingEditor = true,
                connection = recorder.connection,
                beforeCommit = { prepared++ },
            ),
        )
        assertEquals(1, recorder.committed.size)
        assertEquals(1, prepared)
    }
}
