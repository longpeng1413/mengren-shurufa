package app.qingjian.inputmethod.service

import android.content.Context
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import app.qingjian.inputmethod.settings.Settings
import app.qingjian.inputmethod.core.AppLog
import app.qingjian.inputmethod.service.input.Composer

/** 编辑器回调：只在组句态检查组句末尾，其他时候维护连删缓存。 */
internal fun Composer.selectionUpdated(oldStart: Int, oldEnd: Int, start: Int, end: Int, candidatesEnd: Int) {
    if (candidatesEnd == -1) deleteHistory.selectionChanged(oldStart, oldEnd, start, end)
    if (start != end) onSelectionRangeActive()
    if (candidatesEnd != -1 && (start != candidatesEnd || end != candidatesEnd)) onCursorMovedAway()
    if (candidatesEnd == -1 && start == end) refreshCompletions()
}

internal fun logInputViewStart(info: EditorInfo, restarting: Boolean) {
    AppLog.info("start input view, inputType " + info.inputType + ", imeOptions " + info.imeOptions +
        ", restarting " + restarting)
}

internal fun settingsForInputView(context: Context, gameHeight: Int?): Settings {
    val settings = Settings.load(context)
    return if (gameHeight == null) settings else settings.copy(heightPercent = gameHeight, fullscreenAdapt = false)
}

internal fun composeVoiceText(connection: InputConnection?, text: String) {
    connection ?: return
    connection.setComposingText(text, 1)
    if (text.isEmpty()) connection.finishComposingText()
}

/** 仅当输入法视图处于激活输入态、非密码框、非私密拦截且无浮层编辑器时，将远端语音文字安全上屏。 */
internal fun commitRemoteVoiceIfAllowed(
    text: String?,
    inputViewShown: Boolean,
    voiceBlocked: Boolean,
    passwordField: Boolean,
    hasFloatingEditor: Boolean,
    connection: InputConnection?,
    beforeCommit: () -> Unit = {},
): Boolean {
    val payload = text?.takeIf { it.isNotBlank() } ?: return false
    if (!inputViewShown || voiceBlocked || passwordField || hasFloatingEditor) return false
    val ic = connection ?: return false
    beforeCommit()
    return ic.commitText(payload, 1)
}
