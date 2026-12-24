package app.qingjian.inputmethod.settings.page

import android.app.AlertDialog
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.View
import android.widget.EditText
import android.widget.TextView
import app.qingjian.inputmethod.R
import app.qingjian.inputmethod.clipboard.sync.ClipboardSync
import app.qingjian.inputmethod.core.Native
import org.json.JSONObject
import app.qingjian.inputmethod.cloud.SecretStore

internal data class SyncPeerSnapshot(
    val id: String,
    val name: String,
    val fileSelected: Boolean,
    val status: String = "",
    val rttMs: Int? = null,
    val lastSeen: Long = 0L,
    val relay: Boolean = false,
    val persistent: Boolean = false,
)

internal data class SyncNearbySnapshot(
    val id: String,
    val name: String,
    val model: String,
    val address: String,
)

internal data class SyncPeerStructure(
    val id: String,
    val name: String,
    val fileSelected: Boolean,
)

internal data class SyncNearbyStructure(
    val id: String,
    val name: String,
    val model: String,
    val address: String,
)

internal data class ClipboardSyncStructure(
    val enabled: Boolean,
    val showBatteryOpt: Boolean = false,
    val lanFileEnabled: Boolean = false,
    val receivedFileCount: Int = 0,
    val privateSendMode: String = "",
    val status: String? = null,
    val showingCode: String? = null,
    val deviceName: String = "",
    val relayEnabled: Boolean = false,
    val relayUrl: String = "",
    val relayTokenSaved: Boolean = false,
    val peers: List<SyncPeerStructure> = emptyList(),
    val nearby: List<SyncNearbyStructure> = emptyList(),
    val relayPeers: List<String> = emptyList(),
)

internal fun extractClipboardSyncStructure(
    enabled: Boolean,
    showBatteryOpt: Boolean = false,
    lanFileEnabled: Boolean = false,
    receivedFileCount: Int = 0,
    privateSendMode: String = "",
    status: String? = null,
    showingCode: String? = null,
    deviceName: String = "",
    relayEnabled: Boolean = false,
    relayUrl: String = "",
    relayTokenSaved: Boolean = false,
    relayConnected: Boolean = false,
    peers: List<SyncPeerSnapshot> = emptyList(),
    nearby: List<SyncNearbySnapshot> = emptyList(),
    relayPeers: List<String> = emptyList(),
): ClipboardSyncStructure {
    if (!enabled) return ClipboardSyncStructure(enabled = false)
    val paired = HashSet<String>(peers.size)
    val peerStructures = peers.map { peer ->
        paired += peer.id
        SyncPeerStructure(id = peer.id, name = peer.name, fileSelected = peer.fileSelected)
    }
    val nearbyStructures = nearby.mapNotNull { device ->
        if (device.id in paired) null
        else SyncNearbyStructure(id = device.id, name = device.name, model = device.model, address = device.address)
    }
    val remotePeers = if (relayEnabled) relayPeers.filter { it !in paired } else emptyList()
    return ClipboardSyncStructure(
        enabled = true,
        showBatteryOpt = showBatteryOpt,
        lanFileEnabled = lanFileEnabled,
        receivedFileCount = receivedFileCount,
        privateSendMode = privateSendMode,
        status = status,
        showingCode = showingCode,
        deviceName = deviceName,
        relayEnabled = relayEnabled,
        relayUrl = relayUrl,
        relayTokenSaved = relayTokenSaved,
        peers = peerStructures,
        nearby = nearbyStructures,
        relayPeers = remotePeers,
    )
}

internal fun shouldRebuildClipboardSync(
    previous: ClipboardSyncStructure?,
    current: ClipboardSyncStructure,
): Boolean = previous == null || previous != current

/** 局域网同步页：总开关、设备名、已配对和附近的设备、配对。服务只在开关打开时运行。 */
class ClipboardSyncActivity : PageActivity(), ClipboardSync.Listener {
    override val title = R.string.page_clipboard_sync

    private var showingCode: String? = null
    private var status: String? = null
    private val main = Handler(Looper.getMainLooper())
    private val peerStateViews = mutableMapOf<String, TextView>()
    private var relayStatusView: TextView? = null
    private var lastStructure: ClipboardSyncStructure? = null
    private val pendingRebuild = Runnable {
        if (!isFinishing && !isDestroyed) rebuild()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        ClipboardSync.apply(this)
        super.onCreate(savedInstanceState)
    }

    override fun onStart() {
        super.onStart()
        ClipboardSync.addListener(this)
        (application as app.qingjian.inputmethod.QingjianApp).clipboardWatcher.capture()
        ClipboardSync.poke(this)
        runCatching { Native.clipboardSyncWatch(true) }
        refreshInPlaceOrRebuild()
    }

    override fun onStop() {
        main.removeCallbacks(pendingRebuild)
        ClipboardSync.removeListener(this)
        runCatching { Native.clipboardSyncWatch(false) }
        if (showingCode != null) {
            runCatching { Native.clipboardSyncCancelPairing() }
            showingCode = null
        }
        super.onStop()
    }

    override fun onDestroy() {
        main.removeCallbacks(pendingRebuild)
        super.onDestroy()
    }

    override fun onSyncEvent(type: String, event: JSONObject) {
        when (type) {
            "nearby", "lan_file", "private_started", "private_delivery" -> refreshInPlaceOrRebuild()
            "phrases" -> {
                status = getString(R.string.phrases_sync_received, event.optInt("count"))
                scheduleRebuild()
            }
            "paired" -> {
                showingCode = null
                status = getString(R.string.sync_paired_ok, event.optString("name"))
                scheduleRebuild()
            }
            "pair_failed" -> {
                showingCode = null
                status = getString(R.string.sync_pair_failed)
                scheduleRebuild()
            }
        }
    }

    private fun scheduleRebuild() {
        if (isFinishing || isDestroyed) return
        main.removeCallbacks(pendingRebuild)
        main.post(pendingRebuild)
    }

    private fun updateTextIfChanged(view: TextView?, text: String) {
        if (view != null && view.text.toString() != text) {
            view.text = text
        }
    }

    private fun relayStatusText(devices: JSONObject?): String =
        getString(if (devices?.optBoolean("relay_connected") == true) R.string.sync_relay_connected else R.string.sync_relay_disconnected)

    private fun formatPeerState(peer: JSONObject, id: String): String {
        val delivery = ClipboardSync.privateDelivery(id)?.let {
            getString(if (it) R.string.private_delivery_received else R.string.private_delivery_unconfirmed)
        }
        return listOfNotNull(peerState(peer), delivery).joinToString(" · ")
    }

    private fun buildStructure(
        devices: JSONObject?,
        on: Boolean = ClipboardSync.enabled(this),
        showBatteryOpt: Boolean = run {
            val power = getSystemService(android.os.PowerManager::class.java)
            power != null && !power.isIgnoringBatteryOptimizations(packageName)
        },
        lanFileEnabled: Boolean = Native.lanFileEnabled(),
        receivedFileCount: Int = app.qingjian.inputmethod.clipboard.files.LanFiles.received(this).size,
        privateSendMode: String = app.qingjian.inputmethod.clipboard.sync.PrivateSend.mode(this),
        deviceName: String = ClipboardSync.deviceName(this),
    ): ClipboardSyncStructure {
        if (!on) return extractClipboardSyncStructure(enabled = false)
        val relayEnabled = prefs.getBoolean(ClipboardSync.KEY_RELAY_ENABLED, false)
        val relayUrl = prefs.getString(ClipboardSync.KEY_RELAY_URL, "").orEmpty()
        val relayTokenSaved = prefs.contains(ClipboardSync.KEY_RELAY_TOKEN)
        val peers = mutableListOf<SyncPeerSnapshot>()
        val peerArray = devices?.optJSONArray("peers")
        if (peerArray != null) {
            for (i in 0 until peerArray.length()) {
                val peer = peerArray.getJSONObject(i)
                peers += SyncPeerSnapshot(
                    id = peer.getString("id"),
                    name = peer.getString("name"),
                    fileSelected = peer.optBoolean("file_selected"),
                    status = peer.optString("status"),
                    rttMs = if (peer.isNull("rtt_ms")) null else peer.optInt("rtt_ms", -1).takeIf { it >= 0 },
                    lastSeen = peer.optLong("last_seen", 0L),
                    relay = peer.optBoolean("relay"),
                    persistent = peer.optBoolean("persistent"),
                )
            }
        }
        val nearby = mutableListOf<SyncNearbySnapshot>()
        val nearbyArray = devices?.optJSONArray("nearby")
        if (nearbyArray != null) {
            for (i in 0 until nearbyArray.length()) {
                val device = nearbyArray.getJSONObject(i)
                nearby += SyncNearbySnapshot(
                    id = device.getString("id"),
                    name = device.getString("name"),
                    model = device.optString("model"),
                    address = device.getString("address"),
                )
            }
        }
        val relayPeers = mutableListOf<String>()
        val relayArray = devices?.optJSONArray("relay_peers")
        if (relayArray != null) {
            for (i in 0 until relayArray.length()) {
                relayPeers += relayArray.getString(i)
            }
        }
        return extractClipboardSyncStructure(
            enabled = true,
            showBatteryOpt = showBatteryOpt,
            lanFileEnabled = lanFileEnabled,
            receivedFileCount = receivedFileCount,
            privateSendMode = privateSendMode,
            status = status,
            showingCode = showingCode,
            deviceName = deviceName,
            relayEnabled = relayEnabled,
            relayUrl = relayUrl,
            relayTokenSaved = relayTokenSaved,
            relayConnected = devices?.optBoolean("relay_connected") == true,
            peers = peers,
            nearby = nearby,
            relayPeers = relayPeers,
        )
    }

    private fun refreshInPlaceOrRebuild() {
        if (isFinishing || isDestroyed) return
        val on = ClipboardSync.enabled(this)
        val devices = if (on) runCatching { Native.clipboardSyncDevices() }.getOrNull()?.let(::JSONObject) else null
        val current = buildStructure(devices, on = on)
        if (shouldRebuildClipboardSync(lastStructure, current)) {
            scheduleRebuild()
            return
        }
        if (!current.enabled) return
        updateTextIfChanged(relayStatusView, relayStatusText(devices))
        val peers = devices?.optJSONArray("peers") ?: return
        for (i in 0 until peers.length()) {
            val peer = peers.getJSONObject(i)
            val id = peer.getString("id")
            val view = peerStateViews[id]
            if (view == null) {
                scheduleRebuild()
                return
            }
            updateTextIfChanged(view, formatPeerState(peer, id))
        }
    }

    override fun content(): List<View> {
        main.removeCallbacks(pendingRebuild)
        peerStateViews.clear()
        relayStatusView = null
        val on = ClipboardSync.enabled(this)
        val views = mutableListOf<View>(
            ui.group(
                null,
                ui.toggle(R.string.sync_enabled_title, R.string.sync_enabled_note, on) {
                    prefs.edit().putBoolean(ClipboardSync.KEY_ENABLED, it).apply()
                    ClipboardSync.apply(this)
                    if (it) runCatching { Native.clipboardSyncWatch(true) }
                    rebuild()
                },
                ui.toggle(R.string.sync_neon_title, R.string.sync_neon_note, ClipboardSync.neonEnabled(this)) {
                    prefs.edit().putBoolean(ClipboardSync.KEY_NEON, it).apply()
                },
            ),
        )
        if (!on) {
            lastStructure = ClipboardSyncStructure(enabled = false)
            return views
        }
        val power = getSystemService(android.os.PowerManager::class.java)
        val showBatteryOpt = power != null && !power.isIgnoringBatteryOptimizations(packageName)
        if (showBatteryOpt) {
            views += ui.group(null, ui.action(R.string.sync_battery_opt_title, getString(R.string.sync_battery_opt_note)) {
                val intent = android.content.Intent(
                    android.provider.Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
                    android.net.Uri.parse("package:$packageName"),
                )
                runCatching { startActivity(intent) }.onFailure {
                    runCatching {
                        startActivity(android.content.Intent(android.provider.Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
                    }
                }
            })
        }
        val lanFileEnabled = Native.lanFileEnabled()
        val fileRows = mutableListOf<View>(
            ui.toggle(R.string.file_title, R.string.file_limit, lanFileEnabled) {
                if (!Native.lanFileConfigure("", it)) status = getString(R.string.file_failed)
                rebuild()
            },
        )
        val files = app.qingjian.inputmethod.clipboard.files.LanFiles
        val received = files.received(this)
        if (received.isNotEmpty()) {
            fileRows += ui.action(R.string.file_received_list, getString(R.string.file_received_count, received.size)) {
                showReceivedFiles(files, received)
            }
        }
        views += ui.group(null, fileRows)
        views += ui.group(null, ui.action(R.string.phrases_sync_now, getString(R.string.phrases_sync_note)) {
            ClipboardSync.changed()
        })
        views += ui.group(null, ui.toggle(R.string.private_receive_enabled, R.string.private_receive_note,
            app.qingjian.inputmethod.clipboard.sync.PrivateReceive.enabled(this)) {
            prefs.edit().putBoolean(app.qingjian.inputmethod.clipboard.sync.PrivateReceive.KEY_ENABLED, it).apply()
            app.qingjian.inputmethod.clipboard.sync.PrivateReceive.update(this)
        })
        val privateModes = arrayOf(getString(R.string.private_auto), getString(R.string.private_manual), getString(R.string.private_off))
        views += ui.group(null, ui.toggle(R.string.private_auto_fill, R.string.private_auto_fill_note,
            app.qingjian.inputmethod.clipboard.sync.PrivateReceive.autoFillEnabled(this)) {
            prefs.edit().putBoolean(app.qingjian.inputmethod.clipboard.sync.PrivateReceive.KEY_AUTO_FILL, it).apply()
        })
        val privateSendMode = app.qingjian.inputmethod.clipboard.sync.PrivateSend.mode(this)
        val privateIndex = app.qingjian.inputmethod.clipboard.sync.PrivateSend.MODES.indexOf(privateSendMode).coerceAtLeast(0)
        views += ui.group(null,
            ui.row(getString(R.string.private_title), privateModes[privateIndex]).apply {
                setOnClickListener { AlertDialog.Builder(this@ClipboardSyncActivity).setTitle(R.string.private_title)
                    .setSingleChoiceItems(privateModes, privateIndex) { dialog, index ->
                        prefs.edit().putString(app.qingjian.inputmethod.clipboard.sync.PrivateSend.KEY_MODE, app.qingjian.inputmethod.clipboard.sync.PrivateSend.MODES[index]).apply()
                        dialog.dismiss(); rebuild()
                    }.setNegativeButton(android.R.string.cancel, null).show() }
            },
            ui.row(getString(R.string.private_send), getString(R.string.private_note)).apply {
                setOnClickListener { app.qingjian.inputmethod.clipboard.sync.PrivateSend.manual(this@ClipboardSyncActivity) }
            })
        status?.let { views += ui.footnote(it) }
        val name = ClipboardSync.deviceName(this)
        views += ui.group(
            R.string.sync_this_device,
            ui.input(R.string.sync_device_name, name, prefs.getString(ClipboardSync.KEY_DEVICE_NAME, "").orEmpty(), false, textInputType = InputType.TYPE_CLASS_TEXT) {
                prefs.edit().putString(ClipboardSync.KEY_DEVICE_NAME, it.trim()).apply()
                ClipboardSync.restart(this)
                runCatching { Native.clipboardSyncWatch(true) }
                rebuild()
            },
        )
        val devices = runCatching { Native.clipboardSyncDevices() }.getOrNull()?.let(::JSONObject)
        lastStructure = buildStructure(
            devices = devices,
            on = true,
            showBatteryOpt = showBatteryOpt,
            lanFileEnabled = lanFileEnabled,
            receivedFileCount = received.size,
            privateSendMode = privateSendMode,
            deviceName = name,
        )
        views += relaySettings(devices)
        val peers = devices?.optJSONArray("peers")
        val nearby = devices?.optJSONArray("nearby")
        val paired = HashSet<String>()
        if (peers != null && peers.length() > 0) {
            val rows = mutableListOf<View>()
            for (i in 0 until peers.length()) {
                val peer = peers.getJSONObject(i)
                val id = peer.getString("id")
                paired += id
                if (lanFileEnabled) rows += ui.toggle(peer.getString("name"), getString(R.string.file_allow), peer.optBoolean("file_selected"), null) { Native.lanFileConfigure(id, it); rebuild() }
                val state = formatPeerState(peer, id)
                val peerRow = ui.row(peer.getString("name"), state).apply { setOnClickListener { confirmUnpair(id, peer.getString("name")) } }
                (peerRow.getChildAt(1) as? TextView)?.let { peerStateViews[id] = it }
                rows += peerRow
            }
            views += ui.group(getString(R.string.sync_paired), rows)
        }
        val rows = mutableListOf<View>()
        if (nearby != null) {
            for (i in 0 until nearby.length()) {
                val device = nearby.getJSONObject(i)
                if (device.getString("id") in paired) continue
                val address = device.getString("address")
                rows += ui.row(device.getString("name"), device.optString("model")).apply {
                    setOnClickListener { askCode(address) }
                }
            }
        }
        views += ui.group(getString(R.string.sync_nearby), rows, if (rows.isEmpty()) getString(R.string.sync_none_nearby) else null)
        val relays = devices?.optJSONArray("relay_peers")
        if (relays != null && prefs.getBoolean(ClipboardSync.KEY_RELAY_ENABLED, false)) {
            val remote = mutableListOf<View>()
            for (i in 0 until relays.length()) {
                val id = relays.getString(i)
                if (id in paired) continue
                remote += ui.row(getString(R.string.sync_relay_device, id.takeLast(8)), null).apply { setOnClickListener { askCode("relay:$id") } }
            }
            views += ui.group(getString(R.string.sync_relay_devices), remote)
        }

        val code = showingCode
        views += ui.group(
            getString(R.string.sync_pairing),
            listOf(
                ui.action(R.string.sync_show_code, code) {
                    showingCode = runCatching { Native.clipboardSyncBeginPairing() }.getOrNull()
                    status = null
                    rebuild()
                },
                ui.action(R.string.sync_enter_address, null) { askAddress() },
            ),
            if (code != null) getString(R.string.sync_code_hint) else null,
        )
        return views
    }

    private fun relaySettings(devices: JSONObject?): View {
        val tokenSaved = prefs.contains(ClipboardSync.KEY_RELAY_TOKEN)
        val statusRow = ui.row(getString(R.string.sync_relay_status), relayStatusText(devices))
        relayStatusView = statusRow.getChildAt(1) as? TextView
        return ui.group(R.string.sync_relay_title,
            ui.toggle(R.string.sync_relay_enabled, R.string.sync_relay_note, prefs.getBoolean(ClipboardSync.KEY_RELAY_ENABLED, false)) {
                prefs.edit().putBoolean(ClipboardSync.KEY_RELAY_ENABLED, it).apply()
                ClipboardSync.restart(this); rebuild()
            },
            ui.input(R.string.sync_relay_url, getString(R.string.sync_relay_url_hint), prefs.getString(ClipboardSync.KEY_RELAY_URL, "").orEmpty(), false) {
                prefs.edit().putString(ClipboardSync.KEY_RELAY_URL, it.trim()).apply()
                ClipboardSync.restart(this); rebuild()
            },
            ui.input(R.string.sync_relay_token, getString(if (tokenSaved) R.string.sync_relay_keep else R.string.sync_relay_token_hint), "", true) {
                val token = it.trim()
                if (token.isNotEmpty()) {
                    if (token.length !in 24..256 || token.any { char -> char.code !in 33..126 }) { status = getString(R.string.sync_relay_bad_token) }
                    else runCatching { SecretStore.seal(token) }.onSuccess { sealed ->
                        prefs.edit().putString(ClipboardSync.KEY_RELAY_TOKEN, sealed).apply()
                        ClipboardSync.restart(this)
                    }.onFailure { status = getString(R.string.sync_relay_bad_token) }
                }
                rebuild()
            },
            ui.action(R.string.sync_relay_clear_token, null) {
                prefs.edit().remove(ClipboardSync.KEY_RELAY_TOKEN).apply()
                ClipboardSync.restart(this); rebuild()
            },
            statusRow,
        )
    }

    private fun peerState(peer: JSONObject): String = when (peer.optString("status")) {
        "connected" -> {
            val parts = mutableListOf(getString(R.string.sync_connected))
            when {
                peer.optBoolean("relay") -> parts += getString(R.string.sync_relay_title)
                peer.optBoolean("persistent") -> parts += getString(R.string.sync_lan_persistent)
            }
            if (!peer.isNull("rtt_ms")) {
                val rtt = peer.optInt("rtt_ms", -1)
                if (rtt >= 0) parts += "${rtt} ms"
            }
            parts.joinToString(" · ")
        }
        "unreachable" -> {
            val seen = peer.optLong("last_seen", 0L)
            if (seen > 0L) {
                val ago = if (System.currentTimeMillis() - seen < 60_000L) {
                    getString(R.string.sync_just_now)
                } else {
                    android.text.format.DateUtils.getRelativeTimeSpanString(seen)
                }
                getString(R.string.sync_unreachable_since, ago)
            } else {
                getString(R.string.sync_unreachable)
            }
        }
        else -> getString(R.string.sync_connecting)
    }

    private fun field(hint: Int, type: Int, value: String = "") = EditText(this).apply {
        setHint(hint)
        inputType = type
        setText(value)
        setSingleLine()
    }

    private fun askAddress() {
        val input = field(R.string.sync_address, InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI)
        AlertDialog.Builder(this)
            .setTitle(R.string.sync_enter_address)
            .setView(input)
            .setPositiveButton(android.R.string.ok) { _, _ -> askCode(input.text.toString()) }
            .setNegativeButton(android.R.string.cancel, null)
            .show()
    }

    private fun askCode(address: String) {
        val input = field(R.string.sync_code, InputType.TYPE_CLASS_NUMBER)
        AlertDialog.Builder(this)
            .setTitle(R.string.sync_pair)
            .setView(input)
            .setPositiveButton(android.R.string.ok) { _, _ ->
                val accepted = runCatching { Native.clipboardSyncJoin(address, input.text.toString()) }.getOrDefault(false)
                status = if (accepted) null else getString(R.string.sync_bad_address)
                rebuild()
            }
            .setNegativeButton(android.R.string.cancel, null)
            .show()
    }

    private fun showReceivedFiles(
        files: app.qingjian.inputmethod.clipboard.files.LanFiles,
        received: List<java.io.File>,
    ) {
        val names = received.map { it.name }.toTypedArray()
        AlertDialog.Builder(this)
            .setTitle(R.string.file_received_list)
            .setItems(names) { _, which -> files.save(this, received[which]) }
            .setNeutralButton(R.string.file_clear_all) { _, _ ->
                files.clearReceived(this)
                status = getString(R.string.file_cleared)
                rebuild()
            }
            .setNegativeButton(android.R.string.cancel, null)
            .show()
    }

    private fun confirmUnpair(id: String, name: String) {
        AlertDialog.Builder(this)
            .setTitle(getString(R.string.sync_unpair_title, name))
            .setPositiveButton(R.string.sync_unpair) { _, _ ->
                runCatching { Native.clipboardSyncUnpair(id) }
                rebuild()
            }
            .setNegativeButton(android.R.string.cancel, null)
            .show()
    }
}
