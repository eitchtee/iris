package com.iris.android

import com.iris.android.input.DirectGestures
import com.iris.android.input.Finger
import com.iris.android.input.RemotePointer
import com.iris.android.input.Scheduler
import com.iris.android.input.TouchFrame
import com.iris.android.input.TouchGestures
import com.iris.android.input.TouchPhase
import com.iris.android.input.TouchPhase.CANCEL
import com.iris.android.input.TouchPhase.DOWN
import com.iris.android.input.TouchPhase.MOVE
import com.iris.android.input.TouchPhase.UP
import com.iris.android.input.TouchpadGesture
import com.iris.android.input.TouchpadGesture.PINCH
import com.iris.android.input.TouchpadGesture.SCROLL
import com.iris.android.input.TouchpadGestures
import com.iris.android.input.TrackpadGestures
import com.iris.android.input.Viewport
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

private val LEFT_CLICK = listOf("button 1 down", "button 1 up")
private val RIGHT_CLICK = listOf("button 2 down", "button 2 up")

class GesturesTest {
    private val out = Recorder()
    private val pointer = RemotePointer(out)

    /** A display of 1000x500 in a view of the same shape. */
    private val viewport = Viewport().apply { resize(1000f, 500f, 2000, 1000) }
    private var zooms = 0
    private val scheduled = mutableListOf<() -> Unit>()
    private val schedule: Scheduler = { _, action ->
        scheduled += action
        { scheduled -= action }
    }
    private val trackpad = TrackpadGestures(pointer, out, viewport, schedule) { zooms++ }
    private val touchpad = TouchpadGestures(pointer, out, viewport, schedule) { zooms++ }
    private val direct = DirectGestures(pointer, out, viewport, schedule, {})

    private fun TouchGestures.touch(phase: TouchPhase, time: Long, vararg fingers: Pair<Int, Int>) =
        onTouch(TouchFrame(phase, time, fingers.map { (x, y) -> Finger(x.toFloat(), y.toFloat()) }))

    private fun TouchGestures.tap(time: Long, vararg fingers: Pair<Int, Int>) {
        for (count in 1..fingers.size) touch(DOWN, time + count, *fingers.take(count).toTypedArray())
        for (count in fingers.size - 1 downTo 0) touch(UP, time + 50, *fingers.take(count).toTypedArray())
    }

    @Test
    fun `taps on the trackpad click by the number of fingers`() {
        trackpad.tap(0, 10 to 10)
        assertEquals(LEFT_CLICK, out.take())
        trackpad.tap(1000, 10 to 10, 60 to 10)
        assertEquals(RIGHT_CLICK, out.take())
        trackpad.tap(2000, 10 to 10, 60 to 10, 110 to 10)
        assertEquals(listOf("button 3 down", "button 3 up"), out.take())

        // A finger that rests is no tap.
        trackpad.touch(DOWN, 3000, 10 to 10)
        trackpad.touch(UP, 4000)
        assertEquals(emptyList<String>(), out.take())
    }

    @Test
    fun `without a picture two fingers scroll, however they move, and never slow the pointer`() {
        val remote = RemotePointer(out).apply { game = true }
        val pad = TrackpadGestures(remote, out, viewport = null, schedule)
        fun swipe(time: Long): Float {
            pad.touch(DOWN, time, 200 to 200)
            pad.touch(MOVE, time + 10, 210 to 200)
            pad.touch(MOVE, time + 20, 250 to 200)
            pad.touch(UP, time + 1000)
            return out.take().single().removePrefix("relative ").substringBefore(' ').toFloat()
        }
        val before = swipe(0)
        pad.touch(DOWN, 2000, 200 to 200)
        pad.touch(DOWN, 2001, 200 to 200, 300 to 200)
        // Apart, which is a pinch elsewhere, and then down.
        pad.touch(MOVE, 2010, 150 to 200, 350 to 200)
        pad.touch(MOVE, 2020, 100 to 236, 400 to 236)
        pad.touch(UP, 2900, 100 to 236)
        pad.touch(UP, 2910)
        assertEquals(listOf("scroll 0.00 2.00"), out.take().map { it.replace("-0.00", "0.00") })
        // Fractions of a pixel are kept for the next movement.
        assertEquals(before, swipe(5000), 1f)
    }

    @Test
    fun `the trackpad moves the pointer from where it is, and further when fast`() {
        fun swipe(time: Long, step: Long): Float {
            pointer.moveTo(0f, 0.5f)
            trackpad.touch(DOWN, time, 200 to 200)
            trackpad.touch(MOVE, time + step, 210 to 200)
            trackpad.touch(MOVE, time + 2 * step, 250 to 200)
            trackpad.touch(UP, time + 1000)
            return pointer.x
        }
        val slow = swipe(0, 400)
        val fast = swipe(10_000, 10)
        assertTrue("$slow $fast", slow > 0 && fast > 2 * slow)
        assertEquals(0.5f, pointer.y)
        assertTrue(out.take().none { it.startsWith("button") })
    }

    @Test
    fun `the trackpad moves the pointer as fast on the screen at any zoom`() {
        fun swipe(time: Long): Float {
            pointer.moveTo(0f, 0.5f)
            trackpad.touch(DOWN, time, 200 to 200)
            trackpad.touch(MOVE, time + 10, 210 to 200)
            trackpad.touch(MOVE, time + 20, 250 to 200)
            trackpad.touch(UP, time + 30)
            return pointer.x
        }
        val zoomedOut = swipe(0)
        viewport.pinch(3f, 500f, 250f, 0f, 0f)
        assertEquals(3f, viewport.zoom)
        val zoomedIn = swipe(1000)
        assertTrue(zoomedOut > 0)
        assertEquals(zoomedOut / 3, zoomedIn, 0.0001f)
    }

    @Test
    fun `the sensitivity scales movement but not positions`() {
        pointer.width = 1000
        for (sensitivity in listOf(0.5f, 1f, 2.5f)) {
            pointer.sensitivity = sensitivity
            pointer.game = false
            pointer.moveTo(0.1f, 0.5f)
            assertEquals(0.1f, pointer.x, 0f)
            pointer.moveBy(100f, 0f)
            assertEquals(0.1f + 0.1f * sensitivity, pointer.x, 0.001f)
            out.take()
            pointer.game = true
            pointer.moveBy(100f, -20f)
            assertEquals(listOf("relative ${(100 * sensitivity).toInt()} ${(-20 * sensitivity).toInt()}"), out.take())
        }
    }

    @Test
    fun `two fingers on a captured touchpad scroll or zoom, and pressing it is no tap`() {
        val pad = TrackpadGestures(pointer, out, viewport, schedule, hardware = true) { zooms++ }
        pad.touch(DOWN, 0, 100 to 100)
        pad.touch(DOWN, 10, 100 to 100, 200 to 100)
        pad.touch(MOVE, 20, 100 to 110, 200 to 110)
        pad.touch(MOVE, 30, 100 to 150, 200 to 150)
        pad.touch(UP, 40)
        assertEquals(listOf("scroll 0.00 2.22"), out.take().map { it.replace("-0.00", "0.00") })
        assertEquals(1f, viewport.zoom)

        pad.touch(DOWN, 1000, 100 to 100)
        pad.touch(DOWN, 1010, 100 to 100, 200 to 100)
        pad.touch(MOVE, 1020, 90 to 100, 210 to 100)
        pad.touch(MOVE, 1030, 30 to 100, 270 to 100)
        pad.touch(UP, 1040)
        assertEquals(2f, viewport.zoom, 0.01f)
        assertEquals(emptyList<String>(), out.take())

        pad.touch(DOWN, 2000, 100 to 100)
        pad.pressed()
        pad.touch(UP, 2050)
        assertEquals(emptyList<String>(), out.take())
    }

    @Test
    fun `a tap and a drag drag, and a cancelled drag lets go`() {
        trackpad.tap(0, 10 to 10)
        out.take()
        trackpad.touch(DOWN, 200, 10 to 10)
        trackpad.touch(MOVE, 220, 40 to 10)
        assertEquals(listOf("button 1 down"), out.take())
        trackpad.touch(MOVE, 240, 80 to 10)
        assertTrue(out.take().single().startsWith("move"))
        trackpad.touch(UP, 300)
        assertEquals(listOf("button 1 up"), out.take())

        trackpad.tap(1000, 10 to 10)
        trackpad.touch(DOWN, 1200, 10 to 10)
        trackpad.touch(MOVE, 1220, 40 to 10)
        out.take()
        trackpad.touch(CANCEL, 1240)
        assertEquals(listOf("button 1 up"), out.take())
    }

    @Test
    fun `three fingers on the trackpad scroll and those that stay do nothing`() {
        trackpad.touch(DOWN, 0, 100 to 100)
        trackpad.touch(DOWN, 10, 100 to 100, 200 to 100)
        trackpad.touch(DOWN, 15, 100 to 100, 200 to 100, 300 to 100)
        trackpad.touch(MOVE, 20, 100 to 110, 200 to 110, 300 to 110)
        trackpad.touch(MOVE, 30, 100 to 150, 200 to 150, 300 to 150)
        trackpad.touch(MOVE, 40, 140 to 150, 240 to 150, 340 to 150)
        // The picture follows the fingers: down is wheel up, and right is wheel left.
        assertEquals(listOf("scroll 0.00 2.22", "scroll -2.22 0.00"), out.take().map { it.replace("-0.00", "0.00") })
        trackpad.touch(UP, 50, 140 to 150, 240 to 150)
        trackpad.touch(MOVE, 60, 140 to 150, 440 to 350)
        trackpad.touch(UP, 70, 140 to 150)
        trackpad.touch(MOVE, 80, 300 to 300)
        trackpad.touch(UP, 90)
        assertEquals(emptyList<String>(), out.take())
        assertEquals(1f, viewport.zoom)
        assertEquals(0, zooms)
    }

    @Test
    fun `two fingers on the trackpad zoom and pan, and never scroll`() {
        trackpad.touch(DOWN, 0, 400 to 250)
        trackpad.touch(DOWN, 10, 400 to 250, 600 to 250)
        trackpad.touch(MOVE, 20, 390 to 250, 610 to 250)
        trackpad.touch(MOVE, 30, 280 to 250, 720 to 250)
        assertEquals(2f, viewport.zoom, 0.01f)
        assertEquals(-500f, viewport.left, 0.01f)
        trackpad.touch(MOVE, 40, 380 to 250, 820 to 250)
        assertEquals(-400f, viewport.left, 0.01f)
        trackpad.touch(UP, 50, 380 to 250)
        trackpad.touch(MOVE, 60, 100 to 100)
        trackpad.touch(UP, 70)

        // Without spreading, they only pan.
        trackpad.touch(DOWN, 1000, 400 to 250)
        trackpad.touch(DOWN, 1010, 400 to 250, 600 to 250)
        trackpad.touch(MOVE, 1020, 410 to 250, 610 to 250)
        trackpad.touch(MOVE, 1030, 510 to 250, 710 to 250)
        trackpad.touch(UP, 1040, 510 to 250)
        trackpad.touch(UP, 1050)
        assertEquals(-300f, viewport.left, 0.01f)
        assertEquals(2f, viewport.zoom, 0.01f)
        assertEquals(emptyList<String>(), out.take())

        // Zoomed in, taps click as before.
        trackpad.tap(2000, 10 to 10, 60 to 10)
        assertEquals(RIGHT_CLICK, out.take())
    }

    @Test
    fun `in game mode the trackpad sends movement and loses no fractions`() {
        pointer.game = true
        repeat(10) { pointer.moveBy(0.25f, -0.25f) }
        assertEquals(listOf("relative 1 -1", "relative 1 -1"), out.take())
    }

    @Test
    fun `direct touch clicks and drags what is under the finger`() {
        direct.tap(0, 250 to 250)
        assertEquals(listOf("move 0.25 0.50") + LEFT_CLICK, out.take())
        // The second tap missed a little, but a double click has to stay in place.
        direct.tap(150, 262 to 255)
        assertEquals(listOf("move 0.25 0.50") + LEFT_CLICK, out.take())

        direct.touch(DOWN, 1000, 100 to 100)
        direct.touch(MOVE, 1010, 200 to 100)
        direct.touch(MOVE, 1020, 300 to 100)
        direct.touch(UP, 1030)
        assertEquals(
            listOf("move 0.10 0.20", "button 1 down", "move 0.20 0.20", "move 0.30 0.20", "button 1 up"),
            out.take(),
        )
    }

    @Test
    fun `a long press is a right click and nothing else`() {
        direct.touch(DOWN, 0, 500 to 250)
        scheduled.removeAt(0)()
        assertEquals(listOf("move 0.50 0.50") + RIGHT_CLICK, out.take())
        direct.touch(MOVE, 600, 700 to 250)
        direct.touch(UP, 700)
        assertEquals(emptyList<String>(), out.take())

        direct.touch(DOWN, 1000, 500 to 250)
        direct.touch(MOVE, 1010, 600 to 250)
        assertTrue(scheduled.isEmpty())
    }

    @Test
    fun `three fingers scroll and two zoom and pan under direct touch`() {
        direct.touch(DOWN, 0, 400 to 250)
        direct.touch(DOWN, 10, 400 to 250, 600 to 250)
        // The third finger lands after the others have moved.
        direct.touch(MOVE, 12, 400 to 262, 600 to 262)
        direct.touch(DOWN, 15, 400 to 250, 500 to 250, 600 to 250)
        direct.touch(MOVE, 20, 400 to 270, 500 to 270, 600 to 270)
        direct.touch(MOVE, 30, 400 to 310, 500 to 310, 600 to 310)
        direct.touch(MOVE, 40, 300 to 310, 500 to 310, 700 to 310)
        direct.touch(UP, 50, 300 to 310, 500 to 310)
        direct.touch(MOVE, 55, 100 to 310, 700 to 310)
        direct.touch(UP, 60, 300 to 310)
        direct.touch(UP, 70)
        val scrolled = out.take().map { it.replace("-0.00", "0.00") }
        assertEquals(listOf("move 0.50 0.50", "scroll 0.00 2.22", "scroll 0.00 0.00"), scrolled)
        assertEquals(1f, viewport.zoom)

        direct.touch(DOWN, 1000, 400 to 250)
        direct.touch(DOWN, 1010, 400 to 250, 600 to 250)
        direct.touch(MOVE, 1020, 390 to 250, 610 to 250)
        direct.touch(MOVE, 1030, 280 to 250, 720 to 250)
        direct.touch(UP, 1040, 280 to 250)
        direct.touch(UP, 1050)
        assertEquals(emptyList<String>(), out.take())
        assertEquals(2f, viewport.zoom, 0.01f)
        // Zoomed around the middle, so that stays, and the rest moves away from it.
        direct.tap(2000, 0 to 250)
        assertEquals("move 0.25 0.50", out.take().first())

        // Without spreading, two fingers only pan.
        direct.touch(DOWN, 3000, 400 to 250)
        direct.touch(DOWN, 3010, 400 to 250, 600 to 250)
        direct.touch(MOVE, 3020, 410 to 250, 610 to 250)
        direct.touch(MOVE, 3030, 510 to 250, 710 to 250)
        direct.touch(UP, 3040, 510 to 250)
        direct.touch(UP, 3050)
        assertEquals(-400f, viewport.left, 0.01f)
        assertEquals(2f, viewport.zoom, 0.01f)
        assertEquals(emptyList<String>(), out.take())
    }

    private fun touchpad(
        phase: TouchPhase,
        gesture: TouchpadGesture?,
        at: Pair<Int, Int> = 500 to 250,
        scrolled: Pair<Int, Int> = 0 to 0,
        scale: Float = 0f,
        time: Long = 0,
    ) = touchpad.onTouch(
        phase,
        time,
        gesture,
        Finger(at.first.toFloat(), at.second.toFloat()),
        Finger(scrolled.first.toFloat(), scrolled.second.toFloat()),
        scale,
    )

    @Test
    fun `two fingers on a hardware touchpad scroll without a click`() {
        assertTrue(touchpad(DOWN, SCROLL))
        // Android reports the distance against the movement of the fingers.
        assertTrue(touchpad(MOVE, SCROLL, at = 500 to 290, scrolled = 0 to -40))
        assertTrue(touchpad(MOVE, SCROLL, at = 540 to 290, scrolled = -40 to 0))
        // The gesture lasts until the fingers leave, and some touchpads give only positions.
        assertTrue(touchpad(MOVE, null, at = 540 to 310))
        assertTrue(touchpad(MOVE, SCROLL, at = 540 to 310))
        assertTrue(touchpad(UP, SCROLL, at = 540 to 310))
        assertEquals(
            listOf("scroll 0.00 2.22", "scroll -2.22 0.00", "scroll 0.00 1.11"),
            out.take().map { it.replace("-0.00", "0.00") },
        )
    }

    @Test
    fun `a hardware touchpad clicks and drags again after a gesture`() {
        for (end in listOf(UP, CANCEL)) {
            touchpad(DOWN, SCROLL)
            touchpad(end, SCROLL)
            assertFalse(touchpad(DOWN, null))
            assertFalse(touchpad(MOVE, null, at = 600 to 250))
        }
        // The end of a gesture can get lost, as when the connection drops.
        touchpad(DOWN, SCROLL)
        assertFalse(touchpad(DOWN, null))
        assertEquals(emptyList<String>(), out.take())
    }

    @Test
    fun `a pinch on a hardware touchpad zooms around the pointer`() {
        pointer.moveTo(0.25f, 0.5f)
        out.take()
        touchpad(DOWN, PINCH, scale = 1f)
        touchpad(MOVE, PINCH, at = 150 to 250, scale = 2f)
        assertEquals(2f, viewport.zoom, 0.01f)
        assertEquals(250f, viewport.left + pointer.x * viewport.width, 0.01f)
        touchpad(MOVE, PINCH, at = 150 to 250, scale = 0f)
        touchpad(UP, PINCH)
        assertEquals(2f, viewport.zoom, 0.01f)
        assertEquals(1, zooms)
        assertEquals(emptyList<String>(), out.take())
    }

    /** Runs one tick, and returns how far up the wheel turned. */
    private fun tick(): Float {
        scheduled.removeAt(0)()
        return out.take().single().substringAfterLast(' ').toFloat()
    }

    private fun assertCoasts(first: Float) {
        val ticks = mutableListOf<Float>()
        while (scheduled.isNotEmpty()) ticks += tick()
        assertEquals(first, ticks.first(), 0.01f)
        assertEquals(first * 0.88f, ticks[1], 0.01f)
        assertTrue("$ticks", ticks.zipWithNext().all { (before, after) -> after <= before })
        assertEquals(0.03f, ticks.last(), 0.01f)
        assertTrue("${ticks.size}", ticks.size <= 75)
    }

    /** Three fingers move down by [step] dp every 10 ms, and leave one after the other after [pause]. */
    private fun TouchGestures.flick(time: Long, step: Int, pause: Long = 5) {
        fun row(y: Int) = arrayOf(100 to y, 200 to y, 300 to y)
        for (count in 1..3) touch(DOWN, time, *row(100).take(count).toTypedArray())
        touch(MOVE, time + 10, *row(110))
        for (count in 1..5) touch(MOVE, time + 10 + 10 * count, *row(110 + step * count))
        val end = time + 60 + pause
        for (count in 2 downTo 0) touch(UP, end + 10 * (2 - count), *row(110 + step * 5).take(count).toTypedArray())
    }

    @Test
    fun `a flick of three fingers goes on scrolling and slows to a stop`() {
        for (gestures in listOf(trackpad, direct)) {
            gestures.flick(0, step = 18)
            out.take()
            // One notch every 10 ms.
            assertCoasts(first = 1.6f)
        }
    }

    @Test
    fun `fingers that rest before they leave, or move slowly, scroll no further`() {
        for (gestures in listOf(trackpad, direct)) {
            gestures.flick(0, step = 18, pause = 130)
            assertTrue(scheduled.isEmpty())
            gestures.flick(1000, step = 1)
            assertTrue(scheduled.isEmpty())
        }
        // Fingers that rest still tremble.
        trackpad.touch(DOWN, 2000, 100 to 100)
        trackpad.touch(DOWN, 2000, 100 to 100, 200 to 100)
        trackpad.touch(DOWN, 2000, 100 to 100, 200 to 100, 300 to 100)
        trackpad.touch(MOVE, 2010, 100 to 120, 200 to 120, 300 to 120)
        trackpad.touch(MOVE, 2020, 100 to 200, 200 to 200, 300 to 200)
        trackpad.touch(MOVE, 2150, 100 to 201, 200 to 201, 300 to 201)
        trackpad.touch(UP, 2160)
        assertTrue(scheduled.isEmpty())
    }

    @Test
    fun `a touch, a cancel and the view end the momentum at once`() {
        for (gestures in listOf(trackpad, direct)) {
            val ends = listOf<() -> Unit>(
                { gestures.touch(DOWN, 200, 500 to 250) },
                { gestures.touch(CANCEL, 200) },
                { gestures.stopMomentum() },
            )
            for (end in ends) {
                gestures.flick(0, step = 18)
                out.take()
                val coasting = scheduled.single()
                assertTrue(tick() > 0)
                assertFalse(coasting in scheduled)
                val next = scheduled.single()
                end()
                assertFalse(next in scheduled)
                assertEquals(emptyList<String>(), out.take())
                gestures.touch(CANCEL, 300)
            }
        }
    }

    @Test
    fun `a flick on a hardware touchpad goes on until the next event`() {
        fun flick(pause: Long = 5) {
            touchpad(DOWN, SCROLL, time = 0)
            for (time in 10L..50L step 10) touchpad(MOVE, SCROLL, scrolled = 0 to -18, time = time)
            touchpad(UP, SCROLL, time = 50 + pause)
            out.take()
        }
        flick()
        assertCoasts(first = 1.6f)

        flick(pause = 130)
        assertTrue(scheduled.isEmpty())

        for ((phase, gesture) in listOf(DOWN to SCROLL, DOWN to null, MOVE to null, CANCEL to null)) {
            flick()
            assertTrue(tick() > 0)
            touchpad(phase, gesture, time = 100)
            assertTrue(scheduled.isEmpty())
        }
        assertEquals(emptyList<String>(), out.take())
    }

    @Test
    fun `the picture fits the view and never leaves it`() {
        val viewport = Viewport().apply { resize(400f, 800f, 1920, 1080) }
        assertEquals(400f, viewport.width, 0.01f)
        assertEquals(225f, viewport.height, 0.01f)
        assertEquals(287.5f, viewport.top, 0.01f)
        assertEquals(0.5f, viewport.remoteY(400f), 0.001f)

        viewport.pinch(100f, 200f, 400f, 0f, 0f)
        assertEquals(5f, viewport.zoom)
        viewport.pinch(1f, 0f, 0f, 9999f, 9999f)
        assertEquals(0f, viewport.left)
        assertEquals(0f, viewport.top)
        viewport.pinch(0.01f, 0f, 0f, 0f, 0f)
        assertEquals(287.5f, viewport.top, 0.01f)
    }

    @Test
    fun `the keyboard leaves the zoom and the middle of the picture alone`() {
        viewport.pinch(3f, 400f, 200f, 0f, 0f)
        val (x, y) = viewport.remoteX(500f) to viewport.remoteY(250f)
        viewport.resize(1000f, 300f, 2000, 1000)
        assertEquals(3f, viewport.zoom)
        assertEquals(x, viewport.remoteX(500f), 0.001f)
        assertEquals(y, viewport.remoteY(150f), 0.001f)
        viewport.resize(1000f, 500f, 2000, 1000)
        assertEquals(3f, viewport.zoom)
        assertEquals(x, viewport.remoteX(500f), 0.001f)

        viewport.resize(1000f, 500f, 1920, 1080)
        assertEquals(1f, viewport.zoom)
        assertEquals(0f, viewport.top, 0.01f)
    }

    @Test
    fun `the picture stays while the pointer is in view`() {
        assertFalse(viewport.followPointer(1f, 1f))
        assertEquals(0f, viewport.left)

        // Shows the middle half of the display, from 0.25 to 0.75.
        viewport.pinch(2f, 500f, 250f, 0f, 0f)
        assertFalse(viewport.followPointer(0.5f, 0.5f))
        assertFalse(viewport.followPointer(0.73f, 0.72f))
        assertEquals(-500f, viewport.left, 0.01f)
        assertEquals(-250f, viewport.top, 0.01f)
    }

    @Test
    fun `the zoomed picture follows the pointer up to the edges of the display`() {
        viewport.pinch(2f, 500f, 250f, 0f, 0f)
        assertTrue(viewport.followPointer(0.8f, 0.5f))
        assertEquals(-624f, viewport.left, 0.01f)
        assertEquals(-250f, viewport.top, 0.01f)
        assertTrue(viewport.followPointer(0.2f, 0.5f))
        assertEquals(-376f, viewport.left, 0.01f)
        assertTrue(viewport.followPointer(0.5f, 0.8f))
        assertEquals(-324f, viewport.top, 0.01f)
        assertTrue(viewport.followPointer(0.5f, 0.2f))
        assertEquals(-176f, viewport.top, 0.01f)

        assertTrue(viewport.followPointer(1f, 1f))
        assertEquals(-1000f, viewport.left, 0.01f)
        assertEquals(-500f, viewport.top, 0.01f)
        assertFalse(viewport.followPointer(1f, 1f))
        assertTrue(viewport.followPointer(0f, 0f))
        assertEquals(0f, viewport.left, 0.01f)
        assertEquals(0f, viewport.top, 0.01f)
    }
}
