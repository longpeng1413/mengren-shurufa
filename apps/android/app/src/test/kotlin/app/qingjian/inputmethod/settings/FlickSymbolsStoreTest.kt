package app.qingjian.inputmethod.settings

import android.content.SharedPreferences
import app.qingjian.inputmethod.keyboard.layout.FlickSymbols
import app.qingjian.inputmethod.service.ServiceExternalSync
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class FlickSymbolsStoreTest {
    private class InMemoryPrefs : SharedPreferences {
        private val data = LinkedHashMap<String, Any>()
        var applyCount = 0
            private set

        fun seedString(key: String, value: String) {
            data[key] = value
        }

        fun seedLong(key: String, value: Long) {
            data[key] = value
        }

        override fun getAll(): MutableMap<String, *> = LinkedHashMap(data)

        override fun getString(key: String?, defValue: String?): String? =
            (data[key] as? String) ?: defValue

        override fun getStringSet(key: String?, defValues: MutableSet<String>?): MutableSet<String>? =
            @Suppress("UNCHECKED_CAST")
            ((data[key] as? Set<String>)?.toMutableSet()) ?: defValues

        override fun getInt(key: String?, defValue: Int): Int =
            (data[key] as? Int) ?: defValue

        override fun getLong(key: String?, defValue: Long): Long =
            (data[key] as? Long) ?: defValue

        override fun getFloat(key: String?, defValue: Float): Float =
            (data[key] as? Float) ?: defValue

        override fun getBoolean(key: String?, defValue: Boolean): Boolean =
            (data[key] as? Boolean) ?: defValue

        override fun contains(key: String?): Boolean = data.containsKey(key)

        override fun edit(): SharedPreferences.Editor = object : SharedPreferences.Editor {
            private val updates = LinkedHashMap<String, Any?>()
            private var cleared = false

            override fun putString(key: String?, value: String?): SharedPreferences.Editor = apply {
                if (key != null) updates[key] = value
            }

            override fun putStringSet(key: String?, values: MutableSet<String>?): SharedPreferences.Editor = apply {
                if (key != null) updates[key] = values?.toSet()
            }

            override fun putInt(key: String?, value: Int): SharedPreferences.Editor = apply {
                if (key != null) updates[key] = value
            }

            override fun putLong(key: String?, value: Long): SharedPreferences.Editor = apply {
                if (key != null) updates[key] = value
            }

            override fun putFloat(key: String?, value: Float): SharedPreferences.Editor = apply {
                if (key != null) updates[key] = value
            }

            override fun putBoolean(key: String?, value: Boolean): SharedPreferences.Editor = apply {
                if (key != null) updates[key] = value
            }

            override fun remove(key: String?): SharedPreferences.Editor = apply {
                if (key != null) updates[key] = null
            }

            override fun clear(): SharedPreferences.Editor = apply {
                cleared = true
            }

            override fun commit(): Boolean {
                apply()
                return true
            }

            override fun apply() {
                applyCount++
                if (cleared) data.clear()
                for ((k, v) in updates) {
                    if (v == null) data.remove(k) else data[k] = v
                }
            }
        }

        override fun registerOnSharedPreferenceChangeListener(
            listener: SharedPreferences.OnSharedPreferenceChangeListener?,
        ) = Unit

        override fun unregisterOnSharedPreferenceChangeListener(
            listener: SharedPreferences.OnSharedPreferenceChangeListener?,
        ) = Unit
    }

    @Test fun legacyOverridesMigrateTimestampOnFirstLoad() {
        val prefs = InMemoryPrefs()
        prefs.seedString("${FlickSymbols.PREFIX}a", "@")
        prefs.seedString("${FlickSymbols.PREFIX}q", "💡")

        val snap = FlickSymbolsStore.loadLocal(prefs, nowMs = { 1_700_000_123L })

        assertEquals(1_700_000_123L, snap.updatedAtMs)
        assertEquals(mapOf('a' to "@", 'q' to "💡"), snap.overrides)
        assertEquals(1_700_000_123L, prefs.getLong(FlickSymbols.KEY_UPDATED_AT, 0L))
        assertEquals(1, prefs.applyCount)

        val emptyPrefs = InMemoryPrefs()
        val emptySnap = FlickSymbolsStore.loadLocal(emptyPrefs, nowMs = { 1_700_000_999L })
        assertEquals(0L, emptySnap.updatedAtMs)
        assertTrue(emptySnap.overrides.isEmpty())
        assertEquals(0, emptyPrefs.applyCount)
    }

    @Test fun saveLocalEditEnforcesMonotonicTimestampAndSingleAtomicApply() {
        val prefs = InMemoryPrefs()
        prefs.seedLong(FlickSymbols.KEY_UPDATED_AT, 5_000L)

        val first = FlickSymbolsStore.saveLocalEdit(prefs, mapOf('a' to "!"), nowMs = { 4_000L })
        assertEquals(5_001L, first.updatedAtMs)
        assertEquals(mapOf('a' to "!"), first.overrides)
        assertEquals(1, prefs.applyCount)

        val second = FlickSymbolsStore.saveLocalEdit(prefs, mapOf('a' to "!", 'z' to "?"), nowMs = { 5_001L })
        assertEquals(5_002L, second.updatedAtMs)
        assertEquals(2, prefs.applyCount)
        assertEquals("?", prefs.getString("${FlickSymbols.PREFIX}z", null))
    }

    @Test fun resetClearsAllOverridesWithMonotonicTimestamp() {
        val prefs = InMemoryPrefs()
        FlickSymbolsStore.saveLocalEdit(prefs, mapOf('a' to "@", 'm' to "#"), nowMs = { 10_000L })

        val reset = FlickSymbolsStore.saveLocalEdit(prefs, emptyMap(), nowMs = { 10_000L })
        assertEquals(10_001L, reset.updatedAtMs)
        assertTrue(reset.overrides.isEmpty())
        for (ch in FlickSymbols.LETTERS) {
            assertNull(prefs.getString("${FlickSymbols.PREFIX}$ch", null))
        }
        assertEquals(10_001L, prefs.getLong(FlickSymbols.KEY_UPDATED_AT, 0L))
    }

    @Test fun applyRemoteSnapshotFollowsStrictLwwAndRemovesStaleKeys() {
        val prefs = InMemoryPrefs()
        FlickSymbolsStore.saveLocalEdit(prefs, mapOf('a' to "@", 'b' to "#"), nowMs = { 2_000L })
        val appliesBefore = prefs.applyCount

        assertFalse(
            FlickSymbolsStore.applyRemoteSnapshot(
                prefs,
                FlickSymbolsSnapshot(2_000L, mapOf('c' to "$")),
                nowMs = { 2_500L },
            ),
        )
        assertFalse(
            FlickSymbolsStore.applyRemoteSnapshot(
                prefs,
                FlickSymbolsSnapshot(1_999L, mapOf('c' to "$")),
                nowMs = { 2_500L },
            ),
        )
        assertFalse(
            FlickSymbolsStore.applyRemoteSnapshot(
                prefs,
                FlickSymbolsSnapshot(0L, mapOf('c' to "$")),
                nowMs = { 2_500L },
            ),
        )
        assertEquals(appliesBefore, prefs.applyCount)

        assertTrue(
            FlickSymbolsStore.applyRemoteSnapshot(
                prefs,
                FlickSymbolsSnapshot(2_001L, mapOf('c' to "$", 'a' to "!")),
                nowMs = { 2_500L },
            ),
        )
        assertEquals(appliesBefore + 1, prefs.applyCount)
        val loaded = FlickSymbolsStore.loadLocal(prefs, nowMs = { 3_000L })
        assertEquals(2_001L, loaded.updatedAtMs)
        assertEquals(mapOf('a' to "!", 'c' to "$"), loaded.overrides)
        assertNull(prefs.getString("${FlickSymbols.PREFIX}b", null))
    }

    @Test fun invalidKeysAndValuesAreFilteredInJsonAndStore() {
        val raw = """
            {
              "type": "flick_symbols",
              "updated_at_ms": 9000,
              "overrides": {
                "a": "!",
                "A": "?",
                "ab": "#",
                "1": "@",
                "b": "has space",
                "c": "",
                "d": "123456789",
                "e": "\u0007",
                "q": "💡"
              }
            }
        """.trimIndent()
        val parsed = FlickSymbolsStore.fromJson(raw)
        assertNotNull(parsed)
        assertEquals(9000L, parsed!!.updatedAtMs)
        assertEquals(mapOf('a' to "!", 'q' to "💡"), parsed.overrides)

        val prefs = InMemoryPrefs()
        assertTrue(
            FlickSymbolsStore.applyRemoteSnapshot(
                prefs,
                FlickSymbolsSnapshot(9000L, mapOf('a' to "!", 'A' to "?", 'b' to "a b", 'c' to "\n")),
            ),
        )
        assertEquals(mapOf('a' to "!"), FlickSymbolsStore.loadLocal(prefs).overrides)
        assertNull(prefs.getString("${FlickSymbols.PREFIX}A", null))
        assertNull(prefs.getString("${FlickSymbols.PREFIX}b", null))
        assertNull(prefs.getString("${FlickSymbols.PREFIX}c", null))
    }

    @Test fun jsonRoundTripAndSummaryParsing() {
        val original = FlickSymbolsSnapshot(
            updatedAtMs = 1_700_000_555L,
            overrides = mapOf('a' to "\"\\", 'q' to "💡", 'z' to "()"),
        )
        val encoded = FlickSymbolsStore.toJson(original)
        val decoded = FlickSymbolsStore.fromJson(encoded)
        assertEquals(original, decoded)

        assertNull(FlickSymbolsStore.fromJson("not json"))
        assertNull(FlickSymbolsStore.fromJson("""{"updated_at_ms":-1,"overrides":{}}"""))
        assertNull(FlickSymbolsStore.fromJson("""{"overrides":{"a":"!"}}"""))

        val summaryJson = """
            {
              "total_peers": 3,
              "synced_peers": 2,
              "unsupported_peers": 1,
              "offline_peers": 0,
              "updated_local": true,
              "snapshot": $encoded
            }
        """.trimIndent()
        val summary = FlickSymbolsStore.parseSyncSummary(summaryJson)
        assertNotNull(summary)
        assertEquals(3, summary!!.totalPeers)
        assertEquals(2, summary.syncedPeers)
        assertEquals(1, summary.unsupportedPeers)
        assertEquals(0, summary.offlinePeers)
        assertTrue(summary.updatedLocal)
        assertEquals(original, summary.snapshot)
    }

    @Test fun updatedAtKeyIsTreatedAsRuntimeSettingKey() {
        assertTrue(ServiceExternalSync.isRuntimeSettingKey(FlickSymbols.KEY_UPDATED_AT))
        assertFalse(ServiceExternalSync.isRuntimeSettingKey("${FlickSymbols.PREFIX}a"))
    }
}
