package app.qingjian.inputmethod.service.input

/** 按字符记最近的引擎上屏位置，最低位对应即将删掉的字符。 */
internal class BackspaceNotifyBudget {
    private var commits = 0L

    fun addCommit(text: String) {
        val count = text.codePointCount(0, text.length)
        if (count == 0) return
        commits = if (count >= 64) -1L else (commits shl count) or ((1L shl count) - 1)
    }

    fun addPlainText(text: String) {
        val count = text.codePointCount(0, text.length)
        commits = if (count >= 64) 0L else commits shl count
    }

    fun notifyBackspace(notify: () -> Unit) {
        val tracked = commits and 1L != 0L
        commits = commits ushr 1
        if (tracked) notify()
    }

    fun clear() {
        commits = 0
    }
}
