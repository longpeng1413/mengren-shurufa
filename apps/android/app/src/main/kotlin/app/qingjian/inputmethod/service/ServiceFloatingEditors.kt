package app.qingjian.inputmethod.service

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputContentInfo
import android.view.inputmethod.InputMethodManager
import app.qingjian.inputmethod.candidates.CandidateBarView
import app.qingjian.inputmethod.clipboard.ClipboardImageProvider
import app.qingjian.inputmethod.core.store.ClipboardStore
import app.qingjian.inputmethod.core.store.PhraseItem
import app.qingjian.inputmethod.core.store.PhraseRules
import app.qingjian.inputmethod.core.store.Shuangpin
import app.qingjian.inputmethod.keyboard.KeyboardView
import app.qingjian.inputmethod.keyboard.layout.KeyboardLayout
import app.qingjian.inputmethod.panel.clipboard.ClipboardPanel
import app.qingjian.inputmethod.panel.editor.FloatingEditor
import app.qingjian.inputmethod.panel.editor.PhraseEditor
import app.qingjian.inputmethod.service.input.Composer
import app.qingjian.inputmethod.service.input.Language
import app.qingjian.inputmethod.settings.GameKeyboard
import app.qingjian.inputmethod.settings.Settings
import app.qingjian.inputmethod.settings.home.MainActivity
import app.qingjian.inputmethod.theme.Palette
import app.qingjian.inputmethod.translate.QuickTranslate
import app.qingjian.inputmethod.translate.TranslateBar

/**
 * 输入法服务的剪贴板提交与悬浮编辑条（自定义短语、快捷翻译）构建辅助。
 */
internal object ServiceFloatingEditors {
    fun copyPlainText(context: Context, text: String) {
        context.getSystemService(ClipboardManager::class.java)
            ?.setPrimaryClip(ClipData.newPlainText("青简", text))
    }

    fun commitImage(
        context: Context,
        editorInfo: EditorInfo?,
        connection: InputConnection?,
        path: String,
    ): Boolean {
        val uri = ClipboardImageProvider.uriOf(path)
        val mime = ClipboardImageProvider.mimeOf(path)
        val accepts = editorInfo?.contentMimeTypes.orEmpty().any { ClipDescription.compareMimeTypes(mime, it) }
        if (accepts && connection != null) {
            val info = InputContentInfo(uri, ClipDescription("图片", arrayOf(mime)), null)
            if (connection.commitContent(info, InputConnection.INPUT_CONTENT_GRANT_READ_URI_PERMISSION, null)) {
                return true
            }
        }
        context.getSystemService(ClipboardManager::class.java)
            ?.setPrimaryClip(ClipData.newUri(context.contentResolver, "图片", uri))
        return false
    }

    fun createPhraseEditor(
        context: Context,
        phrase: PhraseItem?,
        group: String,
        onSaved: () -> Unit,
        onCancel: () -> Unit,
        onFocusCode: (Boolean) -> Unit,
    ): PhraseEditor {
        val groups = ClipboardStore.phrases(context).groups.let { if (group in it) it else it + group }
        return PhraseEditor(
            context, Palette.of(context), groups, phrase, group,
            onDone = { text, chosenGroup, code ->
                if (phrase == null) {
                    ClipboardStore.addPhrase(context, text, chosenGroup, code)
                } else {
                    ClipboardStore.updatePhrase(context, phrase.index, text, chosenGroup, code)
                }
                if (text.isNotBlank()) {
                    ClipboardPanel.lastGroup = chosenGroup.trim().ifEmpty { PhraseRules.defaultGroup }
                }
                onSaved()
            },
            onCancel = onCancel,
            onFocusCode = onFocusCode,
        )
    }

    fun createTranslateBar(
        context: Context,
        quickTranslate: QuickTranslate,
        onPaste: (String) -> Unit,
        onConfirm: () -> Unit,
        onCancel: () -> Unit,
    ): TranslateBar = TranslateBar(
        context, Palette.of(context), partner = "英",
        onSource = quickTranslate::onSource,
        onPaste = onPaste,
        onConfirm = onConfirm,
        onCancel = {
            quickTranslate.discard()
            onCancel()
        },
    ).also { quickTranslate.bar = it }

    fun nextGameTransparency(context: Context): Int {
        val steps = listOf(0, 20, 40, 60)
        val next = steps.firstOrNull { it > GameKeyboard.load(context).transparency } ?: steps.first()
        Settings.preferences(context).edit().putInt(GameKeyboard.KEY_TRANSPARENCY, next).apply()
        return next
    }

    fun applyGameKeyboardApp(context: Context, packageName: String, on: Boolean) {
        GameKeyboard.setApp(context, packageName, on)
        if (on) Settings.preferences(context).edit().putBoolean(GameKeyboard.KEY_ENABLED, true).apply()
    }

    fun showInputMethodPicker(context: Context) {
        context.getSystemService(InputMethodManager::class.java)?.showInputMethodPicker()
    }

    fun openSettingsPage(context: Context) {
        context.startActivity(
            Intent(context, MainActivity::class.java)
                .putExtra(MainActivity.EXTRA_TAB, MainActivity.TAB_SETTINGS)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        )
    }

    fun showSetupNotice(
        context: Context,
        bar: CandidateBarView?,
        message: String,
        page: Class<*>,
        closePanel: () -> Unit,
        fallbackToast: (String) -> Unit,
    ) {
        if (bar == null) {
            fallbackToast(message)
            return
        }
        closePanel()
        bar.showNotice(message) {
            context.startActivity(Intent(context, page).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        }
    }

    fun bindKeyboard(
        panel: InputPanel,
        composer: Composer,
        editor: FloatingEditor?,
        enterLabel: String?,
    ) {
        val keyboard: KeyboardView = panel.keyboard
        val settings = panel.settings
        keyboard.chinese = composer.chinese
        keyboard.languageLabel = composer.language.key
        keyboard.languageHint = composer.partner.key
        keyboard.languageChoices = Language.entries.map { it.title }
        keyboard.languageChoice = composer.language.ordinal
        keyboard.enterLabel = editor?.enterLabel ?: enterLabel
        val fullWidth = composer.options.fullWidthPunctuation
        keyboard.swipeLayout = composer.page == Composer.Page.LETTERS && (
            editor?.lettersOnly == true || (
                !composer.nineKey && !composer.zhuyin && !composer.shuangpin && !composer.wubi && !composer.japanese
                )
            )
        when {
            composer.page == Composer.Page.NUMBERS -> keyboard.setRows(KeyboardLayout.numbers(), side = true)
            composer.page == Composer.Page.SYMBOLS -> keyboard.setRows(KeyboardLayout.symbols(composer.chinese, fullWidth))
            editor?.lettersOnly == true -> keyboard.setRows(KeyboardLayout.qwerty(chinese = false))
            composer.nineKey -> keyboard.setRows(KeyboardLayout.nineKey(fullWidth), side = true)
            composer.zhuyin -> keyboard.setRows(KeyboardLayout.zhuyin(fullWidth))
            composer.shuangpin -> keyboard.setRows(
                KeyboardLayout.shuangpin(
                    Shuangpin.keycaps(composer.shuangpinScheme),
                    composer.shuangpinScheme,
                    fullWidth,
                    hints = settings.shuangpinHints,
                ),
            )
            else -> keyboard.setRows(KeyboardLayout.qwerty(composer.chinese, composer.japanese, fullWidth))
        }
    }

    fun sideItemsFor(composer: Composer, pinyinChoices: List<String>): List<String> =
        if (composer.page == Composer.Page.NUMBERS) {
            KeyboardLayout.NUMBER_SIDE
        } else {
            pinyinChoices.ifEmpty { KeyboardLayout.sidePunctuation(composer.options.fullWidthPunctuation) }
        }

    fun saveLanguages(context: Context, composer: Composer) {
        Settings.preferences(context).edit()
            .putString(Settings.KEY_LANGUAGE, composer.language.name)
            .putString(Settings.KEY_PARTNER, composer.partner.name)
            .apply()
    }
}
