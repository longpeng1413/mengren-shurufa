package app.qingjian.inputmethod.clipboard.sync

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import app.qingjian.inputmethod.core.AppLog
import app.qingjian.inputmethod.core.Native
import app.qingjian.inputmethod.core.store.ClipboardStore
import app.qingjian.inputmethod.settings.FlickSymbolsSnapshot
import app.qingjian.inputmethod.settings.FlickSymbolsStore
import app.qingjian.inputmethod.settings.FlickSymbolsSyncSummary
import app.qingjian.inputmethod.settings.Settings
import kotlin.concurrent.thread
import org.json.JSONObject
import app.qingjian.inputmethod.cloud.SecretStore

/**
 * 局域网同步在安卓这边的管家：按设置开关 Rust 的同步服务和系统的局域网发现、取事件转给界面。
 * 只在进程活着时同步（键盘服务或设置页），不用常驻通知；键盘弹出时补一轮，系统杀过进程也接得上。
 */
object ClipboardSync {
    const val KEY_RELAY_ENABLED = "clipboard_relay_enabled"
    const val KEY_RELAY_URL = "clipboard_relay_url"
    const val KEY_RELAY_TOKEN = "clipboard_relay_token_cipher"
    const val KEY_ENABLED = "clipboard_sync"
    const val KEY_NEON = "clipboard_sync_neon"
    const val KEY_DEVICE_NAME = "clipboard_device_name"

    private const val POLL_MILLIS = 5_000

    /** 界面的监听：霓虹灯和设备页。主线程回调。 */
    interface Listener {
        fun onSyncEvent(type: String, event: JSONObject)
    }

    private val main = Handler(Looper.getMainLooper())
    private val listeners = LinkedHashSet<Listener>()
    @Volatile private var running = false
    @Volatile private var poller: Thread? = null
    private val privateDeliveries = mutableMapOf<String, Boolean>()
    fun privateDelivery(peer: String): Boolean? = privateDeliveries[peer]
    private var discovery: NsdDiscovery? = null

    private val receivedEcho = ReceivedEcho(32)

    /** 刚由同步放上系统剪贴板的文字；监听端首次看到同一指纹时消费掉，不写入历史也不回传。 */
    fun consumeReceivedEcho(text: String): Boolean = receivedEcho.consume(text)

    val isRunning get() = running

    fun enabled(context: Context) = Settings.preferences(context).getBoolean(KEY_ENABLED, false)

    fun neonEnabled(context: Context) = Settings.preferences(context).getBoolean(KEY_NEON, true)

    @Volatile
    private var voiceCastSession = false

    fun voiceCastEnabled(context: Context) = enabled(context) && voiceCastSession

    fun setVoiceCastEnabled(context: Context, on: Boolean) {
        voiceCastSession = on && enabled(context)
    }

    fun addListener(listener: Listener) {
        listeners.add(listener)
    }

    fun removeListener(listener: Listener) {
        listeners.remove(listener)
    }

    fun deviceName(context: Context): String {
        val saved = Settings.preferences(context).getString(KEY_DEVICE_NAME, "").orEmpty().trim()
        if (saved.isNotEmpty()) return saved
        val chinese = context.resources.configuration.locales[0].language == "zh"
        return runCatching { Native.clipboardSyncDefaultName(ClipboardStore.userDir(context), chinese) }.getOrNull().orEmpty()
    }

    /** 设置说开就开，说关就关；已经是那个状态就什么也不做。 */
    fun apply(context: Context) {
        val app = context.applicationContext
        if (enabled(app)) {
            synchronized(this) {
                if (!running) start(app)
            }
        } else {
            stop()
        }
    }

    /** 改了设备名、条数上限：重开一次。 */
    fun restart(context: Context) {
        val app = context.applicationContext
        stop()
        synchronized(this) {
            if (enabled(app) && !running) start(app)
        }
    }

    private fun relayConfig(context: Context): String {
        val prefs = Settings.preferences(context)
        val token = prefs.getString(KEY_RELAY_TOKEN, null)?.let(SecretStore::open).orEmpty()
        return JSONObject().put("enabled", prefs.getBoolean(KEY_RELAY_ENABLED, false)).put("url", prefs.getString(KEY_RELAY_URL, "").orEmpty()).put("token", token).toString()
    }

    private fun seedFlickSymbols(context: Context) {
        val local = FlickSymbolsStore.loadLocal(context)
        val updatedJson = runCatching {
            Native.clipboardSyncSeedFlickSymbols(
                ClipboardStore.userDir(context),
                FlickSymbolsStore.toJson(local),
            )
        }.onFailure {
            AppLog.warn("clipboardSyncSeedFlickSymbols failed: ${it.javaClass.simpleName}")
        }.getOrNull() ?: return
        val remote = FlickSymbolsStore.fromJson(updatedJson) ?: return
        FlickSymbolsStore.applyRemoteSnapshot(context, remote)
    }

    private fun start(context: Context) {
        seedFlickSymbols(context)
        val limit = Settings.load(context).clipboardLimit
        val started = runCatching {
            Native.clipboardSyncStart(ClipboardStore.userDir(context), deviceName(context), Build.MODEL.orEmpty(), limit, relayConfig(context))
        }.onFailure {
            app.qingjian.inputmethod.core.AppLog.warn("clipboardSyncStart failed: ${it.javaClass.simpleName}")
        }.getOrDefault(false)
        if (!started) return
        running = true
        app.qingjian.inputmethod.clipboard.files.LanNetwork.start(context)
        PrivateReceive.start(context)
        val info = runCatching { Native.clipboardSyncInfo() }.getOrNull()?.let(::JSONObject)
        if (info != null) {
            discovery = NsdDiscovery(context, info.getString("id")).apply {
                start(deviceName(context), Build.MODEL.orEmpty(), info.getInt("port"))
            }
        }
        val worker = thread(start = false, name = "qingjian-clipboard-sync", isDaemon = true) { poll(context) }
        poller = worker
        worker.start()
    }

    private fun stop() {
        val previous = synchronized(this) {
            if (!running && poller == null && discovery == null) return@synchronized null
            app.qingjian.inputmethod.clipboard.files.LanNetwork.stop()
            PrivateReceive.stop()
            privateDeliveries.clear()
            receivedEcho.clear()
            running = false
            val worker = poller
            poller = null
            runCatching { Native.clipboardSyncStop() }
                .onFailure { app.qingjian.inputmethod.core.AppLog.warn("clipboardSyncStop failed: ${it.javaClass.simpleName}") }
            worker?.interrupt()
            discovery?.stop()
            discovery = null
            worker
        }
        if (previous != null && previous !== Thread.currentThread()) {
            runCatching { previous.join(300) }
        }
    }

    fun changed() {
        if (running) {
            runCatching { Native.clipboardSyncChanged() }
                .onFailure { app.qingjian.inputmethod.core.AppLog.warn("clipboardSyncChanged failed: ${it.javaClass.simpleName}") }
        }
    }

    fun phrasesChanged() {
        if (running) {
            runCatching { Native.clipboardSyncPhrasesChanged() }
                .onFailure { app.qingjian.inputmethod.core.AppLog.warn("clipboardSyncPhrasesChanged failed: ${it.javaClass.simpleName}") }
        }
    }

    fun publishFlickSymbols(context: Context, snapshot: FlickSymbolsSnapshot): Boolean {
        val appContext = context.applicationContext
        if (enabled(appContext)) apply(appContext)
        return runCatching {
            Native.clipboardSyncUpdateFlickSymbols(
                ClipboardStore.userDir(appContext),
                FlickSymbolsStore.toJson(snapshot),
            )
        }.onFailure {
            AppLog.warn("clipboardSyncUpdateFlickSymbols failed: ${it.javaClass.simpleName}")
        }.getOrDefault(false)
    }

    fun syncFlickSymbolsNow(context: Context): FlickSymbolsSyncSummary? {
        val appContext = context.applicationContext
        if (!enabled(appContext)) return null
        apply(appContext)
        if (!running) return null
        val json = runCatching { Native.clipboardSyncSyncFlickSymbolsNow() }
            .onFailure {
                AppLog.warn("clipboardSyncSyncFlickSymbolsNow failed: ${it.javaClass.simpleName}")
            }.getOrNull() ?: return null
        val summary = FlickSymbolsStore.parseSyncSummary(json) ?: return null
        if (summary.updatedLocal && summary.snapshot != null) {
            FlickSymbolsStore.applyRemoteSnapshot(appContext, summary.snapshot)
        }
        return summary
    }

    /** 切回前台或弹出键盘时主动唤醒双向同步。 */
    fun poke(context: Context) {
        apply(context)
        if (running) {
            runCatching { Native.clipboardSyncPoke() }
                .onFailure { app.qingjian.inputmethod.core.AppLog.warn("clipboardSyncPoke failed: ${it.javaClass.simpleName}") }
        }
    }

    /** 切网后主动探活并重建可能半死的连接；由 LanNetwork 防抖后调用。 */
    fun reconnect() {
        if (running) {
            runCatching { Native.clipboardSyncReconnect() }
                .onFailure { app.qingjian.inputmethod.core.AppLog.warn("clipboardSyncReconnect failed: ${it.javaClass.simpleName}") }
        }
    }

    /** 将语音文字直输到在线设备（后台执行，主线程返回送达设备数）。 */
    fun sendVoiceText(context: Context, text: String, onResult: (Int) -> Unit) {
        apply(context)
        if (!running || text.isBlank()) {
            main.post { onResult(0) }
            return
        }
        thread(name = "qingjian-voice-cast") {
            val count = runCatching { Native.clipboardSyncVoiceSend(text) }.getOrDefault(0)
            main.post { onResult(count) }
        }
    }

    private fun poll(context: Context) {
        val self = Thread.currentThread()
        while (running && poller === self) {
            val json = runCatching { Native.clipboardSyncPoll(POLL_MILLIS) }.getOrNull() ?: continue
            val event = runCatching { JSONObject(json) }.getOrNull() ?: continue
            val type = event.optString("type")
            if (type == "flick_symbols") {
                FlickSymbolsStore.fromJson(json)?.let { FlickSymbolsStore.applyRemoteSnapshot(context, it) }
            }
            if (type == "finished" && !event.isNull("text")) putOnClipboard(context, event.getString("text"), self)
            if (type == "finished" && !event.isNull("image")) {
                val uri = app.qingjian.inputmethod.clipboard.ClipboardImageProvider.uriOf(event.getString("image"))
                main.post {
                    if (!running || poller !== self) return@post
                    runCatching {
                        context.getSystemService(ClipboardManager::class.java)?.setPrimaryClip(
                            ClipData.newUri(context.contentResolver, "猛人输入法", uri))
                    }
                }
            }
            main.post {
                if (!running || poller !== self) return@post
                if (type == "private_started") privateDeliveries.clear()
                if (type == "private_delivery") {
                    privateDeliveries[event.optString("peer")] = event.optBoolean("confirmed")
                    app.qingjian.inputmethod.core.AppLog.info("private delivery: peer=${event.optString("peer").takeLast(8)} confirmed=${event.optBoolean("confirmed")}")
                }
                listeners.toList().forEach { it.onSyncEvent(type, event) }
                when (type) {
                    "lan_file", "file_status" -> app.qingjian.inputmethod.clipboard.files.LanFiles.event(context,type,event)
                    "private_sent" -> PrivateNotice.show(context, context.getString(app.qingjian.inputmethod.R.string.private_sent, event.optInt("count")))
                    "private_failed" -> PrivateNotice.show(context, context.getString(app.qingjian.inputmethod.R.string.private_failed))
                    "private_received" -> {
                        val fillFailed = PrivateReceive.consumeFillFailure()
                        if (!fillFailed && PrivateReceive.pending()) PrivateNotice.show(context, context.getString(app.qingjian.inputmethod.R.string.private_received))
                    }
                }
            }
        }
    }

    /** 输入法在后台也可以写系统剪贴板；读才受限。 */
    private fun putOnClipboard(context: Context, text: String, self: Thread) {
        if (!running || poller !== self) return
        receivedEcho.remember(text)
        main.post {
            if (!running || poller !== self) return@post
            runCatching {
                context.getSystemService(ClipboardManager::class.java)
                    ?.setPrimaryClip(ClipData.newPlainText(context.getString(app.qingjian.inputmethod.R.string.app_name), text))
            }
        }
    }
}

/** 校验并提取远端语音直输事件中的非空文本；非语音事件、缺字段或纯空白均返回 null。 */
internal fun normalizeVoiceTextEvent(type: String?, hasText: Boolean, text: String?): String? {
    if (type != "voice_text" || !hasText) return null
    return text?.takeIf { it.isNotBlank() }
}

internal fun extractVoiceText(event: JSONObject): String? =
    normalizeVoiceTextEvent(event.optString("type"), !event.isNull("text"), event.optString("text", ""))
