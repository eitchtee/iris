package com.iris.android.ui

import androidx.annotation.DrawableRes
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.displayCutoutPadding
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.FilledTonalIconToggleButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.IconToggleButton
import androidx.compose.material3.LocalMinimumInteractiveComponentSize
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import com.iris.android.R
import com.iris.android.core.Capabilities
import com.iris.android.core.DesktopState
import com.iris.android.core.DisplayInfo
import com.iris.android.data.TouchMode
import com.iris.android.input.FN_KEYS
import com.iris.android.input.SoftKeyboard
import com.iris.android.session.SessionState
import kotlin.math.roundToInt

/** Floats over the remote screen. It can be dragged, and settles at the top or the bottom. */
@Composable
fun SessionToolbar(
    state: SessionState,
    touchMode: TouchMode,
    keyboard: Boolean,
    onDisplay: (String) -> Unit,
    onKeyboard: () -> Unit,
    onTouchMode: (TouchMode) -> Unit,
    onGamepad: () -> Unit,
    onFiles: () -> Unit,
    onOptions: () -> Unit,
    onStopRecording: () -> Unit,
    onDisconnect: () -> Unit,
) = BoxWithConstraints(Modifier.fillMaxSize().displayCutoutPadding().padding(8.dp)) {
    var collapsed by rememberSaveable { mutableStateOf(false) }
    // From 0 to 1, so that it stays in reach when the screen turns.
    var x by rememberSaveable { mutableFloatStateOf(0.5f) }
    var y by rememberSaveable { mutableFloatStateOf(0f) }
    var size by remember { mutableStateOf(IntSize.Zero) }
    val roomX = (constraints.maxWidth - size.width).coerceAtLeast(1)
    val roomY = (constraints.maxHeight - size.height).coerceAtLeast(1)

    val files = state.has(Capabilities.FILE_TRANSFER)
    val gamepad = state.has(Capabilities.GAMEPAD)
    val density = LocalDensity.current
    // Whole pixels, or rounding up could cut into the last button.
    val room = constraints.maxWidth - with(density) { PADDING.roundToPx() } * 2
    val fullSlot = with(density) { 48.dp.roundToPx() }
    // Keyboard, touch mode, options, collapse and disconnect are always there.
    val buttons = 5 + listOf(files, gamepad, state.recording).count { it }
    val displaysFit = (buttons + state.displays.size) * fullSlot <= room
    val slots = if (state.displays.size > 1) buttons + 1 else buttons
    // Eight full buttons are wider than most phones.
    val slot = with(density) { (if (displaysFit) fullSlot else (room / slots).coerceIn(0, fullSlot)).toDp() }
    // Buttons are 40 dp wide by themselves, also where that is more than their slot.
    val fit = Modifier.widthIn(max = slot)

    Surface(
        Modifier
            .offset { IntOffset((x * roomX).roundToInt(), (y * roomY).roundToInt()) }
            .onSizeChanged { size = it }
            .pointerInput(roomX, roomY) {
                detectDragGestures(onDragEnd = { y = y.roundToInt().toFloat() }) { change, drag ->
                    change.consume()
                    x = (x + drag.x / roomX).coerceIn(0f, 1f)
                    y = (y + drag.y / roomY).coerceIn(0f, 1f)
                }
            },
        shape = CircleShape,
        color = Palette.Glass,
        border = BorderStroke(1.dp, Color.White.copy(alpha = 0.1f)),
    ) {
        if (collapsed) {
            val label = listOfNotNull("Show the toolbar", VIEW_ONLY.takeIf { state.viewOnly }, MIC_ON.takeIf { state.microphone })
                .joinToString(". ")
            Row(verticalAlignment = Alignment.CenterVertically) {
                if (state.recording) Rec(Modifier, onStopRecording)
                TextButton({ collapsed = false }, Modifier.semantics { contentDescription = label }) {
                    Text(state.hostName, color = Palette.Text)
                    if (state.viewOnly) Badge(VIEW_ONLY)
                    if (state.microphone) MicBadge()
                }
            }
            return@Surface
        }
        CompositionLocalProvider(LocalMinimumInteractiveComponentSize provides slot) {
            Row(Modifier.padding(horizontal = PADDING), verticalAlignment = Alignment.CenterVertically) {
                if (state.recording) Rec(fit, onStopRecording)
                Row(Modifier.weight(1f, fill = false).horizontalScroll(rememberScrollState()), verticalAlignment = Alignment.CenterVertically) {
                    if (state.displays.size > 1 && !displaysFit) {
                        DisplayMenu(state.displays, state.streamed, fit, onDisplay)
                    } else if (state.displays.size > 1) {
                        state.displays.forEachIndexed { index, display ->
                            IconToggleButton(
                                checked = display.id == state.streamed?.id,
                                onCheckedChange = { onDisplay(display.id) },
                                modifier = fit.semantics { contentDescription = display.name },
                                colors = toggleColors(),
                            ) { Text("${index + 1}") }
                        }
                    }
                    Toggle(R.drawable.ic_keyboard, "Keyboard", keyboard, fit, onKeyboard)
                    val direct = touchMode == TouchMode.DIRECT
                    IconButton({ onTouchMode(if (direct) TouchMode.TRACKPAD else TouchMode.DIRECT) }, fit) {
                        if (direct) {
                            Icon(painterResource(R.drawable.ic_touch), "Direct Touch. Change to Trackpad")
                        } else {
                            Icon(painterResource(R.drawable.ic_trackpad), "Trackpad. Change to Direct Touch")
                        }
                    }
                    if (gamepad) Toggle(R.drawable.ic_gamepad, "Gamepad", state.prefs.virtualGamepad, fit, onGamepad)
                    if (state.viewOnly) Badge(VIEW_ONLY)
                    if (state.microphone) MicBadge()
                    Locked(state.desktop)
                }
                if (files) {
                    IconButton(onFiles, fit) { Icon(painterResource(R.drawable.ic_folder), "Files") }
                }
                IconButton(onOptions, fit) { Icon(painterResource(R.drawable.ic_sliders), "Options") }
                IconButton({ collapsed = true }, fit) { Icon(painterResource(R.drawable.ic_collapse), "Collapse the toolbar") }
                IconButton(onDisconnect, fit) {
                    Icon(painterResource(R.drawable.ic_unplug), "Disconnect from ${state.hostName}", tint = Palette.Danger)
                }
            }
        }
    }
}

private val PADDING = 6.dp
private const val VIEW_ONLY = "View only"
private const val MIC_ON = "Microphone on"

@Composable
private fun MicBadge() = Icon(
    painterResource(R.drawable.ic_mic),
    MIC_ON,
    Modifier.padding(horizontal = 6.dp).size(18.dp),
    tint = MaterialTheme.colorScheme.primary,
)

@Composable
private fun Rec(modifier: Modifier, onStop: () -> Unit) =
    IconButton(onStop, modifier.semantics { contentDescription = "Stop recording" }) {
        Text(
            "REC",
            Modifier.background(Palette.Recording, CircleShape).padding(horizontal = 5.dp, vertical = 2.dp),
            color = Color.White,
            style = MaterialTheme.typography.labelSmall,
            maxLines = 1,
        )
    }

/** All displays in the room of one button. */
@Composable
private fun DisplayMenu(displays: List<DisplayInfo>, streamed: DisplayInfo?, modifier: Modifier, onDisplay: (String) -> Unit) = Box {
    var open by remember { mutableStateOf(false) }
    val current = displays.indexOfFirst { it.id == streamed?.id }
    IconButton({ open = true }, modifier) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(painterResource(R.drawable.ic_monitor), "Displays", Modifier.size(20.dp))
            if (current >= 0) Text("${current + 1}", color = Palette.Text, style = MaterialTheme.typography.labelLarge)
        }
    }
    DropdownMenu(open, onDismissRequest = { open = false }) {
        displays.forEachIndexed { index, display ->
            DropdownMenuItem(
                text = {
                    Text(
                        "${index + 1} · ${display.name}",
                        color = if (index == current) MaterialTheme.colorScheme.primary else Color.Unspecified,
                    )
                },
                onClick = {
                    open = false
                    onDisplay(display.id)
                },
                modifier = Modifier.semantics { selected = index == current },
            )
        }
    }
}

@Composable
private fun toggleColors() = IconButtonDefaults.iconToggleButtonColors(
    contentColor = Palette.Text,
    checkedContainerColor = MaterialTheme.colorScheme.primaryContainer,
    checkedContentColor = MaterialTheme.colorScheme.onPrimaryContainer,
)

@Composable
private fun Toggle(@DrawableRes icon: Int, label: String, on: Boolean, modifier: Modifier, onClick: () -> Unit) =
    IconToggleButton(on, { onClick() }, modifier, colors = toggleColors()) { Icon(painterResource(icon), label) }

@Composable
private fun Locked(desktop: DesktopState) {
    val text = when (desktop) {
        DesktopState.LOCK_SCREEN -> "Locked"
        DesktopState.SECURE_UAC -> "UAC prompt"
        else -> return
    }
    Badge(text)
}

@Composable
private fun Badge(text: String) = Text(
    text,
    Modifier.padding(horizontal = 10.dp),
    color = Palette.Muted,
    style = MaterialTheme.typography.labelMedium,
    maxLines = 1,
)

/** Everything that is known of the stream. `null` before the host has told. */
fun streamDetails(state: SessionState): String? {
    val stats = state.stats ?: return null
    return listOfNotNull(
        "${stats.fps.roundToInt()} fps",
        "%.1f Mbps".format(stats.bitrateKbps / 1000f),
        stats.codec.label,
        state.transport.label,
        if (state.videoWidth > 0) "${state.videoWidth}×${state.videoHeight}" else null,
        if (stats.encodeMs > 0) "Enc %.1f ms".format(stats.encodeMs) else null,
        stats.rttMs?.let { "RTT ${it.roundToInt()} ms" },
    ).joinToString(" · ")
}

/** The keys that on-screen keyboards lack. */
@Composable
fun ModifierBar(
    keyboard: SoftKeyboard,
    isMac: Boolean,
    held: Set<SoftKeyboard.Modifier>,
    modifier: Modifier,
    arrows: Boolean = true,
) = Surface(
    modifier.padding(6.dp).widthIn(max = 640.dp),
    shape = RoundedCornerShape(14.dp),
    color = Palette.Glass,
) {
    val meta = if (isMac) "Cmd" else "Win"
    var fn by remember { mutableStateOf(false) }
    Row {
        // Each set of keys starts from its first one.
        key(fn) {
            Row(Modifier.weight(1f, fill = false).horizontalScroll(rememberScrollState()), Arrangement.spacedBy(2.dp)) {
                if (!fn) Keys(listOf("Esc" to 0xFF1B, "Tab" to 0xFF09), keyboard)
                for ((label, key) in listOf(
                    "Ctrl" to SoftKeyboard.Modifier.CTRL,
                    "Alt" to SoftKeyboard.Modifier.ALT,
                    meta to SoftKeyboard.Modifier.META,
                    "Shift" to SoftKeyboard.Modifier.SHIFT,
                )) {
                    BarToggle(label, key in held) { keyboard.toggle(key) }
                }
                Keys(if (fn) FN_KEYS else DELETE_KEY, keyboard)
                if (arrows && !fn) Keys(ARROW_KEYS, keyboard)
            }
        }
        // Outside of what scrolls, to stay in reach.
        BarToggle("Fn", fn) { fn = !fn }
    }
}

private val DELETE_KEY = listOf("Del" to 0xFFFF)
private val ARROW_KEYS = listOf("←" to 0xFF51, "↑" to 0xFF52, "↓" to 0xFF54, "→" to 0xFF53)

@Composable
private fun BarToggle(label: String, on: Boolean, onClick: () -> Unit) = FilledTonalIconToggleButton(
    checked = on,
    onCheckedChange = { onClick() },
    shape = RoundedCornerShape(10.dp),
    colors = toggleColors(),
) { Text(label, style = MaterialTheme.typography.labelLarge, maxLines = 1) }

@Composable
private fun Keys(keys: List<Pair<String, Int>>, keyboard: SoftKeyboard) {
    for ((label, keySym) in keys) {
        TextButton(
            onClick = { keyboard.press(keySym) },
            modifier = Modifier.widthIn(min = 42.dp),
            contentPadding = PaddingValues(horizontal = 4.dp),
        ) { Text(label, color = Palette.Text, maxLines = 1) }
    }
}
