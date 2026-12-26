package com.iris.android

import android.view.MotionEvent
import com.iris.android.input.MouseButtons
import com.iris.android.input.PalmRejection
import com.iris.android.input.RemotePointer
import com.iris.android.input.StylusInput
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class StylusTest {
    private val out = Recorder()
    private val stylus = StylusInput(RemotePointer(out), out)

    private fun stylus(x: Float, touching: Boolean = false, barrel: Boolean = false): List<String> {
        stylus.onStylus(x, 0.5f, touching, barrel)
        return out.take()
    }

    @Test
    fun `the tip points in the air and presses on the screen`() {
        assertEquals(listOf("move 0.10 0.50"), stylus(0.1f))
        assertEquals(listOf("move 0.20 0.50", "button 1 down"), stylus(0.2f, touching = true))
        // The barrel button does not change a drag.
        assertEquals(listOf("move 0.30 0.50"), stylus(0.3f, touching = true, barrel = true))
        assertEquals(listOf("move 0.30 0.50", "button 1 up"), stylus(0.3f))
    }

    @Test
    fun `the barrel button makes one right click, on the screen and in the air`() {
        assertEquals(listOf("move 0.10 0.50"), stylus(0.1f, barrel = true))
        assertEquals(listOf("move 0.10 0.50", "button 2 down"), stylus(0.1f, touching = true, barrel = true))
        assertEquals(listOf("move 0.10 0.50", "button 2 up"), stylus(0.1f, barrel = true))
        assertEquals(listOf("move 0.10 0.50"), stylus(0.1f, barrel = true))
        assertEquals(listOf("move 0.10 0.50"), stylus(0.1f))

        assertEquals(listOf("move 0.10 0.50"), stylus(0.1f, barrel = true))
        assertEquals(listOf("move 0.10 0.50", "button 2 down", "button 2 up"), stylus(0.1f))

        // Let go out of reach.
        stylus(0.1f, barrel = true)
        stylus.enter()
        assertEquals(listOf("move 0.90 0.50"), stylus(0.9f))
    }

    @Test
    fun `a stylus that is taken away lets go`() {
        stylus(0.1f, touching = true)
        stylus.cancel()
        assertEquals(listOf("button 1 up"), out.take())
    }

    @Test
    fun `palms are ignored around the stylus and until they are lifted`() {
        val palm = PalmRejection()
        assertTrue(palm.allowsFingers(0, first = true))
        palm.onStylus(100, near = true)
        // This finger was there before the stylus.
        assertFalse(palm.allowsFingers(110, first = false))
        assertFalse(palm.allowsFingers(5000, first = true))
        palm.onStylus(6000, near = false)
        assertFalse(palm.allowsFingers(6200, first = true))
        // The cooldown is over, but the palm still rests there.
        assertFalse(palm.allowsFingers(6500, first = false))
        assertTrue(palm.allowsFingers(6600, first = true))
        assertTrue(palm.allowsFingers(6610, first = false))
    }

    @Test
    fun `mouse buttons follow their state`() {
        val mouse = MouseButtons(out)
        mouse.update(MotionEvent.BUTTON_PRIMARY)
        mouse.update(MotionEvent.BUTTON_PRIMARY or MotionEvent.BUTTON_BACK)
        mouse.update(MotionEvent.BUTTON_BACK)
        mouse.update(0)
        assertEquals(listOf("button 1 down", "button 4 down", "button 1 up", "button 4 up"), out.take())
        mouse.update(MotionEvent.BUTTON_SECONDARY)
        mouse.forget()
        mouse.update(MotionEvent.BUTTON_TERTIARY)
        assertEquals(listOf("button 2 down", "button 3 down"), out.take())
    }
}
