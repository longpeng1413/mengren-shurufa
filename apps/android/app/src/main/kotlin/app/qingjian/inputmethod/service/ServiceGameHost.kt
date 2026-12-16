package app.qingjian.inputmethod.service

import android.content.res.Configuration
import android.graphics.Rect
import android.inputmethodservice.InputMethodService
import android.view.View
import app.qingjian.inputmethod.R
import app.qingjian.inputmethod.settings.GameKeyboard
import app.qingjian.inputmethod.theme.Palette

/**
 * 游戏悬浮键盘的宿主状态、可触摸区域计算与拖动栏回调处理。
 */
internal class ServiceGameHost(
    private val service: QingjianInputMethodService,
    private val writeQuietly: (() -> Unit) -> Unit,
    private val rebuildInputView: () -> Unit,
    private val hideKeyboard: () -> Unit,
) : GameFrame.Listener {
    private var gameFrame: GameFrame? = null
    var gamePackage: String? = null
        private set
    private val gameTouch = Rect()

    fun targetPackage(): String? =
        service.currentInputEditorInfo?.packageName?.takeIf { GameKeyboard.wanted(service, it) }

    fun attachOrUnwrap(
        game: String?,
        gameSettings: GameKeyboard?,
        theme: String,
        panel: InputPanel,
    ): View? {
        gamePackage = game
        if (game != null && gameSettings != null) {
            val (x, y) = GameKeyboard.position(service, game) ?: (0.5f to 1f)
            val frame = GameFrame(
                service,
                Palette.of(theme, dark = true),
                panel.view,
                gameSettings.size.widthFraction,
                gameSettings.transparency,
                x,
                y,
                this,
            )
            gameFrame = frame
            return frame
        }
        gameFrame = null
        return null
    }

    fun computeInsets(outInsets: InputMethodService.Insets) {
        val frame = gameFrame ?: return
        val height = service.window.window?.decorView?.height ?: return
        outInsets.contentTopInsets = height
        outInsets.visibleTopInsets = height
        frame.touchableRect(gameTouch)
        outInsets.touchableInsets = InputMethodService.Insets.TOUCHABLE_INSETS_REGION
        outInsets.touchableRegion.set(gameTouch)
    }

    val currentAppEnabled: Boolean?
        get() = service.currentInputEditorInfo?.packageName
            ?.takeIf { it != service.packageName }
            ?.let { it in GameKeyboard.load(service).apps }

    fun toggleCurrentApp() {
        val app = service.currentInputEditorInfo?.packageName ?: return
        val on = currentAppEnabled != true
        writeQuietly { ServiceFloatingEditors.applyGameKeyboardApp(service, app, on) }
        service.closePanel()
        rebuildInputView()
        if (on && service.resources.configuration.orientation != Configuration.ORIENTATION_LANDSCAPE) {
            service.toast(service.getString(R.string.game_on_in_landscape))
        }
    }

    override fun onGameMoved(x: Float, y: Float) {
        val game = gamePackage ?: return
        writeQuietly { GameKeyboard.savePosition(service, game, x, y) }
    }

    override fun onGameTransparency() {
        var next = 0
        writeQuietly { next = ServiceFloatingEditors.nextGameTransparency(service) }
        gameFrame?.setTransparency(next)
    }

    override fun onGameNormalKeyboard() {
        val game = gamePackage ?: return
        writeQuietly { GameKeyboard.setApp(service, game, on = false) }
        rebuildInputView()
        service.toast(service.getString(R.string.game_switched_off))
    }

    override fun onGameHide() = hideKeyboard()
}
