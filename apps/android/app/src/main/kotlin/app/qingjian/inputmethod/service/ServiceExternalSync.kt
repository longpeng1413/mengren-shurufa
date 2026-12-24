package app.qingjian.inputmethod.service

import android.content.Context
import android.content.res.Configuration
import android.os.Handler
import app.qingjian.inputmethod.core.AppLog
import app.qingjian.inputmethod.core.Engine
import app.qingjian.inputmethod.core.store.ClipboardStore
import app.qingjian.inputmethod.keyboard.layout.FlickSymbols
import app.qingjian.inputmethod.settings.GameKeyboard
import app.qingjian.inputmethod.settings.Settings
import app.qingjian.inputmethod.voice.VoiceConfig
import java.io.File
import java.util.concurrent.Executors

/**
 * 键盘弹出时的外部文件指纹核对与横屏应用记录：统一放在单线程后台执行，避免主线程同步磁盘与跨进程查询。
 */
internal class ServiceExternalSync(
    private val context: Context,
    private val mainHandler: Handler,
    private val writeQuietly: (() -> Unit) -> Unit,
) {
    private val appContext = context.applicationContext
    private val bgIo = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "qingjian-ime-bg").apply { isDaemon = true }
    }
    @Volatile private var closed = false
    private var lastPhrasesStamp: PhraseStamp? = null
    private var lastVoiceLexiconStamp: Pair<Long, Long>? = null
    private var lastVoiceLearnedStamp: Pair<Long, Long>? = null
    private val knownLandscapePackages = HashSet<String>()

    fun rememberLandscapeApp(packageName: String?) {
        if (packageName == null || packageName == appContext.packageName) return
        if (context.resources.configuration.orientation != Configuration.ORIENTATION_LANDSCAPE) return
        if (packageName in knownLandscapePackages) return
        submit {
            if (GameKeyboard.seen(appContext).any { it.packageName == packageName }) {
                if (!closed) mainHandler.post { if (!closed) knownLandscapePackages += packageName }
                return@submit
            }
            val label = runCatching {
                appContext.packageManager.getApplicationLabel(
                    appContext.packageManager.getApplicationInfo(packageName, 0),
                ).toString()
            }.getOrDefault(packageName)
            if (closed) return@submit
            mainHandler.post {
                if (closed) return@post
                knownLandscapePackages += packageName
                writeQuietly {
                    GameKeyboard.remember(appContext, GameKeyboard.SeenApp(packageName, label))
                }
            }
        }
    }

    fun refresh(engine: Engine) {
        val userDirPath = ClipboardStore.userDir(appContext)
        submit {
            val dir = File(userDirPath)
            val phrasesStamp = phraseStamp(dir)
            val lexiconStamp = fileStamp(File(dir, "voice-lexicon.txt"))
            val learnedStamp = fileStamp(File(dir, "voice-learned.tsv"))
            val voiceResult = runCatching { VoiceConfig.load(appContext) }
                .onFailure { AppLog.warn("load voice config failed: ${it.javaClass.name}") }
            if (closed) return@submit
            mainHandler.post {
                if (closed || !engine.ready) return@post
                if (phrasesStamp != lastPhrasesStamp) {
                    lastPhrasesStamp = phrasesStamp
                    engine.reloadPhrases(userDirPath)
                }
                if (lexiconStamp != lastVoiceLexiconStamp || learnedStamp != lastVoiceLearnedStamp) {
                    lastVoiceLexiconStamp = lexiconStamp
                    lastVoiceLearnedStamp = learnedStamp
                    engine.reloadVoiceLexicon()
                }
                voiceResult.onSuccess { engine.setVoice(it) }
            }
        }
    }

    fun phrasesChanged(engine: Engine) {
        if (closed || !engine.ready) return
        val userDirPath = ClipboardStore.userDir(appContext)
        lastPhrasesStamp = phraseStamp(File(userDirPath))
        engine.reloadPhrases(userDirPath)
    }

    @Synchronized
    fun close() {
        closed = true
        bgIo.shutdownNow()
    }

    @Synchronized
    private fun submit(work: () -> Unit) {
        if (!closed) bgIo.execute { if (!closed) work() }
    }

    private fun fileStamp(file: File): Pair<Long, Long> =
        if (file.isFile) file.lastModified() to file.length() else 0L to -1L

    private fun phraseStamp(dir: File) = PhraseStamp(
        fileStamp(File(dir, "phrases.json")),
        fileStamp(File(dir, "phrase-sync.json")),
        fileStamp(File(dir, "phrase-sync-v2.json")),
    )

    private data class PhraseStamp(
        val book: Pair<Long, Long>,
        val sync: Pair<Long, Long>,
        val syncV2: Pair<Long, Long>,
    )

    companion object {
        fun isRuntimeSettingKey(key: String?): Boolean =
            key == Settings.KEY_LANGUAGE ||
                key == Settings.KEY_PARTNER ||
                key == GameKeyboard.KEY_SEEN ||
                key?.startsWith(GameKeyboard.KEY_POSITION_PREFIX) == true ||
                key == FlickSymbols.KEY_UPDATED_AT
    }
}
