package app.qingjian.inputmethod

import android.app.Application
import android.content.ComponentCallbacks2
import app.qingjian.inputmethod.core.AppLog
import app.qingjian.inputmethod.core.Engine
import app.qingjian.inputmethod.service.KeyboardVisibility
import app.qingjian.inputmethod.voice.MemoryTrimAction
import app.qingjian.inputmethod.voice.VoiceMemoryPolicy

/** 应用进程的入口：输入法、设置页、翻译都在这一个进程里，日志在这里先装上。 */
class QingjianApp : Application() {
    val clipboardWatcher by lazy { app.qingjian.inputmethod.clipboard.ClipboardWatcher(this) }

    override fun onCreate() {
        super.onCreate()
        AppLog.init(this)
        app.qingjian.inputmethod.clipboard.ClipboardImports.recover(java.io.File(filesDir, "user/clipboard-import"))
        app.qingjian.inputmethod.clipboard.sync.ClipboardSync.apply(this)
        clipboardWatcher.start()
        app.qingjian.inputmethod.update.Updates.start(this)
        app.qingjian.inputmethod.voice.VoiceModel.cleanup(this)
        app.qingjian.inputmethod.cloud.MemberAccount.start(this)
    }

    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        val action = VoiceMemoryPolicy.classifyTrimLevel(level)
        val released = when (action) {
            MemoryTrimAction.AGGRESSIVE -> {
                Engine.trimUiMemoryAll()
                Engine.trimVoiceMemory(urgent = true, minIdleMs = 0L)
            }
            MemoryTrimAction.UI_HIDDEN -> {
                Engine.trimUiMemoryAll()
                if (!KeyboardVisibility.visible) {
                    Engine.trimVoiceMemory(urgent = false, minIdleMs = 0L)
                } else {
                    false
                }
            }
            MemoryTrimAction.GENTLE_VOICE -> {
                Engine.trimVoiceMemory(urgent = false, minIdleMs = VoiceMemoryPolicy.IDLE_MIN_AGE_MS)
            }
            MemoryTrimAction.NONE -> false
        }
        AppLog.info("trim memory: level=$level action=$action releasedVoice=$released")
    }

    @Suppress("DEPRECATION")
    override fun onLowMemory() {
        super.onLowMemory()
        Engine.trimUiMemoryAll()
        val released = Engine.trimVoiceMemory(urgent = true, minIdleMs = 0L)
        AppLog.info("trim memory: level=${ComponentCallbacks2.TRIM_MEMORY_COMPLETE} action=${MemoryTrimAction.AGGRESSIVE} releasedVoice=$released")
    }
}
