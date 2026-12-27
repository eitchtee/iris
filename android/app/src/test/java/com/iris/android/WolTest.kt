package com.iris.android

import com.iris.android.data.magicPacket
import com.iris.android.data.parseMac
import com.iris.android.data.subnetBroadcast
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class WolTest {
    private val mac = listOf(0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x0F).map { it.toByte() }.toByteArray()

    @Test
    fun `a magic packet repeats the address after six FF`() {
        val packet = magicPacket(mac)
        assertEquals(102, packet.size)
        assertArrayEquals(ByteArray(6) { -1 }, packet.copyOf(6))
        for (start in 6 until 102 step 6) assertArrayEquals(mac, packet.copyOfRange(start, start + 6))
    }

    @Test
    fun `only whole MAC addresses are read`() {
        for (text in listOf("AA:BB:CC:DD:EE:0F", "aa-bb-cc-dd-ee-0f")) assertArrayEquals(text, mac, parseMac(text))
        val bad = listOf(
            "", "AA:BB:CC:DD:EE", "AA:BB:CC:DD:EE:0F:00", "AA:BB:CC:DD:EE:F", "AA:BB:CC:DD:EE:+F",
            "AA:BB:CC:DD:EE:GG", "AA:BB:CC-DD-EE-0F", "AABBCCDDEE0F",
        )
        for (text in bad) assertNull(text, parseMac(text))
    }

    @Test
    fun `only LAN addresses have a subnet to broadcast to`() {
        assertEquals("192.168.1.255", subnetBroadcast("192.168.1.50:7890"))
        assertEquals("10.1.2.255", subnetBroadcast("10.1.2.3:7890"))
        assertEquals("172.31.0.255", subnetBroadcast("172.31.0.9:7890"))
        // The internet, Tailscale, this device, IPv6, a name and no address at all.
        val others = listOf(
            "8.8.8.8:7890", "100.64.0.2:7890", "127.0.0.1:7890", "[fd00::2]:7890", "desk:7890", "10.0.0.256:7890",
        )
        for (address in others) assertNull(address, subnetBroadcast(address))
    }
}
