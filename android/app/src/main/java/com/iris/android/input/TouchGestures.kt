package com.iris.android.input

import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max

/** Where a finger is, in dp of the view. */
data class Finger(val x: Float, val y: Float)

enum class TouchPhase { DOWN, MOVE, UP, CANCEL }

/** [fingers] are those on the screen after a finger came or left. */
class TouchFrame(val phase: TouchPhase, val time: Long, val fingers: List<Finger>)

/** Runs something later, and returns how to call that off. */
typealias Scheduler = (delayMs: Long, action: () -> Unit) -> () -> Unit

interface TouchGestures {
    fun onTouch(frame: TouchFrame)

    /** Ends what goes on after the fingers have left. */
    fun stopMomentum()
}

/** Movement up to this many dp is still a tap. */
private const val SLOP = 8f
private const val TAP_MS = 300L
private const val DOUBLE_TAP_MS = 300L
private const val LONG_PRESS_MS = 500L

/** Fingers move this far for one notch of the wheel. */
private const val DP_PER_NOTCH = 18f

private val List<Finger>.center: Finger
    get() = Finger(map { it.x }.average().toFloat(), map { it.y }.average().toFloat())

private fun distance(a: Finger, b: Finger) = hypot(a.x - b.x, a.y - b.y)

/** How far apart the first two fingers are. */
private val List<Finger>.span: Float
    get() = distance(this[0], this[1])

/** What is between the fingers stays there. */
private fun Viewport.pinchWith(from: Finger, to: Finger, fromSpan: Float, toSpan: Float) =
    pinch(toSpan / max(1f, fromSpan), from.x, from.y, to.x - from.x, to.y - from.y)

/** For fingers that are not on the picture. */
private fun Viewport.pinchAt(pointer: RemotePointer, scale: Float) =
    pinch(scale, left + pointer.x * width, top + pointer.y * height, 0f, 0f)

/** Scrolls with the fingers, and slows down smoothly once they have left. */
private class ScrollMomentum(private val out: RemoteInput, private val schedule: Scheduler) {
    /** In notches since the sample before. */
    private class Sample(val time: Long, val dx: Float, val dy: Float)

    private val samples = ArrayDeque<Sample>()
    private var cancelTick = {}

    /** The fingers start to scroll here, without having scrolled yet. */
    fun begin(time: Long) {
        stop()
        samples += Sample(time, 0f, 0f)
    }

    /** The picture follows the fingers, as on every touch screen. */
    fun scroll(from: Finger, to: Finger, time: Long) {
        val sample = Sample(time, -(to.x - from.x) / DP_PER_NOTCH, (to.y - from.y) / DP_PER_NOTCH)
        samples += sample
        while (time - samples.first().time > WINDOW_MS) samples.removeFirst()
        out.mouseScroll(sample.dx, sample.dy)
    }

    /** The last finger left. Goes on only if they were still moving. */
    fun release(time: Long) {
        val recent = samples.toList()
        stop()
        if (recent.size < 2 || time - recent.last().time > WINDOW_MS) return
        // The first one tells only when the others began. Samples can come in bursts, hence at least a tick.
        val ticks = max(TICK_MS, recent.last().time - recent.first().time) / TICK_MS.toFloat()
        val dx = recent.drop(1).sumOf { it.dx.toDouble() }.toFloat() / ticks
        val dy = recent.drop(1).sumOf { it.dy.toDouble() }.toFloat() / ticks
        if (hypot(dx, dy) >= START_SPEED) coast(dx, dy, MAX_TICKS)
    }

    fun stop() {
        cancelTick()
        cancelTick = {}
        samples.clear()
    }

    private fun coast(dx: Float, dy: Float, ticksLeft: Int) {
        if (ticksLeft == 0 || hypot(dx, dy) < STOP_SPEED) return
        cancelTick = schedule(TICK_MS) {
            out.mouseScroll(dx, dy)
            coast(dx * FRICTION, dy * FRICTION, ticksLeft - 1)
        }
    }

    private companion object {
        const val WINDOW_MS = 100L
        const val TICK_MS = 16L
        const val MAX_TICKS = 75
        const val FRICTION = 0.88f

        /** Speeds are in notches per tick. */
        const val START_SPEED = 0.16f
        const val STOP_SPEED = 0.03f
    }
}

/** The screen as the touchpad of a laptop. */
class TrackpadGestures(
    private val pointer: RemotePointer,
    private val out: RemoteInput,
    /** In dp, as the fingers. `null` without a picture to zoom, where two fingers always scroll. */
    private val viewport: Viewport?,
    schedule: Scheduler,
    /** A real touchpad, where two fingers scroll or zoom. On the screen they zoom and pan. */
    private val hardware: Boolean = false,
    private val onZoom: () -> Unit = {},
) : TouchGestures {
    private val momentum = ScrollMomentum(out, schedule)
    private var mostFingers = 0
    private var startedAt = 0L
    private var start = Finger(0f, 0f)
    private var last = Finger(0f, 0f)
    private var lastTime = 0L
    private var lastSpan = 0f
    private var moved = false
    private var zooms = false
    private var lastTapAt: Long? = null

    /** The finger came right after a tap, so moving it drags. */
    private var followsTap = false
    private var dragging = false

    override fun onTouch(frame: TouchFrame) {
        when (frame.phase) {
            TouchPhase.DOWN -> {
                momentum.stop()
                if (frame.fingers.size == 1) {
                    startedAt = frame.time
                    mostFingers = 0
                    moved = false
                    zooms = false
                    followsTap = lastTapAt?.let { frame.time - it <= DOUBLE_TAP_MS } ?: false
                    lastTapAt = null
                }
                mostFingers = max(mostFingers, frame.fingers.size)
                rebase(frame)
            }
            TouchPhase.MOVE -> move(frame)
            TouchPhase.UP -> if (frame.fingers.isEmpty()) lifted(frame.time) else rebase(frame)
            TouchPhase.CANCEL -> {
                momentum.stop()
                stopDragging()
                mostFingers = 0
            }
        }
    }

    /** The pad itself was pressed, so lifting the fingers is no tap. */
    fun pressed() {
        moved = true
        momentum.stop()
    }

    override fun stopMomentum() = momentum.stop()

    /** The middle of the fingers jumps when one comes or leaves. */
    private fun rebase(frame: TouchFrame) {
        start = frame.fingers.center
        last = start
        lastTime = frame.time
        if (frame.fingers.size == 2) lastSpan = frame.fingers.span
    }

    private fun move(frame: TouchFrame) {
        // What the fingers do that stay after others have left belongs to no gesture.
        if (frame.fingers.size != mostFingers && !dragging) return
        val now = frame.fingers.center
        val span = if (frame.fingers.size == 2) frame.fingers.span else lastSpan
        if (!moved) {
            if (max(distance(start, now), abs(span - lastSpan)) <= SLOP) return
            moved = true
            zooms = abs(span - lastSpan) > distance(start, now)
            if (followsTap && mostFingers == 1) {
                dragging = true
                out.mouseButton(Buttons.LEFT, true)
            }
            // From here on, so that the pointer doesn't leap over the tolerance.
            last = now
            lastSpan = span
            lastTime = frame.time
            momentum.begin(frame.time)
            return
        }
        when {
            mostFingers == 1 || dragging -> {
                val (dx, dy) = now.x - last.x to now.y - last.y
                val speed = hypot(dx, dy) / max(1L, frame.time - lastTime)
                // As fast on the screen whatever the zoom, and so more precise when zoomed in.
                val gain = PIXELS_PER_DP * (SLOWEST + ACCELERATION * speed).coerceAtMost(FASTEST) / (viewport?.zoom ?: 1f)
                pointer.moveBy(dx * gain, dy * gain)
            }
            mostFingers == 2 && viewport != null && !hardware -> {
                viewport.pinchWith(last, now, lastSpan, span)
                onZoom()
            }
            mostFingers == 2 && viewport != null && zooms -> {
                viewport.pinchAt(pointer, span / max(1f, lastSpan))
                onZoom()
            }
            mostFingers in 2..3 -> momentum.scroll(last, now, frame.time)
        }
        last = now
        lastSpan = span
        lastTime = frame.time
    }

    private fun lifted(time: Long) {
        if (dragging) {
            stopDragging()
        } else if (!moved && time - startedAt <= TAP_MS) {
            when (mostFingers) {
                1 -> {
                    out.click(Buttons.LEFT)
                    lastTapAt = time
                }
                2 -> out.click(Buttons.RIGHT)
                3 -> out.click(Buttons.MIDDLE)
            }
        }
        momentum.release(time)
        mostFingers = 0
    }

    private fun stopDragging() {
        if (dragging) out.mouseButton(Buttons.LEFT, false)
        dragging = false
    }

    private companion object {
        const val PIXELS_PER_DP = 2.6f

        /** Precise when slow, and across the display in one swipe when fast. Speeds are in dp per ms. */
        const val SLOWEST = 0.6f
        const val ACCELERATION = 1.2f
        const val FASTEST = 3.5f
    }
}

/** What Android 14 and later make of two fingers on a hardware touchpad. */
enum class TouchpadGesture { SCROLL, PINCH }

/** Android presses a made-up finger at the pointer for these gestures, which is no click and moves no pointer. */
class TouchpadGestures(
    private val pointer: RemotePointer,
    private val out: RemoteInput,
    /** In dp. */
    private val viewport: Viewport,
    schedule: Scheduler,
    private val onZoom: () -> Unit,
) {
    private val momentum = ScrollMomentum(out, schedule)
    private var active: TouchpadGesture? = null
    private var last = Finger(0f, 0f)

    /**
     * Returns whether the event belongs to a gesture. [scrolled] is in dp and against the movement of
     * the fingers, and [scale] is 0 when unknown. Both are since the last event.
     */
    fun onTouch(
        phase: TouchPhase,
        time: Long,
        gesture: TouchpadGesture?,
        at: Finger,
        scrolled: Finger,
        scale: Float,
    ): Boolean {
        if (phase == TouchPhase.DOWN || active == null) {
            momentum.stop()
            active = gesture
            last = at
        }
        val current = active ?: return false
        when (phase) {
            TouchPhase.MOVE -> when (current) {
                TouchpadGesture.SCROLL -> when {
                    scrolled.x != 0f || scrolled.y != 0f -> momentum.scroll(scrolled, Finger(0f, 0f), time)
                    at != last -> momentum.scroll(last, at, time)
                }
                TouchpadGesture.PINCH -> if (scale > 0) {
                    viewport.pinchAt(pointer, scale)
                    onZoom()
                }
            }
            TouchPhase.UP -> {
                active = null
                momentum.release(time)
            }
            TouchPhase.CANCEL -> {
                active = null
                momentum.stop()
            }
            TouchPhase.DOWN -> {}
        }
        last = at
        return true
    }

    fun stopMomentum() = momentum.stop()
}

/** Fingers touch what is under them. */
class DirectGestures(
    private val pointer: RemotePointer,
    private val out: RemoteInput,
    /** In dp, as the fingers. */
    private val viewport: Viewport,
    private val schedule: Scheduler,
    private val onZoom: () -> Unit,
) : TouchGestures {
    private enum class State { IDLE, PRESSED, DRAGGING, SEVERAL_FINGERS, SCROLLING, ZOOMING, DONE }

    private val momentum = ScrollMomentum(out, schedule)
    private var state = State.IDLE
    private var start = Finger(0f, 0f)
    private var last = Finger(0f, 0f)
    private var startSpan = 0f
    private var lastSpan = 0f
    private var lastTap: Pair<Finger, Long>? = null
    private var cancelLongPress = {}

    override fun onTouch(frame: TouchFrame) {
        when (frame.phase) {
            TouchPhase.DOWN -> down(frame)
            TouchPhase.MOVE -> move(frame)
            TouchPhase.UP -> up(frame)
            TouchPhase.CANCEL -> {
                momentum.stop()
                cancelLongPress()
                if (state == State.DRAGGING) out.mouseButton(Buttons.LEFT, false)
                state = State.IDLE
            }
        }
    }

    override fun stopMomentum() = momentum.stop()

    private fun down(frame: TouchFrame) {
        momentum.stop()
        if (frame.fingers.size == 1) {
            start = frame.fingers[0]
            state = State.PRESSED
            cancelLongPress = schedule(LONG_PRESS_MS) {
                if (state == State.PRESSED) {
                    state = State.DONE
                    point(start)
                    out.click(Buttons.RIGHT)
                }
            }
        } else if (state != State.DRAGGING && state != State.DONE) {
            cancelLongPress()
            // Also when they zoomed already: the third finger can land late.
            state = State.SEVERAL_FINGERS
            start = frame.fingers.center
            startSpan = frame.fingers.span
        }
    }

    private fun move(frame: TouchFrame) {
        val now = frame.fingers.center
        when (state) {
            State.PRESSED -> if (distance(start, now) > SLOP) {
                cancelLongPress()
                state = State.DRAGGING
                point(start)
                out.mouseButton(Buttons.LEFT, true)
                point(now)
            }
            State.DRAGGING -> point(frame.fingers[0])
            State.SEVERAL_FINGERS -> if (frame.fingers.size >= 2) {
                val zooms = frame.fingers.size == 2
                val stretched = if (zooms) abs(frame.fingers.span - startSpan) else 0f
                if (max(stretched, distance(start, now)) > SLOP) {
                    state = if (zooms) State.ZOOMING else State.SCROLLING
                    // The wheel turns what is under the pointer.
                    if (state == State.SCROLLING) {
                        point(start)
                        momentum.begin(frame.time)
                    }
                }
                last = now
                lastSpan = frame.fingers.span
            }
            State.SCROLLING -> if (frame.fingers.size >= 2) {
                momentum.scroll(last, now, frame.time)
                last = now
            }
            State.ZOOMING -> if (frame.fingers.size >= 2) {
                val span = frame.fingers.span
                viewport.pinchWith(last, now, lastSpan, span)
                onZoom()
                last = now
                lastSpan = span
            }
            State.IDLE, State.DONE -> {}
        }
    }

    private fun up(frame: TouchFrame) {
        if (frame.fingers.isNotEmpty()) {
            when (state) {
                // The finger that stays would make the picture jump.
                State.SEVERAL_FINGERS, State.SCROLLING, State.ZOOMING -> state = State.DONE
                State.DRAGGING -> {
                    out.mouseButton(Buttons.LEFT, false)
                    state = State.DONE
                }
                else -> {}
            }
            return
        }
        cancelLongPress()
        when (state) {
            State.PRESSED -> {
                // Fingers miss by more than hosts allow for a double click.
                val again = lastTap?.takeIf { (at, time) ->
                    frame.time - time <= DOUBLE_TAP_MS && distance(at, start) <= 3 * SLOP
                }
                val at = again?.first ?: start
                point(at)
                out.click(Buttons.LEFT)
                lastTap = at to frame.time
            }
            State.DRAGGING -> out.mouseButton(Buttons.LEFT, false)
            else -> {}
        }
        momentum.release(frame.time)
        state = State.IDLE
    }

    private fun point(at: Finger) = pointer.moveTo(viewport.remoteX(at.x), viewport.remoteY(at.y))
}
