package com.iris.android.ui

import android.Manifest
import android.annotation.SuppressLint
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.DrawableRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.PrimaryTabRow
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.iris.android.R
import com.iris.android.core.Capabilities
import com.iris.android.core.HostAction
import com.iris.android.data.AUTO_BITRATE
import com.iris.android.data.AUTO_FPS
import com.iris.android.data.BITRATE_LIMITS
import com.iris.android.data.FollowMode
import com.iris.android.data.MediaTransportPref
import com.iris.android.data.StreamQuality
import com.iris.android.data.TARGET_FPS
import com.iris.android.data.TouchMode
import com.iris.android.data.VideoCodecPref
import com.iris.android.session.SessionController
import com.iris.android.session.SessionState
import kotlin.math.roundToInt

/** The groups that the session toolbar of the desktop app has menus for. */
enum class OptionsTab { HOST, VIEW, INPUT, SOUND }

/** Everything but game mode, view-only mode, the microphone and the privacy screen is kept for the next session with the host. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun SessionOptions(
    session: SessionController,
    state: SessionState,
    touchMode: TouchMode,
    tab: OptionsTab,
    onTab: (OptionsTab) -> Unit,
    onScreenshot: () -> Unit,
    onRecord: () -> Unit,
    onDismiss: () -> Unit,
) = ModalBottomSheet(
    onDismissRequest = onDismiss,
    sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
    containerColor = Palette.Surface,
) {
    // As high for every tab, so that the tabs stay where they are. A phone on its side has no room to spare.
    val height = if (LocalConfiguration.current.screenHeightDp < 600) 1f else 0.65f
    Column(Modifier.fillMaxHeight(height)) {
        PrimaryTabRow(tab.ordinal, containerColor = Color.Transparent) {
            for (choice in OptionsTab.entries) {
                val (icon, name) = when (choice) {
                    OptionsTab.HOST -> R.drawable.ic_monitor to state.hostName
                    OptionsTab.VIEW -> R.drawable.ic_sliders to "View"
                    OptionsTab.INPUT -> R.drawable.ic_keyboard to "Input"
                    OptionsTab.SOUND -> R.drawable.ic_volume to "Sound"
                }
                Tab(
                    selected = choice == tab,
                    onClick = { onTab(choice) },
                    text = { Text(name, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                    icon = { Icon(painterResource(icon), contentDescription = null) },
                    unselectedContentColor = Palette.Muted,
                )
            }
        }
        // Each tab starts at its top.
        key(tab) {
            Column(
                Modifier
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp, vertical = 12.dp)
                    .navigationBarsPadding(),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                when (tab) {
                    OptionsTab.HOST -> HostOptions(session, state, onDismiss)
                    OptionsTab.VIEW -> ViewOptions(session, state, onScreenshot, onRecord, onDismiss)
                    OptionsTab.INPUT -> InputOptions(session, state, touchMode)
                    OptionsTab.SOUND -> SoundOptions(session, state)
                }
            }
        }
    }
}

@Composable
private fun HostOptions(session: SessionController, state: SessionState, onDismiss: () -> Unit) {
    val actions = state.has(Capabilities.HOST_ACTIONS)
    val unlocks = state.has(Capabilities.REMOTE_UNLOCK_SAS)
    var restarting by remember { mutableStateOf(false) }
    fun run(action: HostAction) {
        session.run(action)
        onDismiss()
    }
    if (actions) {
        Action(R.drawable.ic_lock, "Lock") { run(HostAction.LOCK) }
        Action(R.drawable.ic_activity, if (session.isMac) "Activity Monitor" else "Task Manager") {
            run(HostAction.TASK_MANAGER)
        }
    }
    if (unlocks) {
        Action(R.drawable.ic_shield, "Send Ctrl+Alt+Del") {
            session.sendCtrlAltDel()
            onDismiss()
        }
    }
    if (actions) Action(R.drawable.ic_restart, "Restart…") { restarting = true }
    if (actions || unlocks) Divider()
    if (state.has(Capabilities.PRIVACY_SCREEN)) {
        Option(
            "Privacy screen",
            state.privacyScreen,
            detail = "Blacks out the host and blocks its mouse and keyboard",
            onChange = session::changePrivacyScreen,
        )
    }
    Option("Keep host awake", state.prefs.keepHostAwake, state.has(Capabilities.KEEP_AWAKE)) {
        session.change { old -> old.copy(keepHostAwake = it) }
    }
    if (restarting) {
        AlertDialog(
            onDismissRequest = { restarting = false },
            title = { Text("Restart ${state.hostName}?") },
            text = { Text("Unsaved work on it can be lost.") },
            confirmButton = {
                TextButton({ run(HostAction.RESTART) }) { Text("Restart", color = Palette.Danger) }
            },
            dismissButton = { TextButton({ restarting = false }) { Text("Cancel") } },
        )
    }
}

@Composable
private fun ViewOptions(
    session: SessionController,
    state: SessionState,
    onScreenshot: () -> Unit,
    onRecord: () -> Unit,
    onDismiss: () -> Unit,
) {
    val prefs = state.prefs
    Row(Modifier.padding(bottom = 6.dp), Arrangement.spacedBy(8.dp)) {
        OutlinedButton({ onDismiss(); onScreenshot() }, Modifier.weight(1f)) { Text("Screenshot", color = Palette.Text) }
        OutlinedButton({ onDismiss(); onRecord() }, Modifier.weight(1f)) {
            Text(if (state.recording) "Stop recording" else "Record", color = Palette.Text)
        }
    }
    Choice("Sharpness", StreamQuality.entries, prefs.streamQuality, StreamQuality::label, {
        state.has(Capabilities.STREAM_QUALITY)
    }) { session.change { old -> old.copy(streamQuality = it) } }
    if (state.has(Capabilities.TARGET_FPS)) {
        Choice("Frame rate", TARGET_FPS, prefs.targetFps, { if (it == AUTO_FPS) "Auto" else "$it" }) {
            session.change { old -> old.copy(targetFps = it) }
        }
    }
    if (state.has(Capabilities.BITRATE_LIMIT)) {
        Choice("Most Mbit/s", BITRATE_LIMITS, prefs.bitrateLimit, { if (it == AUTO_BITRATE) "Auto" else "$it" }) {
            session.change { old -> old.copy(bitrateLimit = it) }
        }
    }
    if (state.displays.size > 1) {
        Choice("Auto-follow", FollowMode.entries, prefs.followMode, FollowMode::label, {
            state.has(Capabilities.AUTO_FOLLOW)
        }) { session.change { old -> old.copy(followMode = it) } }
    }
    if (state.has(Capabilities.MATCH_RESOLUTION)) {
        Option("Fit host display to this screen", prefs.matchResolution) {
            session.change { old -> old.copy(matchResolution = it) }
        }
    }
    Divider()
    Choice("Video codec", VideoCodecPref.entries, prefs.videoCodec, VideoCodecPref::label, {
        it != VideoCodecPref.HEVC || state.has(Capabilities.HEVC)
    }) { session.change { old -> old.copy(videoCodec = it) } }
    Choice("Transport", MediaTransportPref.entries, prefs.mediaTransport, MediaTransportPref::label, {
        state.has(Capabilities.QUIC_MEDIA)
    }) { session.change { old -> old.copy(mediaTransport = it) } }
    Option("Statistics", prefs.showStats, detail = streamDetails(state)) {
        session.change { old -> old.copy(showStats = it) }
    }
    Divider()
    Option("Keep this screen awake", prefs.keepClientAwake) {
        session.change { old -> old.copy(keepClientAwake = it) }
    }
}

@Composable
private fun InputOptions(session: SessionController, state: SessionState, touchMode: TouchMode) {
    val prefs = state.prefs
    Option(
        "View only",
        state.viewOnly,
        detail = "The host gets no keys, touches or clicks",
        onChange = session::changeViewOnly,
    )
    Divider()
    Choice("Touch", TouchMode.entries, touchMode, TouchMode::label) {
        session.change { old -> old.copy(touchMode = it) }
    }
    Text("Pointer sensitivity: ${prefs.pointerSensitivity}×")
    Slider(
        value = prefs.pointerSensitivity,
        onValueChange = { value ->
            // The steps of the slider are not exact.
            session.change { old -> old.copy(pointerSensitivity = (value * 4).roundToInt() / 4f) }
        },
        modifier = Modifier.semantics { contentDescription = "Pointer sensitivity" },
        valueRange = 0.5f..3f,
        steps = 9,
    )
    if (prefs.pointerSensitivity != 1f) {
        Text(
            "Captures the mouse. Ctrl+Alt+Shift+G lets it go until the next click.",
            color = Palette.Muted,
            style = MaterialTheme.typography.bodySmall,
        )
    }
    Option("Show the host's own cursor", prefs.showHostCursor, state.has(Capabilities.HOST_CURSOR)) {
        session.change { old -> old.copy(showHostCursor = it) }
    }
    Divider()
    Option("Swap Ctrl and ${if (session.isMac) "Cmd" else "Win"}", prefs.swapCtrlMeta) {
        session.change { old -> old.copy(swapCtrlMeta = it) }
    }
    Option("Share clipboard", prefs.shareClipboard, state.has(Capabilities.CLIPBOARD)) {
        session.change { old -> old.copy(shareClipboard = it) }
    }
    Divider()
    val games = state.has(Capabilities.GAME_MODE)
    Option("Game mode", state.gameMode, games && !state.viewOnly, onChange = session::changeGameMode)
    Option("Automatic game mode", prefs.autoGameMode, games, "On while a game on the host holds the mouse") {
        session.change { old -> old.copy(autoGameMode = it) }
    }
    if (state.has(Capabilities.GAMEPAD)) {
        Percent("Gamepad opacity", prefs.virtualGamepadOpacity, 0.2f..0.85f) {
            session.change { old -> old.copy(virtualGamepadOpacity = it) }
        }
        Percent("Gamepad size", prefs.virtualGamepadScale, 0.75f..1.35f) {
            session.change { old -> old.copy(virtualGamepadScale = it) }
        }
    }
}

@Composable
private fun SoundOptions(session: SessionController, state: SessionState) {
    val prefs = state.prefs
    Option("Play on this device", !prefs.audioMuted) { session.change { old -> old.copy(audioMuted = !it) } }
    Option("Play on the host", !prefs.hostAudioMuted, state.has(Capabilities.HOST_AUDIO_MUTE)) {
        session.change { old -> old.copy(hostAudioMuted = !it) }
    }
    if (state.has(Capabilities.MIC)) {
        Divider()
        Microphone(session, state)
    }
}

/** Asks for the permission when it is turned on, which does nothing if there is one. */
@SuppressLint("MissingPermission")
@Composable
private fun Microphone(session: SessionController, state: SessionState) {
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) session.startMicrophone() else session.microphoneDenied()
    }
    val hasCable = state.has(Capabilities.MIC_VIRTUAL_DEVICE)
    val needs = "Microphone passthrough requires ${if (session.isMac) "BlackHole" else "VB-CABLE"} on the host"
    Option("Send microphone to host", state.microphone, hasCable, needs.takeUnless { hasCable }) {
        if (it) permission.launch(Manifest.permission.RECORD_AUDIO) else session.stopMicrophone()
    }
}

@Composable
private fun Divider() = HorizontalDivider(Modifier.padding(vertical = 6.dp))

@Composable
private fun Action(@DrawableRes icon: Int, name: String, onClick: () -> Unit) = Row(
    Modifier.fillMaxWidth().clickable(role = Role.Button, onClick = onClick).heightIn(min = 48.dp),
    Arrangement.spacedBy(14.dp),
    Alignment.CenterVertically,
) {
    Icon(painterResource(icon), contentDescription = null, Modifier.size(20.dp), Palette.Muted)
    Text(name)
}

/** Goes in steps of 5%. */
@Composable
private fun Percent(name: String, value: Float, range: ClosedFloatingPointRange<Float>, onChange: (Float) -> Unit) {
    Text("$name: ${(value * 100).roundToInt()}%")
    Slider(
        value = value,
        // The steps of the slider are not exact.
        onValueChange = { onChange((it * 20).roundToInt() / 20f) },
        modifier = Modifier.semantics { contentDescription = name },
        valueRange = range,
        steps = ((range.endInclusive - range.start) * 20).roundToInt() - 1,
    )
}

@Composable
private fun <T> Choice(
    name: String,
    choices: List<T>,
    selected: T,
    label: (T) -> String,
    enabled: (T) -> Boolean = { true },
    onSelect: (T) -> Unit,
) = Column(Modifier.padding(bottom = 6.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
    Text(name)
    Segments(choices, selected, label, enabled, onSelect)
}

@Composable
fun Option(
    name: String,
    on: Boolean,
    enabled: Boolean = true,
    detail: String? = null,
    onChange: (Boolean) -> Unit,
) = Row(
    Modifier.fillMaxWidth().toggleable(on, enabled, Role.Switch, onValueChange = onChange).heightIn(min = 48.dp),
    Arrangement.spacedBy(12.dp),
    Alignment.CenterVertically,
) {
    Column(Modifier.weight(1f)) {
        Text(name, color = if (enabled) Palette.Text else Palette.Muted)
        detail?.let { Text(it, color = Palette.Muted, style = MaterialTheme.typography.bodySmall) }
    }
    // The theme's outline is too dark for a switch that is off.
    val colors = SwitchDefaults.colors(uncheckedThumbColor = Palette.Muted, uncheckedBorderColor = Palette.Muted)
    Switch(on, onCheckedChange = null, enabled = enabled, colors = colors)
}
