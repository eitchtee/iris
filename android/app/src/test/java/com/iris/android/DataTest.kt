package com.iris.android

import com.iris.android.core.CursorShape
import com.iris.android.core.HostAction
import com.iris.android.core.SessionControl
import com.iris.android.core.SessionEvent
import com.iris.android.core.VideoCodec
import com.iris.android.core.json
import com.iris.android.data.AUTO_BITRATE
import com.iris.android.data.AUTO_FPS
import com.iris.android.data.HostSessionPrefs
import com.iris.android.data.NearbyHost
import com.iris.android.data.SavedDevice
import com.iris.android.data.Store
import com.iris.android.data.StreamQuality
import com.iris.android.data.candidates
import com.iris.android.data.resolveTyped
import com.iris.android.data.withConnected
import com.iris.android.session.codecConfig
import com.iris.android.session.nalUnits
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class DataTest {
    @get:Rule
    val folder = TemporaryFolder()

    private fun device(cert: String, vararg addresses: String) =
        SavedDevice(certSha256 = cert, deviceId = "ID-$cert", name = cert, addresses = addresses.toList())

    @Test
    fun `connecting again keeps what the user chose`() {
        val prefs = HostSessionPrefs(streamQuality = StreamQuality.SHARP)
        val saved = listOf(device("a", "lan:7890").copy(name = "Mine", customName = true, prefs = prefs))
        val updated = saved.withConnected(device("a", "tailnet:7890")).single()
        assertEquals(listOf("tailnet:7890", "lan:7890"), updated.addresses)
        assertEquals("Mine", updated.name)
        assertEquals(prefs, updated.prefs)
    }

    @Test
    fun `a host keeps every MAC address it has told`() {
        val (ethernet, wifi) = "AA:BB:CC:DD:EE:FF" to "02:00:00:00:00:01"
        val saved = listOf(listOf(ethernet), emptyList(), listOf(wifi, ethernet))
            .fold(emptyList<SavedDevice>()) { saved, macs ->
                saved.withConnected(device("a", "lan:7890").copy(macAddresses = macs))
            }
        assertEquals(listOf(ethernet, wifi), saved.single().macAddresses)
    }

    @Test
    fun `an address belongs to the host that answered there last`() {
        val saved = listOf(device("a", "one:7890", "two:7890"), device("b", "three:7890"))
        assertEquals(
            listOf(device("a", "two:7890"), device("b", "three:7890"), device("c", "one:7890")),
            saved.withConnected(device("c", "one:7890")),
        )
        assertEquals(listOf("a", "c"), saved.withConnected(device("c", "three:7890")).map { it.certSha256 })
    }

    @Test
    fun `where a host announces itself is tried first`() {
        val nearby = listOf("ID-a" to "new:7890", "ID-b" to "other:7890")
            .map { (id, address) -> NearbyHost(id, id, null, address) }
        assertEquals(listOf("new:7890", "old:7890"), device("a", "old:7890").candidates(nearby))
    }

    @Test
    fun `where a host says it can be reached is saved, and IPv6 comes last`() {
        val (lan, tailnet) = "192.168.1.50:7890" to "100.64.0.2:7890"
        val (home, name) = "[2001:db8::2]:7890" to "desk.tail1.ts.net:7890"
        val connected = """{"type":"connected","name":"a","address":"$home","deviceId":"ID-a",""" +
            """"advertisedAddresses":["$lan","$tailnet"],"macAddresses":["AA:BB:CC:DD:EE:FF"],"capabilities":0,"certSha256":"a"}"""
        val host = json.decodeFromString<SessionEvent>(connected) as SessionEvent.Connected
        val reached = device("a", host.address, *host.advertisedAddresses.toTypedArray())
        assertEquals(listOf(lan, tailnet, home), emptyList<SavedDevice>().withConnected(reached).single().addresses)

        assertEquals(listOf("AA:BB:CC:DD:EE:FF"), host.macAddresses)

        // Hosts of older versions tell no addresses.
        val saved = listOf(device("a", tailnet, name)).withConnected(device("a", home))
        assertEquals(listOf(tailnet, name, home), saved.single().addresses)
        val nearby = listOf(home, lan).map { NearbyHost("ID-a", "a", null, it) }
        assertEquals(listOf(lan, tailnet, name, home), saved.single().candidates(nearby))
    }

    @Test
    fun `a new host takes away only the address where it answered`() {
        val (shared, own) = "172.17.0.1:7890" to "192.168.1.60:7890"
        val saved = listOf(device("a", shared))
        assertEquals(listOf(device("a", shared), device("b", shared, own)), saved.withConnected(device("b", own, shared))
            .map { it.copy(addresses = it.addresses.sorted()) })
    }

    @Test
    fun `a typed name leads to the machine`() {
        val desk = device("Desk", "192.168.1.50:7890", "desk:7890")
        // The user's name for the host that announces itself as "attic".
        val studio = device("Studio", "192.168.1.60:7890")
        val office = device("Office", "office.example.com:7890")
        val nearby = listOf(
            NearbyHost("ID-m", "MONOLITH", null, "192.168.1.17:7900"),
            NearbyHost("ID-Desk", "desk", null, "192.168.1.51:7890"),
            NearbyHost("ID-Studio", "attic", null, "192.168.1.61:7890"),
        )
        fun check(typed: String, portTyped: Boolean, known: SavedDevice?, vararg addresses: String) = assertEquals(
            known to addresses.toList(),
            resolveTyped(typed, portTyped, listOf(desk, studio, office), nearby),
        )
        check("monolith:7890", false, null, "192.168.1.17:7900", "monolith:7890")
        check("monolith.local:7890", false, null, "192.168.1.17:7900", "monolith.local:7890")
        check("monolith:9000", true, null, "192.168.1.17:9000", "monolith:9000")
        check("monolith.tail1.ts.net:9000", true, null, "192.168.1.17:9000", "monolith.tail1.ts.net:9000")
        check("desk:7890", false, desk, "192.168.1.51:7890", "192.168.1.50:7890", "desk:7890")
        check("desk:9000", true, desk, "192.168.1.51:9000", "192.168.1.50:9000", "desk:9000")
        check("studio:7890", false, studio, "192.168.1.61:7890", "192.168.1.60:7890", "studio:7890")
        check("attic:7890", false, studio, "192.168.1.61:7890", "192.168.1.60:7890", "attic:7890")
        // An address that is no name goes first, or alone if it may be another machine.
        check("192.168.1.50:7890", true, desk, "192.168.1.50:7890", "192.168.1.51:7890", "desk:7890")
        check("office.example.com:9000", true, null, "office.example.com:9000")
        check("unknown:7890", false, null, "unknown:7890")
    }

    @Test
    fun `devices outlast the app, and damaged files are kept`() {
        val store = Store(folder.root)
        store.devices.update { it + device("a", "lan:7890") }
        store.updateDevice("a") { it.copy(name = "Desk") }
        assertEquals("Desk", Store(folder.root).devices.value.value.single().name)
        assertEquals(1f, store.devices.value.value.single().prefs.pointerSensitivity)
        assertEquals(AUTO_FPS, store.devices.value.value.single().prefs.targetFps)
        assertEquals(AUTO_BITRATE, store.devices.value.value.single().prefs.bitrateLimit)
        assertFalse(store.devices.value.value.single().prefs.matchResolution)
        val prefs = HostSessionPrefs(pointerSensitivity = 2.5f, showStats = true, targetFps = 120, bitrateLimit = 50, matchResolution = true)
        store.updateDevice("a") { it.copy(prefs = prefs) }
        assertEquals(prefs, Store(folder.root).devices.value.value.single().prefs)

        folder.root.resolve("devices.json").writeText("{")
        assertTrue(Store(folder.root).devices.value.value.isEmpty())
        assertEquals("{", folder.root.resolve("devices.json.damaged").readText())
    }

    /** The other side is in `messages.rs`. */
    @Test
    fun `messages look as the core expects them`() {
        fun encode(control: SessionControl) = json.encodeToString(control)
        assertEquals("""{"type":"selectDisplay","displayId":"d1"}""", encode(SessionControl.SelectDisplay("d1")))
        assertEquals("""{"type":"setVideoCodec","codec":"hevc"}""", encode(SessionControl.SetVideoCodec(VideoCodec.HEVC)))
        assertEquals("""{"type":"setPrivacyScreen","enabled":true}""", encode(SessionControl.SetPrivacyScreen(true)))
        assertEquals("""{"type":"sendSas"}""", encode(SessionControl.SendSas))
        assertEquals("""{"type":"setTargetFps","fps":90}""", encode(SessionControl.SetTargetFps(90)))
        assertEquals("""{"type":"setBitrateLimit","mbps":50}""", encode(SessionControl.SetBitrateLimit(50)))
        val resolution = SessionControl.SetPreferredResolution(2960, 1848)
        assertEquals("""{"type":"setPreferredResolution","width":2960,"height":1848}""", encode(resolution))
        val action = SessionControl.Run(HostAction.TASK_MANAGER)
        assertEquals("""{"type":"hostAction","action":"task_manager"}""", encode(action))

        val stats = """{"type":"stats","fps":60.0,"bitrateKbps":8000,"encodeMs":2.5,"rttMs":null,""" +
            """"codec":"hevc","transport":"quic","width":3840,"height":1080}"""
        assertEquals(3840, (json.decodeFromString<SessionEvent>(stats) as SessionEvent.Stats).width)
        // Hashes use all 64 bits.
        val cursor = """{"type":"cursorShape","shape":{"kind":"cached","hash":18446744073709551615}}"""
        assertEquals(SessionEvent.Cursor(CursorShape.Cached(ULong.MAX_VALUE)), json.decodeFromString<SessionEvent>(cursor))
        assertEquals(SessionEvent.PrivacyScreenEnded, json.decodeFromString<SessionEvent>("""{"type":"privacyScreenEnded"}"""))
    }

    private fun bytes(vararg values: Int) = ByteArray(values.size) { values[it].toByte() }

    @Test
    fun `parameter sets are found behind both kinds of start codes`() {
        val h264 = bytes(0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 3, 0, 0, 0, 1, 0x65, 0x88, 0, 0, 3)
        assertEquals(listOf(4..5, 9..11, 16..20), nalUnits(h264))
        val (sps, pps) = codecConfig(0, h264)
        assertArrayEquals(bytes(0, 0, 0, 1, 0x67, 1), sps)
        assertArrayEquals(bytes(0, 0, 0, 1, 0x68, 2, 3), pps)

        val hevc = bytes(0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1)
        val config = bytes(0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x44, 1)
        assertArrayEquals(config, codecConfig(1, hevc).single())
        assertTrue(codecConfig(0, bytes(0, 0, 1, 0x65, 1)).isEmpty())
    }
}
