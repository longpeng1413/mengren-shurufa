package app.qingjian.inputmethod.settings.page

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SettingsFlickerGuardTest {
    private fun syncSnapshot(
        enabled: Boolean = true,
        showBatteryOpt: Boolean = false,
        lanFileEnabled: Boolean = true,
        receivedFileCount: Int = 1,
        privateSendMode: String = "manual",
        status: String? = null,
        showingCode: String? = null,
        deviceName: String = "Mate60",
        relayEnabled: Boolean = true,
        relayUrl: String = "wss://relay.example.com",
        relayTokenSaved: Boolean = true,
        relayConnected: Boolean = true,
        peers: List<SyncPeerSnapshot> = listOf(
            SyncPeerSnapshot(
                id = "peer-1",
                name = "PC",
                fileSelected = true,
                status = "connected",
                rttMs = 12,
                lastSeen = 1_000L,
                persistent = true,
            ),
        ),
        nearby: List<SyncNearbySnapshot> = listOf(
            SyncNearbySnapshot(id = "near-1", name = "Laptop", model = "X1", address = "192.168.1.9:9000"),
        ),
        relayPeers: List<String> = listOf("relay-2"),
    ) = extractClipboardSyncStructure(
        enabled = enabled,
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
        relayConnected = relayConnected,
        peers = peers,
        nearby = nearby,
        relayPeers = relayPeers,
    )

    @Test
    fun clipboardSyncSkipsRebuildWhenOnlyRttLastSeenRelayStateOrPairedNearbyBroadcastChanges() {
        val rendered = syncSnapshot()
        val rttAndLastSeenChanged = syncSnapshot(
            relayConnected = false,
            peers = listOf(
                SyncPeerSnapshot(
                    id = "peer-1",
                    name = "PC",
                    fileSelected = true,
                    status = "unreachable",
                    rttMs = 88,
                    lastSeen = 99_999L,
                    relay = true,
                    persistent = false,
                ),
            ),
            nearby = listOf(
                SyncNearbySnapshot(id = "peer-1", name = "PC", model = "Win", address = "192.168.1.2:9000"),
                SyncNearbySnapshot(id = "near-1", name = "Laptop", model = "X1", address = "192.168.1.9:9000"),
            ),
            relayPeers = listOf("peer-1", "relay-2"),
        )
        assertFalse(shouldRebuildClipboardSync(rendered, rttAndLastSeenChanged))
    }

    @Test
    fun clipboardSyncTriggersRebuildWhenStructureChanges() {
        val rendered = syncSnapshot()
        assertTrue(shouldRebuildClipboardSync(null, rendered))
        assertTrue(shouldRebuildClipboardSync(rendered, syncSnapshot(enabled = false)))
        assertTrue(shouldRebuildClipboardSync(rendered, syncSnapshot(showBatteryOpt = true)))
        assertTrue(shouldRebuildClipboardSync(rendered, syncSnapshot(lanFileEnabled = false)))
        assertTrue(shouldRebuildClipboardSync(rendered, syncSnapshot(receivedFileCount = 2)))
        assertTrue(shouldRebuildClipboardSync(rendered, syncSnapshot(showingCode = "123456")))
        assertTrue(shouldRebuildClipboardSync(rendered, syncSnapshot(status = "paired")))
        assertTrue(
            shouldRebuildClipboardSync(
                rendered,
                syncSnapshot(
                    peers = listOf(
                        SyncPeerSnapshot("peer-1", "PC", fileSelected = true),
                        SyncPeerSnapshot("peer-2", "Mac", fileSelected = false),
                    ),
                ),
            ),
        )
        assertTrue(
            shouldRebuildClipboardSync(
                rendered,
                syncSnapshot(
                    peers = listOf(SyncPeerSnapshot("peer-1", "PC", fileSelected = false)),
                ),
            ),
        )
        assertTrue(
            shouldRebuildClipboardSync(
                rendered,
                syncSnapshot(
                    nearby = listOf(
                        SyncNearbySnapshot("near-1", "Laptop", "X1", "192.168.1.9:9000"),
                        SyncNearbySnapshot("near-2", "Pad", "M2", "192.168.1.10:9000"),
                    ),
                ),
            ),
        )
        assertTrue(shouldRebuildClipboardSync(rendered, syncSnapshot(relayPeers = emptyList())))
    }

    @Test
    fun aboutUpdateDownloadingProgressAndNonStructuralPrefsSkipRebuild() {
        val initial = extractAboutUpdateStructure(
            status = "downloading",
            offerVersion = "0.6.12",
            offerSize = 48_000_000L,
            notes = "修复设置页闪烁",
            auto = true,
            proxy = "",
            percent = 0,
            checkedAt = 1000L,
            installRequested = true,
        )
        for (percent in 0..99) {
            val tick = extractAboutUpdateStructure(
                status = "downloading",
                offerVersion = "0.6.12",
                offerSize = 48_000_000L,
                notes = "修复设置页闪烁",
                auto = true,
                proxy = "",
                percent = percent,
                checkedAt = 1000L + percent * 700L,
                installRequested = percent % 2 == 0,
            )
            assertFalse("percent=$percent must not trigger rebuild", shouldRebuildAboutUpdate(initial, tick))
        }
    }

    @Test
    fun aboutUpdateStateOrOfferChangesTriggerRebuild() {
        val downloading = extractAboutUpdateStructure(
            status = "downloading",
            offerVersion = "0.6.12",
            offerSize = 48_000_000L,
            notes = "修复设置页闪烁",
            auto = true,
            proxy = "",
            percent = 50,
        )
        assertTrue(shouldRebuildAboutUpdate(null, downloading))
        assertTrue(shouldRebuildAboutUpdate(downloading, downloading.copy(status = "ready")))
        assertTrue(shouldRebuildAboutUpdate(downloading, downloading.copy(status = "error_network")))
        assertTrue(shouldRebuildAboutUpdate(downloading, downloading.copy(status = "error_cancelled")))
        assertTrue(shouldRebuildAboutUpdate(downloading, downloading.copy(offerVersion = "0.6.13")))
        assertTrue(shouldRebuildAboutUpdate(downloading, downloading.copy(offerSize = 49_000_000L)))
        assertTrue(shouldRebuildAboutUpdate(downloading, downloading.copy(hasNotes = false)))
        assertTrue(shouldRebuildAboutUpdate(downloading, downloading.copy(auto = false)))
        assertTrue(shouldRebuildAboutUpdate(downloading, downloading.copy(proxy = "http://127.0.0.1:7890")))
    }
}
