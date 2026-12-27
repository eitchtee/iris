package com.iris.android

import com.iris.android.core.CameraInfo
import com.iris.android.core.SessionControl
import com.iris.android.core.SessionEvent
import com.iris.android.core.json
import com.iris.android.session.CameraMonitorState
import com.iris.android.session.Phase
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class CameraMonitorTest {
    private val cameras = listOf(CameraInfo("a", "Front"), CameraInfo("b", "Back"))
    private val live = CameraMonitorState(phase = Phase.Live, hostName = "desk", cameras = cameras)

    private fun CameraMonitorState.visibleIds() = visible.map(CameraInfo::id)

    @Test
    fun `a camera shows alone until it is tapped again or turned off`() {
        val solo = live.toggleSolo("b")
        assertEquals(listOf("b"), solo.visibleIds())
        assertEquals(listOf("a", "b"), solo.toggleSolo("b").visibleIds())
        assertEquals(listOf("a"), solo.toggleCamera("b").visibleIds())
        // The others go on, so that they are there at once.
        assertEquals(live.wanted, solo.wanted)
    }

    @Test
    fun `what is off stays off when the connection comes back`() {
        val off = live.toggleCamera("a").copy(listening = false)
        val lost = off.enter(Phase.Reconnecting)
        assertNull(lost.wanted)
        val back = lost.copy(phase = Phase.Live, cameras = cameras + CameraInfo("c", "New"))
        assertEquals(SessionControl.SetCameraMonitor(listOf("b", "c"), listenMic = false), back.wanted)
        assertEquals(listOf("a", "b", "c"), back.toggleCamera("a").visibleIds())
    }

    @Test
    fun `sound that has stopped is not live`() {
        val heard = live.copy(heardAt = 5_000)
        assertEquals(heard, heard.forgetOld(5_500))
        assertNull(heard.forgetOld(6_500).heardAt)
    }

    @Test
    fun `messages look as the core expects and sends them`() {
        assertEquals(
            """{"type":"setCameraMonitor","cameraIds":["a","b"],"listenMic":true}""",
            json.encodeToString<SessionControl>(live.wanted!!),
        )
        val event = """{"type":"cameras","cameras":[{"id":"a","name":"Front","width":1280,"height":720}]}"""
        assertEquals(SessionEvent.Cameras(cameras.take(1)), json.decodeFromString<SessionEvent>(event))
    }
}
