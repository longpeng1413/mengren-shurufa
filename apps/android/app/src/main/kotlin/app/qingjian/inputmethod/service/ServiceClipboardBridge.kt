package app.qingjian.inputmethod.service

import android.os.Handler
import android.os.Looper
import app.qingjian.inputmethod.R
import app.qingjian.inputmethod.clipboard.ClipboardSuggestions
import app.qingjian.inputmethod.clipboard.sync.ClipboardSync
import app.qingjian.inputmethod.clipboard.sync.NeonEdgeView
import app.qingjian.inputmethod.clipboard.sync.PrivateReceive
import app.qingjian.inputmethod.clipboard.sync.extractVoiceText
import app.qingjian.inputmethod.core.AppLog
import app.qingjian.inputmethod.core.Native
import app.qingjian.inputmethod.service.input.isPasswordField
import org.json.JSONObject

internal class ServiceClipboardBridge(
    private val service: QingjianInputMethodService,
) {
    val mainHandler = Handler(Looper.getMainLooper())
    private val suggestions by lazy { ClipboardSuggestions(service) }
    private var neon: NeonEdgeView? = null

    val syncListener = object : ClipboardSync.Listener {
        override fun onSyncEvent(type: String, event: JSONObject) {
            val glow = neon?.takeIf { ClipboardSync.neonEnabled(service) }
            when (type) {
                "phrases" -> {
                    service.phrasesChanged()
                    service.activePanel?.refreshClipboard()
                }
                "started" -> glow?.start()
                "progress" -> glow?.speed(event.optLong("speed"))
                "finished" -> {
                    glow?.finish(true)
                    service.activePanel?.refreshClipboard()
                }
                "failed" -> glow?.finish(false)
                "private_received" -> {
                    if (service.isInputViewShown && service.isPreeditEmpty && !service.hasActiveEditor) {
                        PrivateReceive.onReceived(
                            service,
                            service.currentInputConnection,
                            service.currentInputEditorInfo?.isPasswordField() == true,
                        )
                    }
                    refreshHints()
                }
                "voice_text" -> commitRemoteVoiceIfAllowed(
                    extractVoiceText(event),
                    service.isInputViewShown,
                    service.voiceBlocked,
                    service.currentInputEditorInfo?.isPasswordField() == true,
                    service.hasActiveEditor,
                    service.currentInputConnection,
                ) { service.prepareRemoteVoiceCommit() }
            }
        }
    }

    private var polling = false

    private val hintRefresh = object : Runnable {
        override fun run() {
            refreshHints()
            if (polling && service.isInputViewShown) {
                mainHandler.postDelayed(this, 500L)
            } else {
                polling = false
            }
        }
    }

    fun attachOverlay(panel: InputPanel, gameMode: Boolean) {
        if (gameMode) {
            neon = null
            return
        }
        val glow = NeonEdgeView(service)
        neon = glow
        panel.addOverlay(glow)
    }

    fun startHintPolling() {
        if (polling) return
        polling = true
        mainHandler.removeCallbacks(hintRefresh)
        mainHandler.post(hintRefresh)
    }

    fun stopHintPolling(clearBar: Boolean) {
        polling = false
        mainHandler.removeCallbacks(hintRefresh)
        if (clearBar) {
            service.activePanel?.bar?.showPrivateHint(null)
            service.activePanel?.bar?.showClipboardHint(null)
            suggestions.hide()
        }
    }

    fun refreshHints() {
        val shown = service.isInputViewShown
        val noEditor = !service.hasActiveEditor
        val hint = when {
            !shown || !PrivateReceive.enabled(service) || !noEditor -> null
            PrivateReceive.pending() -> R.string.private_fill_hint
            else -> null
        }
        service.activePanel?.bar?.showPrivateHint(hint)
        service.activePanel?.bar?.showClipboardHint(if (shown && noEditor) suggestions.label() else null)
    }

    fun onClipboardInput() {
        if (!service.isInputViewShown || !service.isPreeditEmpty || service.hasActiveEditor) return
        suggestions.input(service.currentInputConnection)
        refreshHints()
    }

    fun onClipboardDismiss() {
        suggestions.dismiss()
        refreshHints()
    }

    fun onClipboardBlocked() = suggestions.blocked()

    fun onPrivateDismiss() {
        runCatching { Native.clipboardSyncPrivateClear() }
            .onFailure { AppLog.warn("clear private clipboard payload failed: ${it.javaClass.name}") }
        refreshHints()
    }

    fun privateInput() {
        if (!service.isPreeditEmpty || service.hasActiveEditor) {
            service.toast(service.getString(R.string.private_finish_composing))
            return
        }
        PrivateReceive.input(
            service,
            service.currentInputConnection,
            service.currentInputEditorInfo?.isPasswordField() == true,
        )
        refreshHints()
    }
}
