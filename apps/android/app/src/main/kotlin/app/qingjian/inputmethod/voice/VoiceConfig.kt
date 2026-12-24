package app.qingjian.inputmethod.voice

import android.content.Context
import app.qingjian.inputmethod.cloud.SecretStore
import java.io.File

class VoiceConfig(
    val provider: String,
    val resourceId: String,
    private val apiKey: String?,
    private val modelRoot: String,
    private val libraryDir: String,
    val calibrationEnabled: Boolean = true,
    val useUserWords: Boolean = true,
    val autoLearn: Boolean = true,
    val smoothColloquial: Boolean = false,
    val offlineModel: String = MODEL_SENSEVOICE,
    private val geminiApiKey: String? = null,
    val geminiModel: String = DEFAULT_GEMINI_MODEL,
    val geminiBaseUrl: String = "",
    val geminiMode: String = MODE_VERBATIM,
) {
    val ready: Boolean
        get() = provider == PROVIDER_OFFLINE ||
            provider == PROVIDER_COMPUTER ||
            (provider == PROVIDER_VOLCENGINE && !apiKey.isNullOrBlank()) ||
            (provider == PROVIDER_GOOGLE && !geminiApiKey.isNullOrBlank())

    val keyHint: String?
        get() = apiKey?.takeIf { it.length > 4 }?.let { "····${it.takeLast(4)}" }

    val geminiKeyHint: String?
        get() = geminiApiKey?.takeIf { it.length > 4 }?.let { "····${it.takeLast(4)}" }

    fun toJson(proxy: String = ""): String = buildString {
        append('{')
        appendJsonStringField("provider", provider, first = true)
        appendJsonStringField("api_key", if (provider == PROVIDER_VOLCENGINE) apiKey.orEmpty() else "")
        appendJsonStringField("resource_id", resourceId)
        appendJsonStringField("model_root", modelRoot)
        appendJsonStringField("library_dir", libraryDir)
        appendJsonBoolField("calibration_enabled", calibrationEnabled)
        appendJsonBoolField("use_user_words", useUserWords)
        appendJsonBoolField("auto_learn", autoLearn)
        appendJsonBoolField("smooth_colloquial", smoothColloquial)
        appendJsonStringField("offline_model", offlineModel)
        appendJsonStringField("gemini_api_key", if (provider == PROVIDER_GOOGLE) geminiApiKey.orEmpty() else "")
        appendJsonStringField("gemini_model", geminiModel)
        appendJsonStringField("gemini_base_url", geminiBaseUrl)
        appendJsonStringField("gemini_mode", geminiMode)
        appendJsonStringField("proxy", proxy)
        append('}')
    }

    companion object {
        const val PROVIDER_NONE = "none"
        const val PROVIDER_VOLCENGINE = "volcengine"
        const val PROVIDER_OFFLINE = "offline"
        const val PROVIDER_GOOGLE = "google"
        const val PROVIDER_COMPUTER = "computer"

        const val RESOURCE_HOURLY = "volc.seedasr.sauc.duration"
        const val RESOURCE_CONCURRENT = "volc.seedasr.sauc.concurrent"
        const val RESOURCE_FILE2 = "volc.seedasr.auc"

        const val DEFAULT_GEMINI_MODEL = "gemini-3.5-transcribe"
        const val DEFAULT_GEMINI_BASE_URL = "https://generativelanguage.googleapis.com"
        const val MODE_VERBATIM = "verbatim"
        const val MODE_SMART = "smart"

        const val KEY_PROVIDER = "provider"
        const val KEY_RESOURCE = "resource_id"
        const val KEY_CALIBRATION_ENABLED = "calibration_enabled"
        const val KEY_USE_USER_WORDS = "use_user_words"
        const val KEY_AUTO_LEARN = "auto_learn"
        const val KEY_SMOOTH_COLLOQUIAL = "smooth_colloquial"
        const val KEY_OFFLINE_MODEL = "offline_model"
        const val KEY_GEMINI_MODEL = "gemini_model"
        const val KEY_GEMINI_BASE_URL = "gemini_base_url"
        const val KEY_GEMINI_MODE = "gemini_mode"
        const val MODEL_SENSEVOICE = "sensevoice"
        const val MODEL_QWEN3 = "qwen3-asr-0.6b"
        private const val KEY_CIPHER = "api_key_cipher"
        private const val KEY_GEMINI_CIPHER = "gemini_api_key_cipher"

        fun modelRoot(context: Context) = File(context.filesDir, "voice-model").absolutePath

        fun load(context: Context): VoiceConfig {
            val prefs = prefs(context)
            return VoiceConfig(
                provider = prefs.getString(KEY_PROVIDER, null) ?: PROVIDER_NONE,
                resourceId = prefs.getString(KEY_RESOURCE, null) ?: RESOURCE_HOURLY,
                apiKey = prefs.getString(KEY_CIPHER, null)?.let(SecretStore::open),
                modelRoot = modelRoot(context),
                libraryDir = context.applicationInfo.nativeLibraryDir.orEmpty(),
                calibrationEnabled = prefs.getBoolean(KEY_CALIBRATION_ENABLED, true),
                useUserWords = prefs.getBoolean(KEY_USE_USER_WORDS, true),
                autoLearn = prefs.getBoolean(KEY_AUTO_LEARN, true),
                smoothColloquial = prefs.getBoolean(KEY_SMOOTH_COLLOQUIAL, false),
                offlineModel = when (val saved = prefs.getString(KEY_OFFLINE_MODEL, null)) {
                    "firered-asr2" -> MODEL_QWEN3
                    null -> MODEL_SENSEVOICE
                    else -> saved
                },
                geminiApiKey = prefs.getString(KEY_GEMINI_CIPHER, null)?.let(SecretStore::open),
                geminiModel = prefs.getString(KEY_GEMINI_MODEL, null)
                    ?.trim()
                    ?.takeIf { it.isNotEmpty() }
                    ?: DEFAULT_GEMINI_MODEL,
                geminiBaseUrl = prefs.getString(KEY_GEMINI_BASE_URL, null).orEmpty().trim(),
                geminiMode = prefs.getString(KEY_GEMINI_MODE, null)
                    ?.trim()
                    ?.takeIf { it.isNotEmpty() }
                    ?: MODE_VERBATIM,
            )
        }

        fun set(context: Context, key: String, value: String) {
            prefs(context).edit().putString(key, value).apply()
        }

        fun setBool(context: Context, key: String, value: Boolean) {
            prefs(context).edit().putBoolean(key, value).apply()
        }

        fun saveKey(context: Context, secret: String) {
            prefs(context).edit().putString(KEY_CIPHER, SecretStore.seal(secret.trim())).apply()
        }

        fun clearKey(context: Context) {
            prefs(context).edit().remove(KEY_CIPHER).apply()
        }

        fun saveGeminiKey(context: Context, secret: String) {
            prefs(context).edit().putString(KEY_GEMINI_CIPHER, SecretStore.seal(secret.trim())).apply()
        }

        fun clearGeminiKey(context: Context) {
            prefs(context).edit().remove(KEY_GEMINI_CIPHER).apply()
        }

        fun prefs(context: Context) = context.getSharedPreferences("voice", Context.MODE_PRIVATE)
    }
}

private fun StringBuilder.appendJsonStringField(key: String, value: String, first: Boolean = false) {
    if (!first) append(',')
    appendJsonQuoted(key)
    append(':')
    appendJsonQuoted(value)
}

private fun StringBuilder.appendJsonBoolField(key: String, value: Boolean) {
    append(',')
    appendJsonQuoted(key)
    append(':')
    append(if (value) "true" else "false")
}

private fun StringBuilder.appendJsonQuoted(value: String) {
    append('"')
    for (ch in value) {
        when (ch) {
            '"' -> append("\\\"")
            '\\' -> append("\\\\")
            '\b' -> append("\\b")
            '\u000C' -> append("\\f")
            '\n' -> append("\\n")
            '\r' -> append("\\r")
            '\t' -> append("\\t")
            else -> if (ch.code < 0x20) {
                append("\\u")
                append(ch.code.toString(16).padStart(4, '0'))
            } else {
                append(ch)
            }
        }
    }
    append('"')
}
