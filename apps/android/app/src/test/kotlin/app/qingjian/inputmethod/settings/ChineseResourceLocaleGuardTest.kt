package app.qingjian.inputmethod.settings

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.w3c.dom.Element

class ChineseResourceLocaleGuardTest {
    private fun resolveResDir(): File {
        val cwd = File(System.getProperty("user.dir") ?: ".")
        val candidates = listOf(
            File(cwd, "src/main/res"),
            File(cwd, "app/src/main/res"),
        )
        return candidates.firstOrNull { it.isDirectory }
            ?: error("Android res directory not found from user.dir=${cwd.absolutePath}")
    }

    private fun parseStringResources(xmlFile: File): LinkedHashMap<String, String> {
        assertTrue("Missing resource file: ${xmlFile.absolutePath}", xmlFile.isFile)
        val factory = DocumentBuilderFactory.newInstance()
        val doc = factory.newDocumentBuilder().parse(xmlFile)
        val nodes = doc.getElementsByTagName("string")
        val map = LinkedHashMap<String, String>(nodes.length)
        for (i in 0 until nodes.length) {
            val elem = nodes.item(i) as Element
            val name = elem.getAttribute("name")
            assertTrue("Empty string name in ${xmlFile.name}", name.isNotEmpty())
            map[name] = elem.textContent
        }
        return map
    }

    @Test fun valuesZhMatchesDefaultChineseStringsExactly() {
        val resDir = resolveResDir()
        val defaultStrings = parseStringResources(File(resDir, "values/strings.xml"))
        val zhStrings = parseStringResources(File(resDir, "values-zh/strings.xml"))

        assertTrue("values/strings.xml must not be empty", defaultStrings.isNotEmpty())
        assertEquals(
            "values-zh/strings.xml keys must match values/strings.xml",
            defaultStrings.keys,
            zhStrings.keys,
        )
        for ((key, expected) in defaultStrings) {
            assertEquals("Mismatch in values-zh/strings.xml for key=$key", expected, zhStrings[key])
        }
    }

    @Test fun valuesZhBlocksEnglishFallbackForVoiceAndSyncStrings() {
        val resDir = resolveResDir()
        val zhStrings = parseStringResources(File(resDir, "values-zh/strings.xml"))
        val enStrings = parseStringResources(File(resDir, "values-en/strings.xml"))

        for (key in enStrings.keys) {
            assertTrue(
                "values-zh/strings.xml must define '$key' to prevent values-en override under zh locale",
                zhStrings.containsKey(key),
            )
        }

        val expectedVoiceProviders = mapOf(
            "voice_provider_none" to "不用",
            "voice_provider_volcengine" to "火山引擎 · 豆包语音",
            "voice_provider_offline" to "本机离线（免费）",
            "voice_provider_computer" to "我的电脑（离线算力）",
            "voice_provider_google" to "Google Gemini",
        )
        for ((key, expected) in expectedVoiceProviders) {
            assertEquals("Unexpected zh string for $key", expected, zhStrings[key])
        }

        val mustStayChineseKeys = listOf(
            "voice_provider_computer",
            "voice_computer_sync_status",
            "voice_computer_sync_on",
            "voice_computer_sync_off",
            "voice_computer_note",
            "flick_symbols_sync_group",
            "flick_symbols_sync_action",
            "flick_symbols_sync_off",
            "flick_symbols_sync_ready",
            "phrases_sync_now",
            "sync_relay_title",
        )
        for (key in mustStayChineseKeys) {
            val zhVal = zhStrings[key]
            val enVal = enStrings[key]
            assertTrue("Missing zh key $key", !zhVal.isNullOrBlank())
            assertNotEquals("zh key $key must not match values-en text", enVal, zhVal)
        }
    }
}
