package com.iris.android

import com.iris.android.core.MediaTransport
import com.iris.android.core.SessionEvent
import com.iris.android.core.VideoCodec
import com.iris.android.data.HostSessionPrefs
import com.iris.android.data.RemoteEntry
import com.iris.android.data.RemoteFolder
import com.iris.android.data.checkTransfer
import com.iris.android.data.joinRemote
import com.iris.android.data.parseFolder
import com.iris.android.session.SessionState
import com.iris.android.ui.streamDetails
import java.io.IOException
import java.util.Locale
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test

class FilesTest {
    @Test
    fun `folders of new and old hosts can be browsed`() {
        val new = """{"current_path":"C:\\a","parent_path":"C:\\","shortcuts":[],"entries":""" +
            """[{"name":"b","path":"C:\\a\\b","is_dir":false,"size":5000000000,"modified_unix":1}]}"""
        val entry = RemoteEntry("b", """C:\a\b""", false, 5_000_000_000)
        assertEquals(RemoteFolder("""C:\a""", """C:\""", listOf(entry)), parseFolder(new, """C:\a"""))

        // Up to version 0.1.1.
        val old = """{"entries":[{"name":"b","is_dir":true,"size":0}]}"""
        fun check(asked: String, current: String, parent: String?, path: String) =
            assertEquals(RemoteFolder(current, parent, listOf(RemoteEntry("b", path, true, 0))), parseFolder(old, asked))
        check("", ".", null, "./b")
        check("./a", "./a", ".", "./a/b")
    }

    @Test
    fun `failures of the core are thrown`() {
        checkTransfer("ok")
        val error = """{"error":"turned off"}"""
        assertEquals("turned off", assertThrows(IOException::class.java) { checkTransfer(error) }.message)
        assertThrows(IOException::class.java) { parseFolder(error, "") }
    }

    @Test
    fun `uploads stay in the folder that shows`() {
        assertEquals("""C:\x""", joinRemote("""C:\""", "x"))
        assertEquals("""\\nas\share\x""", joinRemote("""\\nas\share""", "x"))
        assertEquals("/x:y", joinRemote("/", "x:y"))
        assertEquals("/Users/me/x", joinRemote("/Users/me", "x"))
        for ((folder, name) in listOf("" to "x", "/a" to "../x", """C:\""" to """a\x""", """C:\""" to "a:x")) {
            assertThrows(IOException::class.java) { joinRemote(folder, name) }
        }
    }

    @Test
    fun `statistics leave out what is not known`() {
        Locale.setDefault(Locale.ROOT)
        val stats = SessionEvent.Stats(60f, 14_200, 1.4f, 4f, VideoCodec.HEVC, MediaTransport.QUIC, 0, 0)
        val state = SessionState(
            hostName = "desk",
            prefs = HostSessionPrefs(),
            stats = stats,
            transport = MediaTransport.QUIC,
            videoWidth = 1920,
            videoHeight = 1080,
        )
        assertEquals("60 fps · 14.2 Mbps · HEVC · QUIC · 1920×1080 · Enc 1.4 ms · RTT 4 ms", streamDetails(state))
        val bare = state.copy(stats = stats.copy(encodeMs = 0f, rttMs = null), videoWidth = 0)
        assertEquals("60 fps · 14.2 Mbps · HEVC · QUIC", streamDetails(bare))
        assertNull(streamDetails(state.copy(stats = null)))
    }
}
