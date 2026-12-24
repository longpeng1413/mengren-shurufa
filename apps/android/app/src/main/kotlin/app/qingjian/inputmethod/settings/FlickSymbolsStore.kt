package app.qingjian.inputmethod.settings

import android.content.Context
import android.content.SharedPreferences
import app.qingjian.inputmethod.keyboard.layout.FlickSymbols

data class FlickSymbolsSnapshot(
    val updatedAtMs: Long,
    val overrides: Map<Char, String>,
)

data class FlickSymbolsSyncSummary(
    val totalPeers: Int,
    val syncedPeers: Int,
    val unsupportedPeers: Int,
    val offlinePeers: Int,
    val updatedLocal: Boolean,
    val snapshot: FlickSymbolsSnapshot?,
)

object FlickSymbolsStore {
    fun loadLocal(context: Context): FlickSymbolsSnapshot =
        loadLocal(Settings.preferences(context))

    internal fun loadLocal(
        prefs: SharedPreferences,
        nowMs: () -> Long = System::currentTimeMillis,
    ): FlickSymbolsSnapshot {
        val overrides = LinkedHashMap<Char, String>()
        for (ch in FlickSymbols.LETTERS) {
            val saved = prefs.getString("${FlickSymbols.PREFIX}$ch", null)
            if (saved != null && FlickSymbols.valid(saved)) {
                overrides[ch] = saved
            }
        }
        var updatedAtMs = prefs.getLong(FlickSymbols.KEY_UPDATED_AT, 0L).coerceAtLeast(0L)
        if (updatedAtMs == 0L && overrides.isNotEmpty()) {
            updatedAtMs = nowMs().coerceAtLeast(1L)
            prefs.edit().putLong(FlickSymbols.KEY_UPDATED_AT, updatedAtMs).apply()
        }
        return FlickSymbolsSnapshot(updatedAtMs, overrides)
    }

    fun saveLocalEdit(context: Context, overrides: Map<Char, String>): FlickSymbolsSnapshot =
        saveLocalEdit(Settings.preferences(context), overrides)

    internal fun saveLocalEdit(
        prefs: SharedPreferences,
        overrides: Map<Char, String>,
        nowMs: () -> Long = System::currentTimeMillis,
    ): FlickSymbolsSnapshot {
        val cleaned = sanitizeOverrides(overrides)
        val prev = prefs.getLong(FlickSymbols.KEY_UPDATED_AT, 0L).coerceAtLeast(0L)
        val nextTs = maxOf(nowMs().coerceAtLeast(1L), prev + 1L)
        writeSnapshot(prefs, nextTs, cleaned)
        return FlickSymbolsSnapshot(nextTs, cleaned)
    }

    fun applyRemoteSnapshot(context: Context, incoming: FlickSymbolsSnapshot): Boolean =
        applyRemoteSnapshot(Settings.preferences(context), incoming)

    internal fun applyRemoteSnapshot(
        prefs: SharedPreferences,
        incoming: FlickSymbolsSnapshot,
        nowMs: () -> Long = System::currentTimeMillis,
    ): Boolean {
        if (incoming.updatedAtMs <= 0L) return false
        val local = loadLocal(prefs, nowMs)
        if (incoming.updatedAtMs <= local.updatedAtMs) return false
        val cleaned = sanitizeOverrides(incoming.overrides)
        writeSnapshot(prefs, incoming.updatedAtMs, cleaned)
        return true
    }

    fun toJson(snapshot: FlickSymbolsSnapshot): String {
        val cleaned = sanitizeOverrides(snapshot.overrides)
        val sb = StringBuilder(128)
        sb.append("{\"updated_at_ms\":")
        sb.append(snapshot.updatedAtMs.coerceAtLeast(0L))
        sb.append(",\"overrides\":{")
        var first = true
        for (ch in cleaned.keys.sorted()) {
            val value = cleaned.getValue(ch)
            if (!first) sb.append(',')
            first = false
            sb.append('"').append(ch).append("\":\"")
            appendJsonEscaped(sb, value)
            sb.append('"')
        }
        sb.append("}}")
        return sb.toString()
    }

    fun fromJson(json: String): FlickSymbolsSnapshot? {
        val root = JsonReader(json).parseRootObject() ?: return null
        return parseSnapshotObject(root)
    }

    fun parseSyncSummary(json: String): FlickSymbolsSyncSummary? {
        val root = JsonReader(json).parseRootObject() ?: return null
        val totalPeers = asNonNegativeInt(root["total_peers"]) ?: return null
        val syncedPeers = asNonNegativeInt(root["synced_peers"]) ?: return null
        val unsupportedPeers = asNonNegativeInt(root["unsupported_peers"]) ?: return null
        val offlinePeers = asNonNegativeInt(root["offline_peers"]) ?: return null
        val updatedLocal = when (val raw = root["updated_local"]) {
            null -> false
            is Boolean -> raw
            else -> return null
        }
        val snapshot = when (val raw = root["snapshot"]) {
            null -> null
            is Map<*, *> -> parseSnapshotObject(raw) ?: return null
            else -> return null
        }
        return FlickSymbolsSyncSummary(
            totalPeers = totalPeers,
            syncedPeers = syncedPeers,
            unsupportedPeers = unsupportedPeers,
            offlinePeers = offlinePeers,
            updatedLocal = updatedLocal,
            snapshot = snapshot,
        )
    }

    private fun writeSnapshot(
        prefs: SharedPreferences,
        updatedAtMs: Long,
        overrides: Map<Char, String>,
    ) {
        val editor = prefs.edit()
        for (ch in FlickSymbols.LETTERS) {
            val key = "${FlickSymbols.PREFIX}$ch"
            val value = overrides[ch]
            if (value != null) editor.putString(key, value) else editor.remove(key)
        }
        editor.putLong(FlickSymbols.KEY_UPDATED_AT, updatedAtMs)
        editor.apply()
    }

    private fun sanitizeOverrides(overrides: Map<Char, String>): Map<Char, String> {
        val cleaned = LinkedHashMap<Char, String>()
        for (ch in FlickSymbols.LETTERS) {
            val value = overrides[ch]
            if (value != null && FlickSymbols.valid(value)) {
                cleaned[ch] = value
            }
        }
        return cleaned
    }

    private fun parseSnapshotObject(map: Map<*, *>): FlickSymbolsSnapshot? {
        val ts = asNonNegativeLong(map["updated_at_ms"]) ?: return null
        val rawOverrides = map["overrides"]
        val overrides = LinkedHashMap<Char, String>()
        when (rawOverrides) {
            null -> Unit
            is Map<*, *> -> {
                for ((k, v) in rawOverrides) {
                    val key = k as? String ?: continue
                    val value = v as? String ?: continue
                    if (key.length == 1 && key[0] in FlickSymbols.LETTERS && FlickSymbols.valid(value)) {
                        overrides[key[0]] = value
                    }
                }
            }
            else -> return null
        }
        return FlickSymbolsSnapshot(ts, overrides)
    }

    private fun asNonNegativeLong(value: Any?): Long? {
        val number = (value as? Long) ?: return null
        return number.takeIf { it >= 0L }
    }

    private fun asNonNegativeInt(value: Any?): Int? {
        val number = (value as? Long) ?: return null
        if (number < 0L || number > Int.MAX_VALUE) return null
        return number.toInt()
    }

    private fun appendJsonEscaped(sb: StringBuilder, text: String) {
        for (ch in text) {
            when (ch) {
                '"' -> sb.append("\\\"")
                '\\' -> sb.append("\\\\")
                '\b' -> sb.append("\\b")
                '\u000C' -> sb.append("\\f")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                else -> if (ch.code < 0x20) {
                    sb.append("\\u%04x".format(ch.code))
                } else {
                    sb.append(ch)
                }
            }
        }
    }

    private class JsonReader(private val input: String) {
        private var pos = 0

        fun parseRootObject(): Map<String, Any?>? {
            skipWs()
            val value = parseObject() ?: return null
            skipWs()
            return if (pos == input.length) value else null
        }

        private fun parseValue(): Any? {
            skipWs()
            if (pos >= input.length) return INVALID
            return when (input[pos]) {
                '{' -> parseObject() ?: INVALID
                '[' -> parseArray() ?: INVALID
                '"' -> parseString() ?: INVALID
                't' -> if (consume("true")) true else INVALID
                'f' -> if (consume("false")) false else INVALID
                'n' -> if (consume("null")) null else INVALID
                '-', in '0'..'9' -> parseNumber() ?: INVALID
                else -> INVALID
            }
        }

        private fun parseObject(): Map<String, Any?>? {
            if (pos >= input.length || input[pos] != '{') return null
            pos++
            skipWs()
            val map = LinkedHashMap<String, Any?>()
            if (pos < input.length && input[pos] == '}') {
                pos++
                return map
            }
            while (true) {
                skipWs()
                val key = parseString() ?: return null
                skipWs()
                if (pos >= input.length || input[pos] != ':') return null
                pos++
                val value = parseValue()
                if (value === INVALID) return null
                map[key] = value
                skipWs()
                if (pos >= input.length) return null
                when (input[pos]) {
                    ',' -> pos++
                    '}' -> {
                        pos++
                        return map
                    }
                    else -> return null
                }
            }
        }

        private fun parseArray(): List<Any?>? {
            if (pos >= input.length || input[pos] != '[') return null
            pos++
            skipWs()
            val list = ArrayList<Any?>()
            if (pos < input.length && input[pos] == ']') {
                pos++
                return list
            }
            while (true) {
                val value = parseValue()
                if (value === INVALID) return null
                list.add(value)
                skipWs()
                if (pos >= input.length) return null
                when (input[pos]) {
                    ',' -> pos++
                    ']' -> {
                        pos++
                        return list
                    }
                    else -> return null
                }
            }
        }

        private fun parseString(): String? {
            if (pos >= input.length || input[pos] != '"') return null
            pos++
            val sb = StringBuilder()
            while (pos < input.length) {
                val ch = input[pos++]
                when {
                    ch == '"' -> return sb.toString()
                    ch.code < 0x20 -> return null
                    ch == '\\' -> {
                        if (pos >= input.length) return null
                        when (val esc = input[pos++]) {
                            '"' -> sb.append('"')
                            '\\' -> sb.append('\\')
                            '/' -> sb.append('/')
                            'b' -> sb.append('\b')
                            'f' -> sb.append('\u000C')
                            'n' -> sb.append('\n')
                            'r' -> sb.append('\r')
                            't' -> sb.append('\t')
                            'u' -> {
                                if (pos + 4 > input.length) return null
                                val code = input.substring(pos, pos + 4).toIntOrNull(16) ?: return null
                                pos += 4
                                sb.append(code.toChar())
                            }
                            else -> return null
                        }
                    }
                    else -> sb.append(ch)
                }
            }
            return null
        }

        private fun parseNumber(): Any? {
            val start = pos
            if (pos < input.length && input[pos] == '-') pos++
            if (pos >= input.length || input[pos] !in '0'..'9') return null
            if (input[pos] == '0') {
                pos++
            } else {
                while (pos < input.length && input[pos] in '0'..'9') pos++
            }
            var isFloat = false
            if (pos < input.length && input[pos] == '.') {
                isFloat = true
                pos++
                if (pos >= input.length || input[pos] !in '0'..'9') return null
                while (pos < input.length && input[pos] in '0'..'9') pos++
            }
            if (pos < input.length && (input[pos] == 'e' || input[pos] == 'E')) {
                isFloat = true
                pos++
                if (pos < input.length && (input[pos] == '+' || input[pos] == '-')) pos++
                if (pos >= input.length || input[pos] !in '0'..'9') return null
                while (pos < input.length && input[pos] in '0'..'9') pos++
            }
            val token = input.substring(start, pos)
            return if (isFloat) token.toDoubleOrNull() else token.toLongOrNull()
        }

        private fun consume(literal: String): Boolean {
            if (!input.startsWith(literal, pos)) return false
            pos += literal.length
            return true
        }

        private fun skipWs() {
            while (pos < input.length && input[pos] in " \t\r\n") pos++
        }

        private companion object {
            val INVALID = Any()
        }
    }
}
