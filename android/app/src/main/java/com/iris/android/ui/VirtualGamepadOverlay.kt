package com.iris.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.absoluteOffset
import androidx.compose.foundation.layout.displayCutoutPadding
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.systemGestureExclusion
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.RoundRect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.PathOperation
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.iris.android.input.GamepadState
import com.iris.android.input.Gamepads
import com.iris.android.input.PadButtons
import com.iris.android.input.directions
import com.iris.android.input.stickValue
import com.iris.android.input.virtualStick

/** How the gamepad lies on the screen. [wide] has the lower controls beside the upper ones. */
data class PadLayout(val wide: Boolean, val scale: Float)

/** The size that the user [wants], or the largest one that fits below the toolbar. In dp. */
fun padLayout(width: Float, height: Float, wants: Float): PadLayout {
    val wide = width >= height || width >= WIDE_ROOM.width
    val room = if (wide) WIDE_ROOM else NARROW_ROOM
    val fits = minOf(width / room.width, (height - TOOLBAR) / room.height)
    return PadLayout(wide, wants.coerceAtMost(fits).coerceAtLeast(0.3f))
}

private val WIDE_ROOM = Size(644f, 218f)
private val NARROW_ROOM = Size(304f, 336f)
private const val TOOLBAR = 64f

/** For the sticks, the D-pad and the four buttons. */
private val CONTROL = 112.dp
private val GLASS = Palette.Glass.copy(alpha = 1f)
private val RING = Color.White.copy(alpha = 0.45f)

/** An Xbox gamepad over the remote screen, which still gets every touch beside the controls. */
@Composable
fun VirtualGamepadOverlay(gamepads: Gamepads, opacity: Float, scale: Float) {
    DisposableEffect(gamepads) {
        onDispose { gamepads.setVirtual { GamepadState() } }
    }
    BoxWithConstraints(Modifier.fillMaxSize().displayCutoutPadding().alpha(opacity)) {
        val layout = padLayout(maxWidth.value, maxHeight.value, scale)
        CompositionLocalProvider(
            LocalDensity provides Density(LocalDensity.current.density * layout.scale, fontScale = 1f),
            // Gamepads look the same everywhere.
            LocalLayoutDirection provides LayoutDirection.Ltr,
        ) {
            Box(Modifier.fillMaxSize().padding(8.dp)) {
                val bottom = Modifier.padding(bottom = if (layout.wide) 0.dp else 42.dp)
                Half(gamepads, layout.wide, left = true, Modifier.align(Alignment.BottomStart).then(bottom))
                Half(gamepads, layout.wide, left = false, Modifier.align(Alignment.BottomEnd).then(bottom))
                Row(Modifier.align(Alignment.BottomCenter), Arrangement.spacedBy(8.dp)) {
                    PadButton("View", gamepads, PadButtons.BACK, Modifier.size(44.dp, 34.dp))
                    PadButton("Guide", gamepads, PadButtons.GUIDE, Modifier.size(44.dp, 34.dp))
                    PadButton("Menu", gamepads, PadButtons.START, Modifier.size(44.dp, 34.dp))
                }
            }
        }
    }
}

/** What one hand reaches. The right half mirrors the places of the left one. */
@Composable
private fun Half(gamepads: Gamepads, wide: Boolean, left: Boolean, modifier: Modifier) {
    val width = if (wide) 232.dp else 144.dp
    fun at(x: Dp, y: Dp, size: Dp) = Modifier.absoluteOffset(if (left) x else width - x - size, y)
    val upper = at(0.dp, 46.dp, CONTROL)
    val lower = if (wide) at(120.dp, 90.dp, CONTROL) else at(0.dp, 166.dp, CONTROL)
    val thumb = when {
        wide -> at(if (left) 40.dp else 80.dp, 168.dp, 32.dp)
        else -> at(112.dp, if (left) 124.dp else 244.dp, 32.dp)
    }.size(32.dp)
    val shoulder = Modifier.size(64.dp, 38.dp)
    Box(modifier.width(width).height(if (wide) 202.dp else 278.dp)) {
        if (left) {
            Trigger("LT", at(0.dp, 0.dp, 64.dp).then(shoulder)) { held ->
                gamepads.setVirtual { it.copy(leftTrigger = if (held) 255 else 0) }
            }
            PadButton("LB", gamepads, PadButtons.LEFT_SHOULDER, at(72.dp, 0.dp, 64.dp).then(shoulder))
            Stick("Left stick", upper) { x, y -> gamepads.setVirtual { it.copy(lx = x, ly = y) } }
            PadButton("L3", gamepads, PadButtons.LEFT_THUMB, thumb)
            DPad(gamepads, lower)
        } else {
            Trigger("RT", at(0.dp, 0.dp, 64.dp).then(shoulder)) { held ->
                gamepads.setVirtual { it.copy(rightTrigger = if (held) 255 else 0) }
            }
            PadButton("RB", gamepads, PadButtons.RIGHT_SHOULDER, at(72.dp, 0.dp, 64.dp).then(shoulder))
            FaceButtons(gamepads, upper)
            Stick("Right stick", lower) { x, y -> gamepads.setVirtual { it.copy(rx = x, ry = y) } }
            PadButton("R3", gamepads, PadButtons.RIGHT_THUMB, thumb)
        }
    }
}

/** Only [mask] changes, so controls never let go of each other's buttons. */
private fun Gamepads.hold(mask: Int, held: Int) =
    setVirtual { it.copy(buttons = it.buttons and mask.inv() or held) }

/**
 * Follows every finger that went down on this control, wherever it goes, and tells where they are: from
 * the middle, in half widths. Nothing is left once they are lifted or the control goes away.
 */
private fun Modifier.fingers(key: Any, onFingers: (List<Offset>) -> Unit) = pointerInput(key) {
    try {
        awaitPointerEventScope {
            while (true) {
                val changes = awaitPointerEvent().changes
                changes.forEach { it.consume() }
                val (x, y) = size.width / 2f to size.height / 2f
                onFingers(changes.filter { it.pressed }.map { Offset(it.position.x / x - 1, it.position.y / y - 1) })
            }
        }
    } finally {
        onFingers(emptyList())
    }
}

@Composable
private fun PadButton(label: String, gamepads: Gamepads, button: Int, modifier: Modifier) =
    Trigger(label, modifier) { held -> gamepads.hold(button, if (held) button else 0) }

@Composable
private fun Trigger(label: String, modifier: Modifier, onHeld: (Boolean) -> Unit) {
    var held by remember { mutableStateOf(false) }
    Box(
        modifier
            .clip(CircleShape)
            .background(if (held) Palette.Accent else GLASS)
            .border(1.5.dp, RING, CircleShape)
            .fingers(label) { fingers ->
                if (held != fingers.isNotEmpty()) {
                    held = fingers.isNotEmpty()
                    onHeld(held)
                }
            },
        contentAlignment = Alignment.Center,
    ) { Label(label, Color.White, small = label.length > 2) }
}

@Composable
private fun Label(text: String, color: Color, small: Boolean = false) =
    Text(text, color = color, fontSize = if (small) 11.sp else 14.sp, fontWeight = FontWeight.SemiBold, maxLines = 1)

@Composable
private fun Stick(name: String, modifier: Modifier, onMove: (x: Int, y: Int) -> Unit) {
    var at by remember { mutableStateOf(Offset.Zero) }
    Box(
        modifier
            .size(CONTROL)
            .clip(CircleShape)
            .systemGestureExclusion()
            .fingers(name) { fingers ->
                val finger = fingers.firstOrNull() ?: Offset.Zero
                // The knob reaches the edge before the finger does.
                val (x, y) = virtualStick(finger.x / KNOB_WAY, finger.y / KNOB_WAY)
                at = Offset(x, y)
                onMove(stickValue(x), stickValue(-y))
            }
            .drawBehind {
                val radius = size.minDimension / 2
                drawCircle(GLASS.copy(alpha = 0.75f), radius * 0.86f)
                drawCircle(RING, radius * 0.86f, style = Stroke(2.dp.toPx()))
                val knob = center + at * (radius * KNOB_WAY)
                val glow = Brush.radialGradient(listOf(Palette.Accent, Color.Transparent), knob, radius * 0.5f)
                drawCircle(glow, radius * 0.5f, knob)
                val face = Brush.radialGradient(listOf(Color(0xFFD6CCFF), Palette.Accent), knob, radius * 0.4f)
                drawCircle(face, radius * 0.38f, knob)
            }
            .semantics { contentDescription = name },
    )
}

/** Of the half width. The knob stays within its control. */
private const val KNOB_WAY = 0.6f

@Composable
private fun DPad(gamepads: Gamepads, modifier: Modifier) {
    var held by remember { mutableIntStateOf(0) }
    Box(
        modifier
            .size(CONTROL)
            .clip(CircleShape)
            .systemGestureExclusion()
            .fingers(gamepads) { fingers ->
                // Eight directions of the same size.
                held = fingers.fold(0) { all, finger -> all or directions(finger.x, finger.y, diagonal = 0.414f) }
                gamepads.hold(DPAD, held)
            }
            .drawBehind { cross(held) }
            .semantics { contentDescription = "D-pad" },
    )
}

private fun DrawScope.cross(held: Int) {
    val (half, arm) = size.minDimension * 0.46f to size.minDimension * 0.16f
    val corner = CornerRadius(6.dp.toPx())
    fun bar(x: Float, y: Float) = Path().apply {
        addRoundRect(RoundRect(Rect(center.x - x, center.y - y, center.x + x, center.y + y), corner))
    }
    val cross = Path.combine(PathOperation.Union, bar(half, arm), bar(arm, half))
    drawPath(cross, GLASS)
    for ((button, way) in ARMS) {
        val at = center + way * (half * 0.68f)
        val pressed = held and button != 0
        if (pressed) drawCircle(Palette.Accent, arm * 0.95f, at)
        // Points outwards.
        val side = Offset(-way.y, way.x)
        val arrow = Path().apply {
            val (tip, left, right) = Triple(at + way * (arm * 0.4f), at + (side - way) * (arm * 0.4f), at - (side + way) * (arm * 0.4f))
            moveTo(tip.x, tip.y)
            lineTo(left.x, left.y)
            lineTo(right.x, right.y)
            close()
        }
        drawPath(arrow, Color.White.copy(alpha = if (pressed) 1f else 0.7f))
    }
    drawPath(cross, RING, style = Stroke(1.5.dp.toPx()))
}

private val ARMS = listOf(
    PadButtons.DPAD_UP to Offset(0f, -1f),
    PadButtons.DPAD_DOWN to Offset(0f, 1f),
    PadButtons.DPAD_LEFT to Offset(-1f, 0f),
    PadButtons.DPAD_RIGHT to Offset(1f, 0f),
)
private val DPAD = ARMS.fold(0) { all, (button, _) -> all or button }

private class Face(val label: String, val button: Int, val direction: Int, val color: Color, val place: Alignment)

private val FACES = listOf(
    Face("Y", PadButtons.Y, PadButtons.DPAD_UP, Color(0xFFFACC15), Alignment.TopCenter),
    Face("A", PadButtons.A, PadButtons.DPAD_DOWN, Color(0xFF4ADE80), Alignment.BottomCenter),
    Face("X", PadButtons.X, PadButtons.DPAD_LEFT, Color(0xFF60A5FA), Alignment.CenterStart),
    Face("B", PadButtons.B, PadButtons.DPAD_RIGHT, Color(0xFFF87171), Alignment.CenterEnd),
)
private val FACE_BUTTONS = FACES.fold(0) { all, face -> all or face.button }

/** One control, so that a thumb can slide from button to button or press two. */
@Composable
private fun FaceButtons(gamepads: Gamepads, modifier: Modifier) {
    var held by remember { mutableIntStateOf(0) }
    Box(
        modifier
            .size(CONTROL)
            .clip(CircleShape)
            .systemGestureExclusion()
            .fingers(gamepads) { fingers ->
                // Two at a time only right between them, or one off its middle would press another.
                val ways = fingers.fold(0) { all, finger -> all or directions(finger.x, finger.y, diagonal = 0.7f) }
                held = FACES.filter { ways and it.direction != 0 }.fold(0) { all, face -> all or face.button }
                gamepads.hold(FACE_BUTTONS, held)
            },
    ) {
        for (face in FACES) {
            val pressed = held and face.button != 0
            Box(
                Modifier
                    .align(face.place)
                    .size(40.dp)
                    .background(if (pressed) face.color else GLASS, CircleShape)
                    .border(2.dp, face.color, CircleShape),
                contentAlignment = Alignment.Center,
            ) { Label(face.label, if (pressed) GLASS else face.color) }
        }
    }
}
