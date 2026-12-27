package com.iris.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.iris.android.IrisViewModel
import com.iris.android.R
import com.iris.android.session.CameraMonitor
import com.iris.android.session.CameraMonitorState
import com.iris.android.session.Phase
import kotlin.math.ceil
import kotlin.math.floor
import kotlin.math.sqrt

@Composable
fun CameraMonitorScreen(model: IrisViewModel, monitor: CameraMonitor) {
    val state by monitor.state.collectAsStateWithLifecycle()
    val cameras = state.cameras
    KeepScreenOn()
    BackHandler(onBack = model::endSession)

    Box(Modifier.fillMaxSize().background(Palette.Background)) {
        // Without its cameras, the host has not let this device in yet.
        if (state.phase != Phase.Live || cameras == null) {
            Status(model, state.phase, state.hostName)
            return@Box
        }
        Column(
            Modifier.fillMaxSize().safeDrawingPadding().padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                "Camera & Mic — ${state.hostName}",
                style = MaterialTheme.typography.titleMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Box(Modifier.weight(1f).fillMaxWidth(), contentAlignment = Alignment.Center) {
                when {
                    cameras.isEmpty() -> Hint("No webcams found on this host")
                    state.visible.isEmpty() -> Hint("All cameras are off")
                    else -> CameraGrid(state, monitor::toggleSolo)
                }
            }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                cameras.forEach { camera ->
                    FilterChip(
                        selected = camera.id !in state.off,
                        onClick = { monitor.toggleCamera(camera.id) },
                        label = { Text(camera.name, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                        leadingIcon = if (camera.id in state.off) null else ({
                            Icon(painterResource(R.drawable.ic_check), null, Modifier.size(18.dp))
                        }),
                        colors = FilterChipDefaults.filterChipColors(
                            selectedContainerColor = Palette.Card,
                            selectedLabelColor = Palette.Text,
                            selectedLeadingIconColor = Palette.Text,
                        ),
                    )
                }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                MicrophoneButton(state, monitor::toggleMicrophone, Modifier.weight(1f))
                OutlinedButton(model::endSession) { Text("Disconnect", color = Palette.Danger) }
            }
        }
    }
}

@Composable
private fun CameraGrid(state: CameraMonitorState, onTap: (String) -> Unit) = BoxWithConstraints(Modifier.fillMaxSize()) {
    val side = sqrt(state.visible.size.toFloat())
    val columns = (if (maxWidth > maxHeight) ceil(side) else floor(side)).toInt()
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        state.visible.chunked(columns).forEach { row ->
            Row(Modifier.weight(1f), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                row.forEach { camera ->
                    val label = if (state.solo == null) "Show only this camera" else "Show all cameras"
                    CameraTile(
                        camera.name,
                        state.pictures[camera.id]?.value,
                        Modifier
                            .weight(1f)
                            .fillMaxHeight()
                            .clip(RoundedCornerShape(12.dp))
                            .clickable(onClickLabel = label, role = Role.Button) { onTap(camera.id) },
                    )
                }
            }
        }
    }
}

@Composable
private fun CameraTile(name: String, picture: ImageBitmap?, modifier: Modifier) =
    Box(modifier.background(Color.Black), contentAlignment = Alignment.Center) {
        if (picture == null) {
            Hint("Waiting for the picture…")
        } else {
            // The name is below.
            Image(picture, contentDescription = null, Modifier.fillMaxSize())
        }
        Text(
            name,
            Modifier
                .align(Alignment.BottomStart)
                .padding(8.dp)
                .background(Palette.Glass, RoundedCornerShape(8.dp))
                .padding(horizontal = 8.dp, vertical = 2.dp),
            style = MaterialTheme.typography.labelMedium,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }

@Composable
private fun MicrophoneButton(state: CameraMonitorState, onClick: () -> Unit, modifier: Modifier) {
    val (text, color) = when {
        !state.listening -> "Host Mic: muted" to Palette.Muted
        state.heardAt == null -> "Host Mic: no sound yet" to Palette.Warning
        else -> "Host Mic: live" to Palette.Online
    }
    val colors = ButtonDefaults.buttonColors(containerColor = Palette.Card, contentColor = Palette.Text)
    Button(onClick, modifier, colors = colors) {
        Icon(painterResource(R.drawable.ic_mic), null)
        Text(text, Modifier.padding(horizontal = 8.dp), maxLines = 1)
        Box(Modifier.size(8.dp).background(color, CircleShape))
    }
}

@Composable
private fun Hint(text: String) = Text(text, color = Palette.Muted, textAlign = TextAlign.Center)

@Composable
private fun KeepScreenOn() {
    val view = LocalView.current
    DisposableEffect(view) {
        view.keepScreenOn = true
        onDispose { view.keepScreenOn = false }
    }
}
