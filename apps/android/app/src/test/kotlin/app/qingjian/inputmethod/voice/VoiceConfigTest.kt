package app.qingjian.inputmethod.voice

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class VoiceConfigTest {
    @Test fun toJson_isolates_api_keys_across_providers_and_forwards_gemini_fields() {
        val volcSecret = "volc-secret-9999"
        val geminiSecret = "gemini-secret-8888"

        val google = VoiceConfig(
            provider = VoiceConfig.PROVIDER_GOOGLE,
            resourceId = VoiceConfig.RESOURCE_HOURLY,
            apiKey = volcSecret,
            modelRoot = "/tmp/voice",
            libraryDir = "/tmp/lib",
            geminiApiKey = geminiSecret,
            geminiModel = "gemini-4-hydrogen",
            geminiBaseUrl = "https://proxy.example.com/v1",
            geminiMode = VoiceConfig.MODE_SMART,
        )
        assertTrue(google.ready)
        assertEquals("····8888", google.geminiKeyHint)
        val googleJson = google.toJson("http://127.0.0.1:7897")
        assertTrue(googleJson.contains("\"provider\":\"google\""))
        assertTrue(googleJson.contains("\"api_key\":\"\""))
        assertFalse(googleJson.contains(volcSecret))
        assertTrue(googleJson.contains("\"gemini_api_key\":\"$geminiSecret\""))
        assertTrue(googleJson.contains("\"gemini_model\":\"gemini-4-hydrogen\""))
        assertTrue(googleJson.contains("\"gemini_base_url\":\"https://proxy.example.com/v1\""))
        assertTrue(googleJson.contains("\"gemini_mode\":\"smart\""))
        assertTrue(googleJson.contains("\"proxy\":\"http://127.0.0.1:7897\""))

        val volc = VoiceConfig(
            provider = VoiceConfig.PROVIDER_VOLCENGINE,
            resourceId = VoiceConfig.RESOURCE_FILE2,
            apiKey = volcSecret,
            modelRoot = "/tmp/voice",
            libraryDir = "/tmp/lib",
            geminiApiKey = geminiSecret,
        )
        assertTrue(volc.ready)
        assertEquals("····9999", volc.keyHint)
        val volcJson = volc.toJson("http://127.0.0.1:7897")
        assertTrue(volcJson.contains("\"provider\":\"volcengine\""))
        assertTrue(volcJson.contains("\"api_key\":\"$volcSecret\""))
        assertTrue(volcJson.contains("\"gemini_api_key\":\"\""))
        assertFalse(volcJson.contains(geminiSecret))

        val computer = VoiceConfig(
            provider = VoiceConfig.PROVIDER_COMPUTER,
            resourceId = VoiceConfig.RESOURCE_HOURLY,
            apiKey = volcSecret,
            modelRoot = "/tmp/voice",
            libraryDir = "/tmp/lib",
            geminiApiKey = geminiSecret,
        )
        assertTrue(computer.ready)
        val computerJson = computer.toJson("http://127.0.0.1:7897")
        assertTrue(computerJson.contains("\"provider\":\"computer\""))
        assertTrue(computerJson.contains("\"api_key\":\"\""))
        assertTrue(computerJson.contains("\"gemini_api_key\":\"\""))
        assertFalse(computerJson.contains(volcSecret))
        assertFalse(computerJson.contains(geminiSecret))
    }

    @Test fun ready_reflects_required_credentials_and_never_prewarms_for_google_or_computer() {
        val missingGeminiKey = VoiceConfig(
            provider = VoiceConfig.PROVIDER_GOOGLE,
            resourceId = VoiceConfig.RESOURCE_HOURLY,
            apiKey = "volc-key-should-not-help",
            modelRoot = "/tmp/voice",
            libraryDir = "/tmp/lib",
            geminiApiKey = "   ",
        )
        assertFalse(missingGeminiKey.ready)
        assertNull(missingGeminiKey.geminiKeyHint)

        val missingVolcKey = VoiceConfig(
            provider = VoiceConfig.PROVIDER_VOLCENGINE,
            resourceId = VoiceConfig.RESOURCE_HOURLY,
            apiKey = null,
            modelRoot = "/tmp/voice",
            libraryDir = "/tmp/lib",
            geminiApiKey = "gemini-key-should-not-help",
        )
        assertFalse(missingVolcKey.ready)

        val none = VoiceConfig(
            provider = VoiceConfig.PROVIDER_NONE,
            resourceId = VoiceConfig.RESOURCE_HOURLY,
            apiKey = "volc-key",
            modelRoot = "/tmp/voice",
            libraryDir = "/tmp/lib",
            geminiApiKey = "gemini-key",
        )
        assertFalse(none.ready)

        val ram16g = 16L * 1024 * 1024 * 1024
        val avail8g = 8L * 1024 * 1024 * 1024
        for (provider in listOf(VoiceConfig.PROVIDER_COMPUTER, VoiceConfig.PROVIDER_GOOGLE)) {
            assertFalse(
                VoiceMemoryPolicy.shouldPrewarmOnShow(
                    isOffline = provider == VoiceConfig.PROVIDER_OFFLINE,
                    isPrivate = false,
                    modelId = VoiceConfig.MODEL_SENSEVOICE,
                    totalMemBytes = ram16g,
                    availMemBytes = avail8g,
                    lowMemory = false,
                ),
            )
        }
    }

    @Test fun toJson_escapes_special_characters_safely() {
        val config = VoiceConfig(
            provider = VoiceConfig.PROVIDER_GOOGLE,
            resourceId = VoiceConfig.RESOURCE_HOURLY,
            apiKey = null,
            modelRoot = "C:\\voice\\model",
            libraryDir = "/lib",
            geminiApiKey = "key\"with\\slash",
            geminiBaseUrl = "https://example.com/?a=\"b\"\n",
        )
        val json = config.toJson("http://127.0.0.1:7897")
        assertTrue(json.contains("\"model_root\":\"C:\\\\voice\\\\model\""))
        assertTrue(json.contains("\"gemini_api_key\":\"key\\\"with\\\\slash\""))
        assertTrue(json.contains("\"gemini_base_url\":\"https://example.com/?a=\\\"b\\\"\\n\""))
    }
}
