package app.qingjian.inputmethod.settings.page

import android.app.AlertDialog
import android.content.Intent
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.widget.EditText
import android.widget.FrameLayout
import app.qingjian.inputmethod.R
import app.qingjian.inputmethod.clipboard.sync.ClipboardSync
import app.qingjian.inputmethod.core.Engine
import app.qingjian.inputmethod.core.Native
import app.qingjian.inputmethod.update.Updates
import app.qingjian.inputmethod.voice.VoiceConfig
import app.qingjian.inputmethod.voice.VoiceModel
import kotlin.concurrent.thread
import org.json.JSONArray
import org.json.JSONObject

/**
 * 语音识别二级页：识别服务（豆包 / 本机离线）。豆包是计费方式、API Key（Keystore 加密存）、测试连接与清除密钥；
 * 本机离线是模型状态、下载 / 取消、测试识别与删除模型。与键盘设置里的「云端大模型」分开存。
 */
class VoiceSettingsActivity : PageActivity() {
    override val title = R.string.page_voice

    /** 上一次「测试连接 / 测试识别」的结果；测试中是「测试中…」。 */
    private var testResult: String? = null

    private val main = Handler(Looper.getMainLooper())
    private var offlineStatusView: android.widget.TextView? = null
    private var lastDownloading = false

    private val refresh = object : Runnable {
        override fun run() {
            if (isFinishing || isDestroyed) return
            val config = VoiceConfig.load(this@VoiceSettingsActivity)
            if (config.provider != VoiceConfig.PROVIDER_OFFLINE) return
            val status = VoiceModel.status(this@VoiceSettingsActivity, config.offlineModel)
            val statusView = offlineStatusView
            if (status.downloading && lastDownloading && statusView != null) {
                val nextText = listOfNotNull(VoiceModel.lastError, formatOfflineState(status)).joinToString("\n")
                if (statusView.text.toString() != nextText) statusView.text = nextText
            } else if (status.downloading != lastDownloading || statusView == null) {
                rebuild()
            }
            if (status.downloading) {
                main.postDelayed(this, 500)
            }
        }
    }

    override fun onResume() {
        super.onResume()
        main.removeCallbacks(refresh)
        main.post(refresh)
    }

    override fun onPause() {
        super.onPause()
        main.removeCallbacks(refresh)
    }

    override fun content(): List<View> {
        offlineStatusView = null
        val config = VoiceConfig.load(this)
        val providers = listOf(
            VoiceConfig.PROVIDER_NONE to getString(R.string.voice_provider_none),
            VoiceConfig.PROVIDER_OFFLINE to getString(R.string.voice_provider_offline),
            VoiceConfig.PROVIDER_COMPUTER to getString(R.string.voice_provider_computer),
            VoiceConfig.PROVIDER_VOLCENGINE to getString(R.string.voice_provider_volcengine),
            VoiceConfig.PROVIDER_GOOGLE to getString(R.string.voice_provider_google),
        )
        val provider = providers.indexOfFirst { it.first == config.provider }.coerceAtLeast(0)
        val rows = mutableListOf<View>(
            ui.picker(R.string.voice_provider, providers[provider].second, providers.map { it.second }, provider) {
                val previous = config.provider
                val next = providers[it].first
                VoiceConfig.set(this, VoiceConfig.KEY_PROVIDER, next)
                Engine.setVoiceAll(this)
                if (previous == VoiceConfig.PROVIDER_OFFLINE && next != VoiceConfig.PROVIDER_OFFLINE) {
                    Engine.trimVoiceMemory(urgent = true, minIdleMs = 0L)
                }
                testResult = null
                rebuild()
            },
        )
        val note = when (config.provider) {
            VoiceConfig.PROVIDER_COMPUTER -> {
                rows += computerRows(config)
                R.string.voice_computer_note
            }
            VoiceConfig.PROVIDER_VOLCENGINE -> {
                rows += volcengineRows(config)
                R.string.voice_note
            }
            VoiceConfig.PROVIDER_GOOGLE -> {
                rows += googleRows(config)
                R.string.voice_google_note
            }
            VoiceConfig.PROVIDER_OFFLINE -> {
                rows += offlineRows(config)
                R.string.voice_offline_note
            }
            else -> R.string.voice_none_note
        }
        return listOf(
            ui.group(null, rows, getString(note)),
            calibrationGroup(config),
        )
    }

    private fun calibrationGroup(config: VoiceConfig): View {
        val userDir = Engine.userDir(this).path
        val summary = runCatching {
            Native.voiceLexiconSummary(userDir)?.let(::JSONObject)
        }.getOrNull()
        val hotwords = summary?.optInt("hotwords", 0) ?: 0
        val replacements = summary?.optInt("replacements", 0) ?: 0
        val learnedArray = summary?.optJSONArray("learned") ?: JSONArray()
        var activeCount = 0
        for (i in 0 until learnedArray.length()) {
            if (learnedArray.getJSONObject(i).optBoolean("active", false)) activeCount++
        }

        val rows = listOf(
            ui.toggle(
                R.string.voice_calib_enabled,
                R.string.voice_calib_enabled_note,
                config.calibrationEnabled,
            ) { on ->
                VoiceConfig.setBool(this, VoiceConfig.KEY_CALIBRATION_ENABLED, on)
                Engine.setVoiceAll(this)
                rebuild()
            },
            ui.toggle(
                R.string.voice_calib_user_words,
                R.string.voice_calib_user_words_note,
                config.useUserWords,
            ) { on ->
                VoiceConfig.setBool(this, VoiceConfig.KEY_USE_USER_WORDS, on)
                Engine.setVoiceAll(this)
                rebuild()
            },
            ui.toggle(
                R.string.voice_calib_auto_learn,
                R.string.voice_calib_auto_learn_note,
                config.autoLearn,
            ) { on ->
                VoiceConfig.setBool(this, VoiceConfig.KEY_AUTO_LEARN, on)
                Engine.setVoiceAll(this)
                rebuild()
            },
            ui.toggle(
                R.string.voice_calib_smooth_colloquial,
                R.string.voice_calib_smooth_colloquial_note,
                config.smoothColloquial,
            ) { on ->
                VoiceConfig.setBool(this, VoiceConfig.KEY_SMOOTH_COLLOQUIAL, on)
                Engine.setVoiceAll(this)
                rebuild()
            },
            ui.action(
                R.string.voice_lexicon_edit,
                getString(R.string.voice_lexicon_summary, hotwords, replacements),
            ) {
                openLexiconEditor(userDir)
            },
            ui.action(
                R.string.voice_learned_manage,
                getString(R.string.voice_learned_summary, learnedArray.length(), activeCount),
            ) {
                openLearnedDialog(userDir, learnedArray)
            },
        )
        return ui.group(
            getString(R.string.voice_calib_section),
            rows,
            getString(R.string.voice_calib_note),
        )
    }

    private fun openLexiconEditor(userDir: String) {
        val initial = Native.voiceLexiconRead(userDir).orEmpty()
        val pad = (16 * resources.displayMetrics.density).toInt()
        val input = EditText(this).apply {
            setText(initial)
            setSelection(text.length)
            setHint(R.string.voice_lexicon_hint)
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            isSingleLine = false
            minLines = 8
            maxLines = 14
            gravity = Gravity.TOP or Gravity.START
            setPadding(pad, pad, pad, pad)
        }
        AlertDialog.Builder(this)
            .setTitle(R.string.voice_lexicon_edit)
            .setView(input)
            .setPositiveButton(android.R.string.ok) { _, _ ->
                if (Native.voiceLexiconSave(userDir, input.text.toString())) {
                    Engine.reloadPhrasesAll(this)
                    Engine.reloadVoiceLexiconAll()
                    ClipboardSync.phrasesChanged()
                    toast(getString(R.string.voice_saved))
                    rebuild()
                }
            }
            .setNegativeButton(android.R.string.cancel, null)
            .show()
    }

    private fun openLearnedDialog(userDir: String, learnedArray: JSONArray) {
        if (learnedArray.length() == 0) {
            AlertDialog.Builder(this)
                .setTitle(R.string.voice_learned_manage)
                .setMessage(R.string.voice_learned_empty)
                .setPositiveButton(android.R.string.ok, null)
                .show()
            return
        }
        val items = Array(learnedArray.length()) { i ->
            val obj = learnedArray.getJSONObject(i)
            val wrong = obj.getString("wrong")
            val right = obj.getString("right")
            val count = obj.getInt("count")
            val active = obj.optBoolean("active", false)
            val state = if (active) "已生效" else "学习中 $count/2"
            "$wrong → $right（$state）"
        }
        AlertDialog.Builder(this)
            .setTitle(R.string.voice_learned_manage)
            .setItems(items) { _, index ->
                val obj = learnedArray.getJSONObject(index)
                val wrong = obj.getString("wrong")
                val right = obj.getString("right")
                AlertDialog.Builder(this)
                    .setTitle("$wrong → $right")
                    .setItems(
                        arrayOf(
                            getString(R.string.voice_learned_promote),
                            getString(R.string.voice_learned_delete),
                        ),
                    ) { _, action ->
                        val ok = if (action == 0) {
                            Native.voiceLearnedPromote(userDir, wrong, right)
                        } else {
                            Native.voiceLearnedDelete(userDir, wrong, right)
                        }
                        if (ok) {
                            Engine.reloadPhrasesAll(this)
                            Engine.reloadVoiceLexiconAll()
                            ClipboardSync.phrasesChanged()
                            rebuild()
                        }
                    }
                    .show()
            }
            .setNeutralButton(R.string.voice_learned_clear) { _, _ ->
                if (Native.voiceLearnedClear(userDir)) {
                    Engine.reloadVoiceLexiconAll()
                    rebuild()
                }
            }
            .setNegativeButton(android.R.string.cancel, null)
            .show()
    }

    private fun computerRows(config: VoiceConfig): List<View> {
        val syncState = getString(
            if (ClipboardSync.enabled(this)) R.string.voice_computer_sync_on else R.string.voice_computer_sync_off,
        )
        return listOf(
            ui.link(R.string.voice_computer_sync_status, syncState) {
                startActivity(Intent(this, ClipboardSyncActivity::class.java))
            },
            ui.action(R.string.cloud_test, testResult) { test(config) },
        )
    }

    private fun googleRows(config: VoiceConfig): List<View> {
        val presets = listOf(
            VoiceConfig.DEFAULT_GEMINI_MODEL to getString(R.string.voice_gemini_model_transcribe),
            GEMINI_MODEL_HYDROGEN to GEMINI_MODEL_HYDROGEN,
            GEMINI_MODEL_FLASH to GEMINI_MODEL_FLASH,
        )
        val presetIndex = presets.indexOfFirst { it.first == config.geminiModel }
        val modelLabels = presets.map { it.second } + getString(R.string.voice_gemini_model_custom)
        val selectedModel = if (presetIndex >= 0) presetIndex else presets.size
        val modelValue = if (presetIndex >= 0) presets[presetIndex].second else config.geminiModel

        val modes = listOf(
            VoiceConfig.MODE_VERBATIM to getString(R.string.voice_gemini_mode_verbatim),
            VoiceConfig.MODE_SMART to getString(R.string.voice_gemini_mode_smart),
        )
        val selectedMode = modes.indexOfFirst { it.first == config.geminiMode }.coerceAtLeast(0)

        val rows = mutableListOf<View>(
            ui.picker(R.string.voice_gemini_model, modelValue, modelLabels, selectedModel) { which ->
                if (which < presets.size) {
                    VoiceConfig.set(this, VoiceConfig.KEY_GEMINI_MODEL, presets[which].first)
                    Engine.setVoiceAll(this)
                    testResult = null
                    rebuild()
                } else {
                    openCustomGeminiModelDialog(config.geminiModel)
                }
            },
            ui.picker(R.string.voice_gemini_mode, modes[selectedMode].second, modes.map { it.second }, selectedMode) { which ->
                VoiceConfig.set(this, VoiceConfig.KEY_GEMINI_MODE, modes[which].first)
                Engine.setVoiceAll(this)
                testResult = null
                rebuild()
            },
            ui.input(
                R.string.voice_gemini_base_url,
                config.geminiBaseUrl.ifEmpty { getString(R.string.voice_gemini_base_url_default) },
                config.geminiBaseUrl,
                secret = false,
            ) {
                VoiceConfig.set(this, VoiceConfig.KEY_GEMINI_BASE_URL, it)
                Engine.setVoiceAll(this)
                testResult = null
                rebuild()
            },
            ui.input(R.string.voice_key, config.geminiKeyHint ?: getString(R.string.cloud_key_empty), "", secret = true) {
                if (it.isNotEmpty()) {
                    VoiceConfig.saveGeminiKey(this, it)
                    Engine.setVoiceAll(this)
                }
                testResult = null
                rebuild()
            },
            ui.action(R.string.cloud_test, testResult) { test(config) },
        )
        if (config.geminiKeyHint != null) {
            rows += ui.action(R.string.cloud_clear_key, null, ui.colors.danger) {
                VoiceConfig.clearGeminiKey(this)
                Engine.setVoiceAll(this)
                testResult = null
                rebuild()
            }
        }
        return rows
    }

    private fun openCustomGeminiModelDialog(current: String) {
        val pad = (20 * resources.displayMetrics.density).toInt()
        val field = EditText(this).apply {
            setSingleLine()
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            setHint(R.string.voice_gemini_model_custom_hint)
            setText(current)
            setSelection(text.length)
        }
        val box = FrameLayout(this).apply {
            setPadding(pad, pad / 2, pad, 0)
            addView(field)
        }
        AlertDialog.Builder(this)
            .setTitle(R.string.voice_gemini_model)
            .setView(box)
            .setPositiveButton(android.R.string.ok) { _, _ ->
                val value = field.text.toString().trim()
                if (value.isNotEmpty()) {
                    VoiceConfig.set(this, VoiceConfig.KEY_GEMINI_MODEL, value)
                    Engine.setVoiceAll(this)
                    testResult = null
                    rebuild()
                }
            }
            .setNegativeButton(android.R.string.cancel, null)
            .show()
    }

    private fun volcengineRows(config: VoiceConfig): List<View> {
        val resources = listOf(
            VoiceConfig.RESOURCE_HOURLY to getString(R.string.voice_model_stream2),
            VoiceConfig.RESOURCE_FILE2 to getString(R.string.voice_model_file2),
        )
        val resource = resources.indexOfFirst { it.first == config.resourceId }.coerceAtLeast(0)
        val rows = mutableListOf<View>(
            ui.picker(R.string.voice_resource, resources[resource].second, resources.map { it.second }, resource) {
                VoiceConfig.set(this, VoiceConfig.KEY_RESOURCE, resources[it].first)
                Engine.setVoiceAll(this)
                testResult = null
                rebuild()
            },
            ui.input(R.string.voice_key, config.keyHint ?: getString(R.string.cloud_key_empty), "", secret = true) {
                if (it.isNotEmpty()) {
                    VoiceConfig.saveKey(this, it)
                    Engine.setVoiceAll(this)
                }
                testResult = null
                rebuild()
            },
            ui.action(R.string.cloud_test, testResult) { test(config) },
        )
        if (config.keyHint != null) {
            rows += ui.action(R.string.cloud_clear_key, null, ui.colors.danger) {
                VoiceConfig.clearKey(this)
                Engine.setVoiceAll(this)
                testResult = null
                rebuild()
            }
        }
        return rows
    }

    private fun formatOfflineState(status: VoiceModel.Status): String = when {
        status.downloading -> {
            val base = getString(
                R.string.voice_offline_downloading,
                percent(status.received, status.total), megabytes(status.received), megabytes(status.total),
            )
            if (status.speedBps > 0) "$base · ${formatSpeed(status.speedBps)}" else base
        }
        status.installed -> getString(R.string.voice_offline_installed, megabytes(status.bytes))
        status.bytes > 0 -> getString(R.string.voice_offline_partial, megabytes(status.bytes), megabytes(status.total))
        else -> getString(R.string.voice_offline_missing, megabytes(status.total))
    }

    private fun offlineRows(config: VoiceConfig): List<View> {
        val kinds = listOf(
            VoiceConfig.MODEL_QWEN3 to getString(R.string.voice_offline_kind_qwen3),
            VoiceConfig.MODEL_SENSEVOICE to getString(R.string.voice_offline_kind_sensevoice),
        )
        val kindIndex = kinds.indexOfFirst { it.first == config.offlineModel }.coerceAtLeast(0)
        val kindId = kinds[kindIndex].first
        val status = VoiceModel.status(this, kindId)
        lastDownloading = status.downloading
        val note = listOfNotNull(VoiceModel.lastError, formatOfflineState(status)).joinToString("\n")
        val statusRow = ui.row(getString(R.string.voice_offline_model), note)
        offlineStatusView = statusRow.getChildAt(1) as? android.widget.TextView
        val rows = mutableListOf<View>(
            ui.picker(R.string.voice_offline_kind, kinds[kindIndex].second, kinds.map { it.second }, kindIndex) {
                VoiceConfig.set(this, VoiceConfig.KEY_OFFLINE_MODEL, kinds[it].first)
                Engine.setVoiceAll(this)
                testResult = null
                rebuild()
            },
            statusRow,
        )
        when {
            status.downloading -> rows += ui.action(R.string.voice_offline_cancel, null, ui.colors.danger) {
                VoiceModel.cancel()
                rebuild()
            }
            !status.installed -> rows += ui.action(R.string.voice_offline_download, null) {
                VoiceModel.download(this, kindId) { err ->
                    runOnUiThread {
                        if (err == null) Engine.setVoiceAll(this)
                        if (!isDestroyed) rebuild()
                    }
                }
                main.removeCallbacks(refresh)
                main.postDelayed(refresh, 300)
            }
            else -> rows += ui.action(R.string.voice_offline_test, testResult) { test(config) }
        }
        if (!status.downloading && status.bytes > 0) {
            rows += ui.action(R.string.voice_offline_delete, null, ui.colors.danger) {
                VoiceModel.delete(this, kindId)?.let { toast(it) }
                Engine.setVoiceAll(this)
                testResult = null
                rebuild()
            }
        }
        return rows
    }

    private fun toast(message: String) = android.widget.Toast.makeText(this, message, android.widget.Toast.LENGTH_SHORT).show()

    /** 测试要等网络或加载模型，放后台线程；回来再重画这一页。 */
    private fun test(config: VoiceConfig) {
        if (testResult == getString(R.string.cloud_testing)) return
        if (!config.ready) {
            testResult = getString(R.string.voice_unavailable)
            rebuild()
            return
        }
        testResult = getString(R.string.cloud_testing)
        rebuild()
        val settings = config.toJson(Updates.proxy(this))
        thread(name = "qingjian-voice-test") {
            val outcome = runCatching { JSONObject(Native.voiceTest(settings) ?: "{}") }.getOrNull()
            val message = outcome?.optString("message")?.takeIf { it.isNotEmpty() } ?: "测试失败"
            runOnUiThread {
                if (isDestroyed) return@runOnUiThread
                testResult = message
                rebuild()
            }
        }
    }

    private fun megabytes(bytes: Long) = "${(bytes + 524_288) / 1_048_576} MB"

    private fun formatSpeed(bps: Long) = if (bps >= 1_048_576) {
        String.format("%.1f MB/s", bps / 1_048_576.0)
    } else {
        "${(bps / 1024).coerceAtLeast(1)} KB/s"
    }

    private fun percent(done: Long, total: Long) = if (total <= 0) 0 else (done * 100 / total).toInt()

    companion object {
        private const val GEMINI_MODEL_HYDROGEN = "gemini-4-hydrogen"
        private const val GEMINI_MODEL_FLASH = "gemini-3.8-flash"
    }
}
