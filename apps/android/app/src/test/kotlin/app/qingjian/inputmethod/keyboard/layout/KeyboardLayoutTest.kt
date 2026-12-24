package app.qingjian.inputmethod.keyboard.layout

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyboardLayoutTest {
    private fun bottomPunctKeys(rows: List<List<Key>>): Pair<Key.Text, Key.Text> {
        val bottom = rows.last()
        return bottom[2] as Key.Text to bottom[4] as Key.Text
    }

    @Test
    fun chineseFullWidthBottomRowHasExclamationAndQuestionFlicks() {
        val layouts = listOf(
            KeyboardLayout.qwerty(chinese = true, fullWidth = true),
            KeyboardLayout.shuangpin(emptyMap(), "ziranma", fullWidth = true),
            KeyboardLayout.nineKey(fullWidth = true),
            KeyboardLayout.zhuyin(fullWidth = true),
            KeyboardLayout.symbols(chinese = true, fullWidth = true),
        )
        for (rows in layouts) {
            val (comma, period) = bottomPunctKeys(rows)
            assertEquals("，", comma.text)
            assertEquals(',', comma.punct)
            assertEquals("！", comma.hint)
            assertEquals('!', comma.hintPunct)
            assertEquals("！", comma.flick)
            assertEquals(listOf("！"), comma.choices)
            assertTrue(comma.poppable)

            assertEquals("。", period.text)
            assertEquals('.', period.punct)
            assertEquals("？", period.hint)
            assertEquals('?', period.hintPunct)
            assertEquals("？", period.flick)
            assertEquals(listOf("？"), period.choices)
            assertTrue(period.poppable)
        }
    }

    @Test
    fun chineseHalfWidthBottomRowUsesHalfWidthHintsAndPreservesPunct() {
        val layouts = listOf(
            KeyboardLayout.qwerty(chinese = true, fullWidth = false),
            KeyboardLayout.shuangpin(emptyMap(), "ziranma", fullWidth = false),
            KeyboardLayout.nineKey(fullWidth = false),
            KeyboardLayout.zhuyin(fullWidth = false),
            KeyboardLayout.symbols(chinese = true, fullWidth = false),
        )
        for (rows in layouts) {
            val (comma, period) = bottomPunctKeys(rows)
            assertEquals(",", comma.text)
            assertEquals(',', comma.punct)
            assertEquals("!", comma.hint)
            assertEquals('!', comma.hintPunct)
            assertEquals("!", comma.flick)
            assertEquals(listOf("!"), comma.choices)

            assertEquals(".", period.text)
            assertEquals('.', period.punct)
            assertEquals("?", period.hint)
            assertEquals('?', period.hintPunct)
            assertEquals("?", period.flick)
            assertEquals(listOf("?"), period.choices)
        }
    }

    @Test
    fun englishBottomRowHasAsciiExclamationAndQuestionFlicks() {
        val layouts = listOf(
            KeyboardLayout.qwerty(chinese = false),
            KeyboardLayout.symbols(chinese = false),
        )
        for (rows in layouts) {
            val (comma, period) = bottomPunctKeys(rows)
            assertEquals(",", comma.text)
            assertNull(comma.punct)
            assertEquals("!", comma.hint)
            assertNull(comma.hintPunct)
            assertEquals("!", comma.flick)
            assertEquals(listOf("!"), comma.choices)

            assertEquals(".", period.text)
            assertNull(period.punct)
            assertEquals("?", period.hint)
            assertNull(period.hintPunct)
            assertEquals("?", period.flick)
            assertEquals(listOf("?"), period.choices)
        }
    }

    @Test
    fun japaneseNumbersAndDefaultPunctStayUnchanged() {
        val japaneseBottom = KeyboardLayout.qwerty(chinese = true, japanese = true).last()
        val jaComma = japaneseBottom[2] as Key.Text
        val jaPeriod = japaneseBottom[4] as Key.Text
        assertEquals("、", jaComma.text)
        assertEquals("", jaComma.hint)
        assertNull(jaComma.flick)
        assertTrue(jaComma.choices.isEmpty())
        assertEquals("。", jaPeriod.text)
        assertEquals("", jaPeriod.hint)
        assertNull(jaPeriod.flick)
        assertTrue(jaPeriod.choices.isEmpty())

        for (key in KeyboardLayout.numbers().flatten().filterIsInstance<Key.Text>()) {
            assertEquals("", key.hint)
            assertNull(key.hintPunct)
            assertNull(key.flick)
            assertTrue(key.choices.isEmpty())
        }

        val plainPunct = KeyboardLayout.punct('，', fullWidth = true)
        assertEquals("", plainPunct.hint)
        assertNull(plainPunct.hintPunct)
        assertNull(plainPunct.flick)

        val applied = FlickSymbols.apply(KeyboardLayout.qwerty(chinese = true, fullWidth = true), mapOf('a' to "@"))
        val (comma, period) = bottomPunctKeys(applied)
        assertEquals("！", comma.flick)
        assertEquals("？", period.flick)
    }
}
