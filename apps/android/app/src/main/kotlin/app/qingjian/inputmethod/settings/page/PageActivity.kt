package app.qingjian.inputmethod.settings.page

import android.app.Activity
import android.os.Build
import android.os.Bundle
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowInsets
import android.widget.LinearLayout
import android.widget.ScrollView
import app.qingjian.inputmethod.settings.Settings
import app.qingjian.inputmethod.settings.widget.SettingsWidgets
import app.qingjian.inputmethod.settings.widget.Wash
import app.qingjian.inputmethod.theme.AppColors

/**
 * App 二级页的底子：与首页同样的灰底，顶栏固定、下面一列分组单独滚，自己让出系统栏（targetSdk 35 起内容强制画到系统栏下面）。
 * 子类给出 [title] 与 [content] 里的各块，[rebuild] 重画整页（滚动位置保留）。
 */
abstract class PageActivity : Activity() {
    protected lateinit var ui: SettingsWidgets
    protected val prefs by lazy { Settings.preferences(this) }
    private var scroll: ScrollView? = null
    private var column: LinearLayout? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        ui = SettingsWidgets(this, AppColors.of(this))
        ensureHost()
        rebuild()
    }

    protected abstract val title: Int

    protected abstract fun content(): List<View>

    private fun ensureHost(): LinearLayout {
        column?.let { return it }
        val hostColumn = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(ui.dp(16), 0, ui.dp(16), ui.dp(32))
        }
        val hostScroll = ScrollView(this).apply {
            isVerticalScrollBarEnabled = false
            addView(hostColumn)
        }
        val bar = ui.topBar(getString(title)) { finish() }
        bar.background = ui.barBackground(bottomLine = true)
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            addView(bar)
            addView(hostScroll, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            root.setOnApplyWindowInsetsListener { view, insets ->
                val bars = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.ime())
                view.setPadding(bars.left, 0, bars.right, bars.bottom)
                bar.setPadding(ui.dp(4), bars.top, ui.dp(4), 0)
                insets
            }
        } else {
            root.fitsSystemWindows = true
        }
        column = hostColumn
        scroll = hostScroll
        setContentView(Wash.behind(this, ui.colors, root))
        return hostColumn
    }

    protected fun rebuild() {
        val host = ensureHost()
        val scroller = scroll
        val savedScrollY = scroller?.scrollY ?: 0
        host.removeAllViews()
        content().forEach(host::addView)
        if (scroller != null && scroller.scrollY != savedScrollY) {
            scroller.scrollTo(0, savedScrollY)
        }
    }

    /** 卡片之间的间距。 */
    protected fun spaced(view: View, topDp: Int = 12) = view.apply {
        layoutParams = LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { topMargin = ui.dp(topDp) }
    }
}
