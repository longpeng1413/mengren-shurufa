package app.qingjian.inputmethod.clipboard.sync

import org.junit.Assert.*
import org.junit.Test

class ReceivedEchoTest {
    @Test fun matching_text_is_consumed_once() {
        val echo = ReceivedEcho()
        echo.remember("from pc")
        assertTrue(echo.consume("from pc"))
        assertFalse(echo.consume("from pc"))
    }

    @Test fun unrelated_text_does_not_consume_echo() {
        val echo = ReceivedEcho()
        echo.remember("from pc")
        assertFalse(echo.consume("typed on phone"))
        assertEquals(1, echo.size())
        assertTrue(echo.consume("from pc"))
    }

    @Test fun oldest_fingerprint_is_evicted_at_capacity() {
        val echo = ReceivedEcho(32)
        for (index in 0 until 32) echo.remember("received-$index")
        echo.remember("received-32")
        assertEquals(32, echo.size())
        assertFalse(echo.consume("received-0"))
        assertTrue(echo.consume("received-1"))
        assertTrue(echo.consume("received-32"))
        assertEquals(30, echo.size())
    }

    @Test fun remembering_again_makes_text_newest_and_keeps_both_echoes() {
        val echo = ReceivedEcho(2)
        echo.remember("a")
        echo.remember("b")
        echo.remember("a")
        echo.remember("c")
        assertFalse(echo.consume("b"))
        assertTrue(echo.consume("a"))
        assertTrue(echo.consume("a"))
        assertFalse(echo.consume("a"))
        assertTrue(echo.consume("c"))
    }

    @Test fun repeated_remember_of_same_text_requires_one_consume_each() {
        val echo = ReceivedEcho()
        echo.remember("from pc")
        echo.remember("from pc")
        assertEquals(1, echo.size())
        assertTrue(echo.consume("from pc"))
        assertTrue(echo.consume("from pc"))
        assertFalse(echo.consume("from pc"))
        assertEquals(0, echo.size())
    }

    @Test fun entry_expires_at_ttl_without_sleeping() {
        var now = 0L
        val echo = ReceivedEcho(ttlMillis = 10_000L, clock = { now })
        echo.remember("from pc")
        now = 9_999L
        assertEquals(1, echo.size())
        now = 10_000L
        assertFalse(echo.consume("from pc"))
        assertEquals(0, echo.size())
    }

    @Test fun clear_drops_pending_echoes() {
        val echo = ReceivedEcho()
        echo.remember("from pc")
        echo.clear()
        assertEquals(0, echo.size())
        assertFalse(echo.consume("from pc"))
    }
}
