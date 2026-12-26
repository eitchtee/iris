package com.iris.android

import com.iris.android.data.Release
import com.iris.android.data.Version
import com.iris.android.data.parseRelease
import com.iris.android.data.verifyChecksum
import java.io.IOException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class UpdaterTest {
    @Test
    fun `versions are ordered by number, and prereleases come before their release`() {
        val ordered = listOf(
            "v0.1.9", "0.1.15-alpha", "0.1.15-beta.2", "0.1.15-beta.10", "0.1.15-beta.x", "v0.1.15+build", "0.2.0", "1.0.0",
        ).map { Version.parse(it)!! }
        ordered.zipWithNext { lower, higher -> assertTrue(lower < higher && higher > lower) }
        assertEquals(0, Version.parse("v0.1.15")!!.compareTo(Version.parse("0.1.15")!!))
        for (bad in listOf("", "1.2", "1.2.3.4", "1.2.x", "nightly", "-1.2.3")) assertNull(bad, Version.parse(bad))
    }

    private fun release(tag: String, vararg assets: String) = assets.joinToString(
        prefix = """{"tag_name":"$tag","html_url":"https://x","assets":[""",
        postfix = "]}",
    ) { """{"name":"$it","browser_download_url":"https://x/$it","size":7,"id":1}""" }

    @Test
    fun `only a newer release with an APK is an update`() {
        val full = release("v0.1.15", "Iris.dmg", "Iris-android-arm64.apk", "SHA256SUMS.txt")
        val apk = "https://x/Iris-android-arm64.apk"
        assertEquals(Release("0.1.15", apk, 7, "https://x/SHA256SUMS.txt"), parseRelease(full, "0.1.14"))
        assertNull(parseRelease(full, "0.1.15"))
        assertNull(parseRelease(full, "0.2.0"))
        assertNull(parseRelease(release("v0.1.15", "Iris-android-arm64.apk"), "0.1.14")!!.checksumsUrl)
        assertThrows(IOException::class.java) { parseRelease(release("v0.1.15", "Iris.dmg"), "0.1.14") }
        assertThrows(IOException::class.java) { parseRelease(release("nightly"), "0.1.14") }
    }

    @Test
    fun `an APK has to match its checksum`() {
        val sums = "${"b".repeat(64)}  Iris.dmg\n${"a".repeat(64)} *Iris-android-arm64.apk\r\n"
        verifyChecksum(sums, "A".repeat(64))
        for (bad in listOf(sums.replace('a', 'c'), "${"a".repeat(64)}  Iris.dmg", "")) {
            assertThrows(IOException::class.java) { verifyChecksum(bad, "a".repeat(64)) }
        }
    }
}
