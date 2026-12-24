//! 上滑符号逐键编辑；留空恢复当前语言的默认符号。
package app.qingjian.inputmethod.settings.page

import android.app.AlertDialog
import android.content.Intent
import android.text.InputType
import android.view.View
import android.widget.EditText
import android.widget.Toast
import app.qingjian.inputmethod.R
import app.qingjian.inputmethod.clipboard.sync.ClipboardSync
import app.qingjian.inputmethod.keyboard.layout.FlickSymbols
import app.qingjian.inputmethod.keyboard.layout.Key
import app.qingjian.inputmethod.keyboard.layout.KeyboardLayout
import app.qingjian.inputmethod.settings.FlickSymbolsSnapshot
import app.qingjian.inputmethod.settings.FlickSymbolsStore
import app.qingjian.inputmethod.settings.FlickSymbolsSyncSummary
import java.util.concurrent.Executors
import kotlin.concurrent.thread
import org.json.JSONObject

class FlickSymbolsActivity : PageActivity(), ClipboardSync.Listener {
    override val title = R.string.flick_symbols_customize

    private var syncing = false
    private var syncStatus: String? = null
    private var noPairedPeers = false
    private val publishExecutor = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "qingjian-flick-publish").apply { isDaemon = true }
    }

    override fun onStart() {
        super.onStart()
        ClipboardSync.addListener(this)
        if (ClipboardSync.enabled(this)) {
            ClipboardSync.apply(this)
        }
        noPairedPeers = false
        rebuild()
    }

    override fun onStop() {
        ClipboardSync.removeListener(this)
        super.onStop()
    }

    override fun onDestroy() {
        publishExecutor.shutdown()
        super.onDestroy()
    }

    override fun onSyncEvent(type: String, event: JSONObject) {
        if (type != "flick_symbols") return
        runOnUiThread {
            if (isFinishing || isDestroyed) return@runOnUiThread
            syncStatus = getString(R.string.flick_symbols_sync_received)
            noPairedPeers = false
            rebuild()
            Toast.makeText(this, R.string.flick_symbols_sync_received, Toast.LENGTH_SHORT).show()
        }
    }

    override fun content(): List<View> {
        val defaults = KeyboardLayout.qwerty(chinese = true).flatten().filterIsInstance<Key.Letter>().associate { it.char to it.hint }
        val local = FlickSymbolsStore.loadLocal(this).overrides
        return listOf(
            syncGroup(),
            ui.group(
                null,
                FlickSymbols.LETTERS.map { char ->
                    val saved = local[char]
                    val value = saved ?: getString(R.string.flick_symbol_default, defaults[char].orEmpty())
                    ui.action(R.string.flick_symbol_edit, "${char.uppercaseChar()}  →  $value") { edit(char, saved.orEmpty()) }
                },
                footer = getString(R.string.flick_symbols_customize_note),
            ),
            ui.group(
                null,
                ui.action(R.string.flick_symbols_reset, null) {
                    AlertDialog.Builder(this).setTitle(R.string.flick_symbols_reset)
                        .setMessage(R.string.flick_symbols_reset_note)
                        .setPositiveButton(android.R.string.ok) { _, _ ->
                            val snapshot = FlickSymbolsStore.saveLocalEdit(this, emptyMap())
                            publishInBackground(snapshot)
                            rebuild()
                        }.setNegativeButton(android.R.string.cancel, null).show()
                },
            ),
        )
    }

    private fun syncGroup(): View {
        val row = if (!ClipboardSync.enabled(this)) {
            ui.link(R.string.flick_symbols_sync_action, getString(R.string.flick_symbols_sync_off)) {
                startActivity(Intent(this, ClipboardSyncActivity::class.java))
            }
        } else if (noPairedPeers && !syncing) {
            ui.link(R.string.flick_symbols_sync_action, getString(R.string.flick_symbols_sync_no_peers)) {
                startActivity(Intent(this, ClipboardSyncActivity::class.java))
            }
        } else {
            val statusText = if (syncing) {
                getString(R.string.flick_symbols_sync_running)
            } else {
                syncStatus ?: getString(R.string.flick_symbols_sync_ready)
            }
            ui.action(R.string.flick_symbols_sync_action, statusText) { triggerSync() }
        }
        return ui.group(
            getString(R.string.flick_symbols_sync_group),
            listOf(row),
            footer = getString(R.string.flick_symbols_sync_note),
        )
    }

    private fun triggerSync() {
        if (syncing) return
        if (!ClipboardSync.enabled(this)) {
            startActivity(Intent(this, ClipboardSyncActivity::class.java))
            return
        }
        syncing = true
        noPairedPeers = false
        rebuild()
        val appContext = applicationContext
        thread(name = "qingjian-flick-sync", isDaemon = true) {
            val summary = ClipboardSync.syncFlickSymbolsNow(appContext)
            runOnUiThread {
                syncing = false
                if (isFinishing || isDestroyed) return@runOnUiThread
                val message = formatSyncSummary(summary)
                noPairedPeers = summary != null && summary.totalPeers == 0
                syncStatus = message
                rebuild()
                Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
            }
        }
    }

    private fun formatSyncSummary(summary: FlickSymbolsSyncSummary?): String = when {
        summary == null -> getString(R.string.flick_symbols_sync_failed)
        summary.totalPeers == 0 -> getString(R.string.flick_symbols_sync_no_peers)
        summary.updatedLocal -> getString(R.string.flick_symbols_sync_pulled)
        summary.syncedPeers > 0 -> getString(R.string.flick_symbols_sync_done, summary.syncedPeers)
        summary.unsupportedPeers > 0 && summary.offlinePeers == 0 ->
            getString(R.string.flick_symbols_sync_unsupported)
        summary.unsupportedPeers > 0 ->
            getString(R.string.flick_symbols_sync_unsupported_offline)
        else -> getString(R.string.flick_symbols_sync_offline)
    }

    private fun publishInBackground(snapshot: FlickSymbolsSnapshot) {
        val appContext = applicationContext
        runCatching {
            publishExecutor.execute {
                ClipboardSync.publishFlickSymbols(appContext, snapshot)
            }
        }
    }

    private fun edit(char: Char, current: String) {
        val field = EditText(this).apply {
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            setSingleLine()
            setText(current)
            setSelection(current.length)
        }
        val dialog = AlertDialog.Builder(this)
            .setTitle(getString(R.string.flick_symbol_title, char.uppercaseChar().toString()))
            .setMessage(R.string.flick_symbol_edit_note).setView(field)
            .setPositiveButton(android.R.string.ok, null)
            .setNegativeButton(android.R.string.cancel, null).create()
        dialog.setOnShowListener {
            dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
                val value = field.text.toString().trim()
                if (value.isNotEmpty() && !FlickSymbols.valid(value)) {
                    field.error = getString(R.string.flick_symbol_invalid)
                } else {
                    val next = FlickSymbolsStore.loadLocal(this).overrides.toMutableMap()
                    if (value.isEmpty()) next.remove(char) else next[char] = value
                    val snapshot = FlickSymbolsStore.saveLocalEdit(this, next)
                    publishInBackground(snapshot)
                    dialog.dismiss()
                    rebuild()
                }
            }
        }
        dialog.show()
    }
}
