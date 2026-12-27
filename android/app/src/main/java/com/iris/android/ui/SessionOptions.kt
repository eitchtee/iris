package com.iris.android.ui

import android.Manifest
import android.annotation.SuppressLint
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import com.iris.android.core.Capabilities
import com.iris.android.core.HostAction
import com.iris.android.data.AUTO_FPS
import com.iris.android.data.FollowMode
import com.iris.android.data.MediaTransportPref
import com.iris.android.data.StreamQuality
import com.iris.android.data.TARGET_FPS
import com.iris.android.data.TouchMode
import com.iris.android.data.VideoCodecPref
import com.iris.android.session.SessionController
import com.iris.android.session.SessionState
import kotlin.math.roundToInt

/** Everything but game mode, view-only mode, the microphone and the privacy screen is kept for the next session with the host. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun SessionOptions(
    session: SessionController,
    state: SessionState,
    touchMode: TouchMode,
    onScreenshot: () -> Unit,
    onRecord: () -> Unit,
    onDismiss: () -> Unit,
) = ModalBottomSheet(
    onDismissRequest = onDismiss,
    sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
    containerColor = Palette.Surface,
) {
    val prefs = state.prefs
    val meta = if (session.isMac) "Cmd" else "Win"
    Column(
        Modifier.verticalScroll(rememberScrollState()).padding(horizontal = 20.dp).navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        streamDetails(state)?.let { 
            Text(it, Modifier.padding(bottom = 10.dp), Palette.Muted, style = MaterialTheme.typography.bodyMedium)
        }
        Row(Modifier.padding(bottom = 6.dp), Arrangement.spacedBy(8.dp)) {
            OutlinedButton({ onDismiss(); onScreenshot() }, Modifier.weight(1f)) { Text("Screenshot") }
            OutlinedButton({ onDismiss(); onRecord() }, Modifier.weight(1f)) {
                Text(if (state.recording) "Stop recording" else "Record")
            }
        }
        Choice("Video codec", VideoCodecPref.entries, prefs.videoCodec, VideoCodecPref::label, {
            it != VideoCodecPref.HEVC || state.has(Capabilities.HEVC)
        }) { session.change { old -> old.copy(videoCodec = it) } }
        Choice("Sharpness", StreamQuality.entries, prefs.streamQuality, StreamQuality::label, {
            state.has(Capabilities.STREAM_QUALITY)
        }) { session.change { old -> old.copy(streamQuality = it) } }
        if (state.has(Capabilities.TARGET_FPS)) {
            Choice("Frame rate", TARGET_FPS, prefs.targetFps, { if (it == AUTO_FPS) "Auto" else "$it" }) {
                session.change { old -> old.copy(targetFps = it) }
            }
        }
        if (state.has(Capabilities.MATCH_RESOLUTION)) {
            Option("Match screen resolution", prefs.matchResolution) {
                session.change { old -> old.copy(matchResolution = it) }
            }
        }
        Choice("Transport", MediaTransportPref.entries, prefs.mediaTransport, MediaTransportPref::label, {
            state.has(Capabilities.QUIC_MEDIA)
        }) { session.change { old -> old.copy(mediaTransport = it) } }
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
        if (state.has(Capabilities.GAMEPAD)) {
            Percent("Gamepad opacity", prefs.virtualGamepadOpacity, 0.2f..0.85f) {
                session.change { old -> old.copy(virtualGamepadOpacity = it) }
            }
            Percent("Gamepad size", prefs.virtualGamepadScale, 0.75f..1.35f) {
                session.change { old -> old.copy(virtualGamepadScale = it) }
            }
        }
        if (state.displays.size > 1) {
            Choice("Follow", FollowMode.entries, prefs.followMode, FollowMode::label, {
                state.has(Capabilities.AUTO_FOLLOW)
            }) { session.change { old -> old.copy(followMode = it) } }
        }
        Option("Show statistics", prefs.showStats) { session.change { old -> old.copy(showStats = it) } }
        Option("View-only mode", state.viewOnly, onChange = session::changeViewOnly)
        Option("Game mode", state.gameMode, state.has(Capabilities.GAME_MODE) && !state.viewOnly, session::changeGameMode)
        Option("Start game mode with games", prefs.autoGameMode, state.has(Capabilities.GAME_MODE)) {
            session.change { old -> old.copy(autoGameMode = it) }
        }
        Option("Swap Ctrl and $meta", prefs.swapCtrlMeta) {
            session.change { old -> old.copy(swapCtrlMeta = it) }
        }
        Option("Show the host's cursor", prefs.showHostCursor, state.has(Capabilities.HOST_CURSOR)) {
            session.change { old -> old.copy(showHostCursor = it) }
        }
        Option("Share the clipboard", prefs.shareClipboard, state.has(Capabilities.CLIPBOARD)) {
            session.change { old -> old.copy(shareClipboard = it) }
        }
        if (state.has(Capabilities.MIC)) Microphone(session, state)
        Option("Mute here", prefs.audioMuted) { session.change { old -> old.copy(audioMuted = it) } }
        Option("Mute the host's speakers", prefs.hostAudioMuted, state.has(Capabilities.HOST_AUDIO_MUTE)) {
            session.change { old -> old.copy(hostAudioMuted = it) }
        }
        Option("Keep this device awake", prefs.keepClientAwake) {
            session.change { old -> old.copy(keepClientAwake = it) }
        }
        Option("Keep the host awake", prefs.keepHostAwake, state.has(Capabilities.KEEP_AWAKE)) {
            session.change { old -> old.copy(keepHostAwake = it) }
        }
        if (state.has(Capabilities.HOST_ACTIONS)) HostActions(session, state.hostName, onDismiss)
        if (state.has(Capabilities.PRIVACY_SCREEN)) {
            Option("Privacy screen", state.privacyScreen, onChange = session::changePrivacyScreen)
        }
        if (state.has(Capabilities.REMOTE_UNLOCK_SAS)) {
            OutlinedButton(
                onClick = {
                    session.sendCtrlAltDel()
                    onDismiss()
                },
                modifier = Modifier.fillMaxWidth().padding(vertical = 8.dp),
            ) { Text("Send Ctrl+Alt+Del") }
        }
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
    Option("Microphone", state.microphone, hasCable) {
        if (it) permission.launch(Manifest.permission.RECORD_AUDIO) else session.stopMicrophone()
    }
    if (!hasCable) {
        Text(
            "Microphone passthrough requires ${if (session.isMac) "BlackHole" else "VB-CABLE"} on the host",
            color = Palette.Muted,
            style = MaterialTheme.typography.bodySmall,
        )
    }
}

@Composable
private fun HostActions(session: SessionController, hostName: String, onDone: () -> Unit) {
    var restarting by remember { mutableStateOf(false) }
    fun run(action: HostAction) {
        session.run(action)
        onDone()
    }
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedButton({ run(HostAction.LOCK) }) { Text("Lock") }
        OutlinedButton({ run(HostAction.TASK_MANAGER) }) {
            Text(if (session.isMac) "Activity Monitor" else "Task Manager")
        }
        OutlinedButton({ restarting = true }) { Text("Restart…") }
    }
    if (restarting) {
        AlertDialog(
            onDismissRequest = { restarting = false },
            title = { Text("Restart $hostName?") },
            text = { Text("Unsaved work on it can be lost.") },
            confirmButton = {
                TextButton({ run(HostAction.RESTART) }) { Text("Restart", color = Palette.Danger) }
            },
            dismissButton = { TextButton({ restarting = false }) { Text("Cancel") } },
        )
    }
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
fun Option(name: String, on: Boolean, enabled: Boolean = true, onChange: (Boolean) -> Unit) = Row(
    Modifier.fillMaxWidth().toggleable(on, enabled, Role.Switch, onValueChange = onChange).padding(vertical = 4.dp),
    verticalAlignment = Alignment.CenterVertically,
) {
    Text(name, Modifier.weight(1f), color = if (enabled) Palette.Text else Palette.Muted)
    Switch(on, onCheckedChange = null, enabled = enabled)
}
