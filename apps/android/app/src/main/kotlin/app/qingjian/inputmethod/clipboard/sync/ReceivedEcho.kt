package app.qingjian.inputmethod.clipboard.sync

import java.security.MessageDigest

/**
 * 最近由电脑同步放上系统剪贴板的文本指纹。命中时消费一次，重复收到同一段文字会累计次数，
 * 每条记录带 TTL 防止长期占位；因此后台延迟读取也不会把回声写回历史再传回电脑。
 */
internal class ReceivedEcho(
    private val capacity: Int = 32,
    private val ttlMillis: Long = 10 * 60 * 1000L,
    private val clock: () -> Long = { System.nanoTime() / 1_000_000L },
) {
    init {
        require(capacity > 0) { "capacity must be positive" }
        require(ttlMillis > 0) { "ttlMillis must be positive" }
    }

    private data class Entry(var count: Int, val expiresAt: Long)

    private val entries = LinkedHashMap<String, Entry>()

    @Synchronized
    fun remember(text: String) {
        val now = clock()
        prune(now)
        val fingerprint = fingerprint(text)
        val previous = entries.remove(fingerprint)
        entries[fingerprint] = Entry((previous?.count ?: 0) + 1, now + ttlMillis)
        while (entries.size > capacity) {
            val oldest = entries.entries.iterator()
            oldest.next()
            oldest.remove()
        }
    }

    @Synchronized
    fun consume(text: String): Boolean {
        prune(clock())
        val fingerprint = fingerprint(text)
        val entry = entries[fingerprint] ?: return false
        if (entry.count > 1) {
            entry.count -= 1
        } else {
            entries.remove(fingerprint)
        }
        return true
    }

    @Synchronized
    fun size(): Int {
        prune(clock())
        return entries.size
    }

    @Synchronized
    fun clear() {
        entries.clear()
    }

    private fun prune(now: Long) {
        val iterator = entries.entries.iterator()
        while (iterator.hasNext()) {
            if (iterator.next().value.expiresAt <= now) iterator.remove()
        }
    }

    private fun fingerprint(text: String): String =
        MessageDigest.getInstance("SHA-256")
            .digest(text.toByteArray(Charsets.UTF_8))
            .joinToString("") { "%02x".format(it) }
}
