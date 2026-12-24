package app.qingjian.inputmethod.service

import android.content.SharedPreferences
import android.content.res.Configuration
import android.inputmethodservice.InputMethodService
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.widget.Toast
import app.qingjian.inputmethod.QingjianApp
import app.qingjian.inputmethod.R
import app.qingjian.inputmethod.candidates.CandidateBarView
import app.qingjian.inputmethod.clipboard.sync.ClipboardSync
import app.qingjian.inputmethod.clipboard.sync.PrivateSend
import app.qingjian.inputmethod.cloud.CloudConfig
import app.qingjian.inputmethod.cloud.Network
import app.qingjian.inputmethod.cloud.SecretStore
import app.qingjian.inputmethod.core.AppLog
import app.qingjian.inputmethod.core.Engine
import app.qingjian.inputmethod.core.InputOptions
import app.qingjian.inputmethod.core.frame.Candidate
import app.qingjian.inputmethod.core.store.PhraseItem
import app.qingjian.inputmethod.keyboard.Haptics
import app.qingjian.inputmethod.keyboard.KeyboardView
import app.qingjian.inputmethod.keyboard.ShiftState
import app.qingjian.inputmethod.keyboard.layout.FlickSymbols
import app.qingjian.inputmethod.keyboard.layout.Key
import app.qingjian.inputmethod.panel.PanelActions
import app.qingjian.inputmethod.panel.PanelKind
import app.qingjian.inputmethod.panel.VoicePanel
import app.qingjian.inputmethod.panel.editor.FloatingEditor
import app.qingjian.inputmethod.service.input.Composer
import app.qingjian.inputmethod.service.input.Language
import app.qingjian.inputmethod.service.input.enterLabel
import app.qingjian.inputmethod.service.input.isPasswordField
import app.qingjian.inputmethod.service.input.wantsDirectInput
import app.qingjian.inputmethod.service.input.wantsNumbers
import app.qingjian.inputmethod.service.input.wantsPrivacy
import app.qingjian.inputmethod.settings.BottomAction
import app.qingjian.inputmethod.settings.GameKeyboard
import app.qingjian.inputmethod.settings.Settings
import app.qingjian.inputmethod.settings.ToolbarTool
import app.qingjian.inputmethod.settings.page.CloudSettingsActivity
import app.qingjian.inputmethod.settings.page.VoiceSettingsActivity
import app.qingjian.inputmethod.translate.QuickTranslate
import app.qingjian.inputmethod.translate.TranslateBar
import app.qingjian.inputmethod.voice.VoiceConfig
import app.qingjian.inputmethod.voice.VoiceInput
import app.qingjian.inputmethod.voice.VoiceMemoryPolicy

/** 输入法服务：管生命周期、设置与视图，输入逻辑在 [Composer]。 */
class QingjianInputMethodService :
    InputMethodService(),
    Composer.Host,
    CandidateBarView.Listener,
    KeyboardView.Listener,
    PanelActions,
    VoiceInput.Host {
    private lateinit var engine: Engine
    private lateinit var composer: Composer
    private var panel: InputPanel? = null

    private var enterLabel: String? = null
    private var shownPreedit = ""
    private var shownCandidates: List<Candidate> = emptyList()
    private var resizeFrom: Int? = null
    private var reopenPanel: PanelKind? = null

    private val clipboardWatcher get() = (application as QingjianApp).clipboardWatcher
    private val clipboardBridge by lazy { ServiceClipboardBridge(this) }
    private val showCoordinator = KeyboardShowCoordinator()
    private val hideReleaseRunnable = Runnable {
        if (!showCoordinator.windowVisible && !voice.active) {
            engine.trimUiMemory()
            Engine.trimVoiceMemory(urgent = false, minIdleMs = VoiceMemoryPolicy.IDLE_MIN_AGE_MS)
        }
    }

    private var editor: FloatingEditor? = null

    internal val activePanel: InputPanel? get() = panel
    internal val hasActiveEditor: Boolean get() = editor != null
    internal val isPreeditEmpty: Boolean get() = shownPreedit.isEmpty()

    internal fun prepareRemoteVoiceCommit() {
        composer.prepareVoice()
        composer.deleteHistory.invalidateContext()
    }

    override fun onClipboardInput() = clipboardBridge.onClipboardInput()
    override fun onClipboardDismiss() = clipboardBridge.onClipboardDismiss()
    override fun onClipboardBlocked() = clipboardBridge.onClipboardBlocked()
    override fun onPrivateDismiss() = clipboardBridge.onPrivateDismiss()

    private lateinit var quickTranslate: QuickTranslate
    private lateinit var voice: VoiceInput

    /** 返回键关了面板，它的抬起也要吞掉。 */
    private var backConsumed = false

    private var writingSettings = false

    private inline fun writeSetting(block: () -> Unit) {
        writingSettings = true
        try {
            block()
        } finally {
            writingSettings = false
        }
    }

    private val gameHost by lazy {
        ServiceGameHost(
            this,
            writeQuietly = { block -> writeSetting(block) },
            rebuildInputView = {
                setInputView(onCreateInputView())
                updateFullscreenMode()
            },
            hideKeyboard = ::onHideKeyboard,
        )
    }

    private var externalSync: ServiceExternalSync? = null

    private fun ensureExternalSync(): ServiceExternalSync =
        externalSync ?: ServiceExternalSync(this, clipboardBridge.mainHandler) { block -> writeSetting(block) }
            .also { externalSync = it }

    private val rebuildForFlick = Runnable {
        setInputView(onCreateInputView())
    }

    private val settingsListener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
        if (writingSettings || ServiceExternalSync.isRuntimeSettingKey(key)) return@OnSharedPreferenceChangeListener
        if (key?.startsWith(FlickSymbols.PREFIX) == true) {
            clipboardBridge.mainHandler.removeCallbacks(rebuildForFlick)
            clipboardBridge.mainHandler.post(rebuildForFlick)
            return@OnSharedPreferenceChangeListener
        }
        setInputView(onCreateInputView())
    }
    private val cloudListener = SharedPreferences.OnSharedPreferenceChangeListener { _, _ -> syncCloud() }
    private val voiceListener = SharedPreferences.OnSharedPreferenceChangeListener { _, _ -> syncVoice() }

    private fun syncVoice() {
        engine.setVoice(VoiceConfig.load(this))
    }

    private fun syncCloud(settings: Settings = Settings.load(this), translate: Boolean = false): Boolean {
        val translating = translate || editor is TranslateBar
        val cloud by lazy { CloudConfig.load(this, if (translating) "translate" else "predict") }
        engine.setGlossFill(if (settings.glossFill) CloudConfig.load(this, "gloss") else null)
        val predict = !translating && settings.cloudPredict && (!settings.cloudWifiOnly || Network.onWifi(this))
        return engine.setCloud(cloud, predict)
    }

    override fun onCreate() {
        super.onCreate()
        AppLog.info("ime create")
        engine = Engine(this) {
            composer.onEngineReady()
            syncCloud()
            syncVoice()
        }
        composer = Composer(engine, this)
        quickTranslate = QuickTranslate(engine) { currentInputConnection }
        voice = VoiceInput(this, engine, this)
        Settings.load(this).let { settings ->
            composer.restoreLanguages(
                Language.of(settings.language, Language.CHINESE),
                Language.of(settings.partner, Language.ENGLISH),
            )
        }
        Settings.preferences(this).registerOnSharedPreferenceChangeListener(settingsListener)
        SecretStore.prefs(this).registerOnSharedPreferenceChangeListener(cloudListener)
        VoiceConfig.prefs(this).registerOnSharedPreferenceChangeListener(voiceListener)
        clipboardWatcher.onChanged = { panel?.refreshClipboard() }
        ClipboardSync.addListener(clipboardBridge.syncListener)
        ClipboardSync.apply(this)
    }

    override fun onDestroy() {
        showCoordinator.onWindowHidden()
        KeyboardVisibility.visible = false
        clipboardBridge.mainHandler.removeCallbacks(hideReleaseRunnable)
        clipboardBridge.mainHandler.removeCallbacks(rebuildForFlick)
        clipboardBridge.stopHintPolling(clearBar = false)
        clipboardBridge.mainHandler.removeCallbacksAndMessages(null)
        externalSync?.close()
        externalSync = null
        panel = null
        AppLog.info("ime destroy")
        clipboardWatcher.onChanged = null
        ClipboardSync.removeListener(clipboardBridge.syncListener)
        Settings.preferences(this).unregisterOnSharedPreferenceChangeListener(settingsListener)
        SecretStore.prefs(this).unregisterOnSharedPreferenceChangeListener(cloudListener)
        VoiceConfig.prefs(this).unregisterOnSharedPreferenceChangeListener(voiceListener)
        engine.trimUiMemory()
        Engine.trimVoiceMemory(urgent = true, minIdleMs = 0L)
        engine.close()
        super.onDestroy()
    }

    override fun onCreateInputView(): View {
        voice.cancel()
        val game = gameHost.targetPackage()
        val gameSettings = game?.let { GameKeyboard.load(this) }
        val settings = settingsForInputView(this, gameSettings?.size?.heightPercent)
        composer.layout = settings.layout
        composer.traditional = settings.traditional
        composer.keepChinese = settings.keepChinese
        composer.shuangpinScheme = settings.shuangpinScheme
        composer.shuangpinRawPreedit = settings.shuangpinRawPreedit
        composer.wubiMixed = settings.wubiMixed
        composer.options = settings.inputOptions.let { options ->
            if (gameSettings?.glosses == false) options.copy(learningLanguage = InputOptions.LEARNING_OFF) else options
        }
        composer.englishCandidates = settings.englishCandidates
        engine.setAppearance(settings.theme, settings.textSize.scale)
        syncCloud(settings)
        composer.applyScheme()
        val panel = InputPanel(
            this, settings, this,
            stripSource = { highlighted, dark, visibleWidth, scrollX ->
                engine.renderStrip(highlighted, dark, visibleWidth, scrollX)
            },
            keyboardListener = this,
            actions = this,
            onBottomAction = ::onBottomAction,
            floating = game != null,
        )
        this.panel = panel
        showKeyboard()
        showSideItems(emptyList())
        reopenPanel?.let(panel::open)
        reopenPanel = null
        gameHost.attachOrUnwrap(game, gameSettings, settings.theme, panel)?.let { frame ->
            clipboardBridge.attachOverlay(panel, gameMode = true)
            return frame
        }
        clipboardBridge.attachOverlay(panel, gameMode = false)
        return panel.view
    }

    override fun onEvaluateFullscreenMode(): Boolean =
        gameHost.targetPackage() == null && super.onEvaluateFullscreenMode()

    override fun onComputeInsets(outInsets: Insets) {
        super.onComputeInsets(outInsets)
        gameHost.computeInsets(outInsets)
    }

    override val gameKeyboard: Boolean?
        get() = gameHost.currentAppEnabled

    override fun toggleGameKeyboard() = gameHost.toggleCurrentApp()

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        setInputView(onCreateInputView())
    }

    override fun onStartInput(attribute: EditorInfo, restarting: Boolean) {
        super.onStartInput(attribute, restarting)
        composer.abandon()
        composer.privateInput = attribute.wantsPrivacy() || attribute.isPasswordField()
        composer.directInput = attribute.wantsDirectInput()
        composer.deleteHistory.clear()
        composer.deleteHistory.enabled = !composer.privateInput
        if (composer.privateInput) {
            voice.cancel()
            closeEditor()
        }
        enterLabel = attribute.enterLabel()
        panel?.keyboard?.enterLabel = enterLabel
        if (attribute.wantsNumbers()) composer.showNumbers()
    }

    private fun onKeyboardVisible() {
        clipboardBridge.mainHandler.removeCallbacks(hideReleaseRunnable)
        KeyboardVisibility.visible = true
        if (showCoordinator.onWindowActive()) {
            clipboardWatcher.capture()
            ClipboardSync.poke(this)
            maybePrewarmVoice()
        }
        clipboardBridge.startHintPolling()
    }

    private fun maybePrewarmVoice() {
        if (composer.privateInput) return
        val config = VoiceConfig.load(this)
        val mem = VoiceMemoryPolicy.queryDeviceMemory(this)
        if (VoiceMemoryPolicy.shouldPrewarmOnShow(
                isOffline = config.provider == VoiceConfig.PROVIDER_OFFLINE,
                isPrivate = composer.privateInput,
                modelId = config.offlineModel,
                totalMemBytes = mem.totalBytes,
                availMemBytes = mem.availBytes,
                lowMemory = mem.lowMemory,
            )
        ) {
            engine.warmupVoice()
        }
    }

    override fun onStartInputView(info: EditorInfo, restarting: Boolean) {
        super.onStartInputView(info, restarting)
        val sync = ensureExternalSync()
        sync.refresh(engine)
        logInputViewStart(info, restarting)
        sync.rememberLandscapeApp(info.packageName)
        if (panel?.stale() == true || gameHost.targetPackage() != gameHost.gamePackage) {
            setInputView(onCreateInputView())
            updateFullscreenMode()
        }
        syncCloud()
        onKeyboardVisible()
    }

    override fun onEvaluateInputViewShown(): Boolean {
        val shown = super.onEvaluateInputViewShown()
        if (!shown) {
            val config = resources.configuration
            AppLog.warn("input view not shown: keyboard ${config.keyboard}, hardKeyboardHidden ${config.hardKeyboardHidden}")
        }
        return shown
    }

    override fun onWindowShown() {
        super.onWindowShown()
        AppLog.info("window shown")
        onKeyboardVisible()
    }

    override fun onWindowHidden() {
        showCoordinator.onWindowHidden()
        KeyboardVisibility.visible = false
        clipboardBridge.mainHandler.removeCallbacks(hideReleaseRunnable)
        clipboardBridge.mainHandler.postDelayed(hideReleaseRunnable, VoiceMemoryPolicy.HIDE_GRACE_MS)
        clipboardBridge.stopHintPolling(clearBar = true)
        super.onWindowHidden()
        AppLog.info("window hidden")
        composer.deleteHistory.clear()
    }

    override fun onFinishInputView(finishingInput: Boolean) {
        clipboardBridge.stopHintPolling(clearBar = false)
        super.onFinishInputView(finishingInput)
        voice.cancel()
        closeEditor()
        panel?.close()
        composer.abandon()
    }

    override fun onUpdateSelection(
        oldSelStart: Int, oldSelEnd: Int,
        newSelStart: Int, newSelEnd: Int,
        candidatesStart: Int, candidatesEnd: Int,
    ) {
        super.onUpdateSelection(
            oldSelStart, oldSelEnd, newSelStart, newSelEnd, candidatesStart, candidatesEnd,
        )
        if (editor == null) composer.selectionUpdated(oldSelStart, oldSelEnd, newSelStart, newSelEnd, candidatesEnd)
    }

    override val connection: InputConnection? get() = editor?.connection ?: currentInputConnection

    override var shift: ShiftState
        get() = panel?.keyboard?.shift ?: ShiftState.OFF
        set(value) {
            panel?.keyboard?.shift = value
        }

    override fun sendKey(keyCode: Int) = editor?.onKey(keyCode) ?: sendDownUpKeyEvents(keyCode)

    override fun performEditorAction(): Boolean = editor == null && sendDefaultEditorAction(true)

    override fun showComposition(preedit: String, candidates: List<Candidate>) {
        shownPreedit = preedit
        shownCandidates = candidates
        panel?.bar?.show(preedit, candidates)
        if (panel?.openPanel == PanelKind.CANDIDATES) {
            if (candidates.isEmpty()) closePanel() else panel?.showCandidates(preedit, candidates)
        }
    }

    override fun onExpand() {
        openPanel(PanelKind.CANDIDATES)
        panel?.showCandidates(shownPreedit, shownCandidates)
    }

    override fun selectCandidate(index: Int) = composer.select(index)
    override fun clearComposition() = composer.onKey(Key.Clear)

    override fun showKeyboard() {
        val panel = panel ?: return
        ServiceFloatingEditors.bindKeyboard(panel, composer, editor, enterLabel)
        showSideItems(emptyList())
    }

    override fun showSideItems(pinyinChoices: List<String>) {
        panel?.keyboard?.setSideItems(ServiceFloatingEditors.sideItemsFor(composer, pinyinChoices))
    }

    override fun onKey(key: Key) = composer.onKey(key)

    override fun onDeleteGesture(clear: Boolean) {
        if (clear) composer.clearAll() else if (!composer.undoDelete()) panel?.keyboard?.let { Haptics.tap(it.context) }
    }

    override fun onKeyChoice(text: String) = composer.onKeyChoice(text)
    override fun onLanguageChoice(index: Int) = composer.chooseLanguage(Language.entries[index])

    override fun onLanguageChanged() {
        writeSetting { ServiceFloatingEditors.saveLanguages(this, composer) }
        showKeyboard()
    }

    override fun onCursorMove(steps: Int) = composer.moveCursor(steps)
    override fun onSideItem(item: String) = composer.onSideItem(item)
    override fun onSelect(index: Int) = composer.select(index)
    override fun onMoveCaret(index: Int) = composer.moveCaret(index)
    override fun onSelectTranslation(index: Int, sense: Int) = composer.selectTranslation(index, sense)
    override fun onForget(index: Int) = composer.forget(index)
    override fun showNotice(text: String) = toast(text)
    override fun openSymbolPanel() = openPanel(PanelKind.SYMBOLS)

    override fun onToolbar(tool: ToolbarTool) = when (tool) {
        ToolbarTool.EMOJI -> openPanel(PanelKind.EMOJI)
        ToolbarTool.KEYBOARDS -> openPanel(PanelKind.KEYBOARDS)
        ToolbarTool.VOICE -> voiceInput()
        ToolbarTool.SYMBOLS -> openPanel(PanelKind.SYMBOLS)
        ToolbarTool.CLIPBOARD -> clipboard()
        ToolbarTool.PRIVATE_SEND -> PrivateSend.manual(this)
        ToolbarTool.PRIVATE_INPUT -> clipboardBridge.privateInput()
        ToolbarTool.TRANSLATE -> toggleTranslate()
        ToolbarTool.RESIZE -> startResize()
        ToolbarTool.PHRASES -> openPanel(PanelKind.PHRASES)
        ToolbarTool.SWITCH_INPUT_METHOD -> switchInputMethod()
        ToolbarTool.SETTINGS -> openSettings()
    }

    override fun openFunctions() = openPanel(PanelKind.FUNCTIONS)

    override fun openPanel(kind: PanelKind) {
        panel?.open(kind)
    }

    override fun closePanel() {
        if (voice.active) voice.cancel() else panel?.close()
    }

    override fun commitText(text: String) = composer.commitPanelText(text)
    override fun deleteBackward() = composer.onKey(Key.Backspace)

    override fun startResize() {
        closePanel()
        panel?.bar?.startResize()
    }

    override fun switchInputMethod() = ServiceFloatingEditors.showInputMethodPicker(this)

    override fun chooseLayout(layout: Settings.Layout) {
        closePanel()
        composer.chooseLanguage(Language.CHINESE)
        Settings.preferences(this).edit().putString(Settings.KEY_LAYOUT, layout.name).apply()
    }

    override fun chooseEnglish() {
        closePanel()
        composer.chooseLanguage(Language.ENGLISH)
    }

    override fun chooseJapanese() {
        closePanel()
        composer.chooseLanguage(Language.JAPANESE)
    }

    override val english: Boolean get() = !composer.chinese && !composer.japanese
    override val japanese: Boolean get() = composer.japanese

    override fun setToggle(key: String, on: Boolean) {
        reopenPanel = panel?.openPanel
        Settings.preferences(this).edit().putBoolean(key, on).apply()
    }

    override fun setChoice(key: String, value: String) {
        reopenPanel = panel?.openPanel
        Settings.preferences(this).edit().putString(key, value).apply()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (keyCode == KeyEvent.KEYCODE_BACK && event.repeatCount == 0 && panel?.openPanel != null) {
            closePanel()
            backConsumed = true
            return true
        }
        return super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (keyCode == KeyEvent.KEYCODE_BACK && backConsumed) {
            backConsumed = false
            return true
        }
        return super.onKeyUp(keyCode, event)
    }

    override fun openSettings() = ServiceFloatingEditors.openSettingsPage(this)
    private fun onHideKeyboard() = requestHideSelf(0)

    private fun onBottomAction(action: BottomAction) = when (action) {
        BottomAction.SWITCH_INPUT_METHOD -> switchInputMethod()
        BottomAction.VOICE -> voiceInput()
        BottomAction.CLIPBOARD -> clipboard()
        BottomAction.HIDE_KEYBOARD -> onHideKeyboard()
        BottomAction.NONE -> Unit
    }

    private fun clipboard() = openPanel(PanelKind.CLIPBOARD)
    override val clipboardLimit: Int get() = Settings.load(this).clipboardLimit

    override fun openPieces(text: String) {
        panel?.open(PanelKind.PIECES, text)
    }

    override fun textPieces(text: String): List<String> = engine.textPieces(text)
    override fun phrasesChanged() = ensureExternalSync().phrasesChanged(engine)
    override fun toast(message: String) = Toast.makeText(this, message, Toast.LENGTH_SHORT).show()

    override fun voiceNeedsSetup() =
        needsSetup(getString(R.string.voice_needs_setup), VoiceSettingsActivity::class.java)

    private fun needsSetup(message: String, page: Class<*>) =
        ServiceFloatingEditors.showSetupNotice(this, panel?.bar, message, page, ::closePanel, ::toast)

    override fun composeText(text: String) {
        currentInputConnection?.setComposingText(text, 1)
    }

    override fun finishComposeText() {
        currentInputConnection?.finishComposingText()
    }

    override fun copyToClipboard(text: String) {
        ServiceFloatingEditors.copyPlainText(this, text)
        toast("已复制")
    }

    override fun commitImage(path: String) {
        if (!ServiceFloatingEditors.commitImage(this, currentInputEditorInfo, currentInputConnection, path)) {
            toast("这里不能直接发图片，已放进剪贴板，长按输入框粘贴")
        }
    }

    override fun editPhrase(phrase: PhraseItem?, group: String) {
        closeEditor()
        closePanel()
        composer.abandon()
        val editor = ServiceFloatingEditors.createPhraseEditor(
            this, phrase, group,
            onSaved = {
                phrasesChanged()
                closeEditor()
                openPanel(PanelKind.PHRASES)
            },
            onCancel = {
                closeEditor()
                openPanel(PanelKind.PHRASES)
            },
            onFocusCode = { code ->
                composer.abandon()
                composer.directInput = code || currentInputEditorInfo?.wantsDirectInput() == true
                showKeyboard()
            },
        )
        engine.setMetered(false)
        this.editor = editor
        panel?.showEditor(editor)
    }

    private fun toggleTranslate() {
        if (composer.privateInput) return
        if (editor is TranslateBar) {
            closeEditor()
            return
        }
        closeEditor()
        if (!syncCloud(translate = true)) {
            needsSetup(getString(R.string.translate_needs_setup), CloudSettingsActivity::class.java)
            return
        }
        closePanel()
        composer.abandon()
        val bar = ServiceFloatingEditors.createTranslateBar(
            this, quickTranslate,
            onPaste = composer::commitPanelText,
            onConfirm = ::closeEditor,
            onCancel = ::closeEditor,
        )
        engine.setMetered(false)
        editor = bar
        panel?.showEditor(bar)
        showKeyboard()
    }

    private fun closeEditor() {
        if (editor == null) return
        if (editor is TranslateBar) {
            if (composer.privateInput) quickTranslate.abandon() else quickTranslate.finish()
        }
        composer.abandon()
        engine.setMetered(true)
        editor = null
        syncCloud()
        composer.directInput = currentInputEditorInfo?.wantsDirectInput() == true
        panel?.showEditor(null)
        showKeyboard()
    }

    override val voiceBlocked: Boolean get() = composer.privateInput

    private fun voiceInput() {
        clipboardBridge.mainHandler.removeCallbacks(hideReleaseRunnable)
        voice.start(holding = false)
    }

    override fun onVoiceHold(): Boolean {
        clipboardBridge.mainHandler.removeCallbacks(hideReleaseRunnable)
        return voice.start(holding = true)
    }
    override fun onVoiceDrag(screenX: Float, screenY: Float) = voice.drag(screenX, screenY)
    override fun onVoiceRelease(cancel: Boolean) = voice.release(cancel)
    override fun onSwipe(input: String) = composer.onSwipe(input)

    override fun openVoicePanel(actions: VoicePanel.Actions): VoicePanel? =
        panel?.openVoice((editor?.enterLabel ?: enterLabel) ?: getString(R.string.voice_done), actions)

    override fun hideKeyboard() = onHideKeyboard()

    override fun closeVoicePanel() {
        panel?.close()
    }

    override fun prepareVoice() = composer.prepareVoice()
    override fun composeVoice(text: String) = composeVoiceText(connection, text)
    override fun commitVoice(text: String) = composer.commitVoice(text)
    override fun calibrateVoice(text: String): String = composer.calibrateVoice(text)

    override fun performVoiceAction() {
        if (editor == null && enterLabel != null) performEditorAction()
    }

    override fun onResizeDrag(deltaPx: Float, done: Boolean) {
        val keyboard = panel?.keyboard ?: return
        val from = resizeFrom ?: Settings.load(this).heightPercent.also { resizeFrom = it }
        val percent = (from + deltaPx / keyboard.baseHeight * 100).toInt()
            .coerceIn(Settings.HEIGHT_MIN, Settings.HEIGHT_MAX)
        keyboard.setHeightPercent(percent)
        if (done) {
            resizeFrom = null
            writeSetting { Settings.preferences(this).edit().putInt(Settings.KEY_HEIGHT, percent).apply() }
        }
    }
}
