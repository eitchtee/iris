package com.iris.android.ui

import android.content.ClipData
import android.widget.Toast
import androidx.annotation.DrawableRes
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.GridItemSpan
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.SuggestionChip
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.iris.android.IrisViewModel
import com.iris.android.R
import com.iris.android.data.HostOs
import com.iris.android.data.SavedDevice
import com.iris.android.data.wake
import java.io.IOException
import kotlinx.coroutines.launch

@Composable
fun DevicesScreen(model: IrisViewModel, onUpdate: () -> Unit) {
    val devices by model.devices.collectAsStateWithLifecycle()
    val nearby by model.nearby.collectAsStateWithLifecycle()
    val update by model.updater.state.collectAsStateWithLifecycle()
    var renaming by remember { mutableStateOf<SavedDevice?>(null) }
    val copy = rememberCopy()
    val wake = rememberWake()

    Column(
        Modifier.fillMaxSize().imePadding().padding(horizontal = 16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        ConnectBar(model::connect)
        update.release?.let {
            SuggestionChip(onUpdate, { Text("Update v${it.version} available") }, shape = CircleShape)
        }
        val online = nearby.map { it.deviceId }
        val known = devices.map { it.deviceId }
        val others = nearby.filter { it.deviceId !in known }
        if (devices.isEmpty() && others.isEmpty()) {
            NoDevices()
            return@Column
        }
        LazyVerticalGrid(
            columns = GridCells.Adaptive(160.dp),
            contentPadding = PaddingValues(bottom = 16.dp),
            horizontalArrangement = Arrangement.spacedBy(12.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            items(devices, key = { it.certSha256 }) { device ->
                DeviceCard(
                    name = device.name,
                    os = device.os,
                    address = device.address,
                    online = device.deviceId in online,
                    onClick = { model.connect(device) },
                    menu = listOf(
                        "Rename" to { renaming = device },
                        "Copy address" to { copy(device.address) },
                        "Remove" to { model.remove(device) },
                    ),
                    actions = {
                        CardAction(R.drawable.ic_remote, "Remote", device.name) { model.control(device) }
                        CardAction(R.drawable.ic_video, "Camera & Mic", device.name) { model.monitor(device) }
                        if (device.macAddresses.isNotEmpty()) {
                            CardAction(R.drawable.ic_power, "Wake (WoL)", device.name) { wake(device) }
                        }
                    },
                )
            }
            if (others.isNotEmpty()) {
                item(key = "nearby", span = { GridItemSpan(maxLineSpan) }) {
                    Text("Nearby", Modifier.padding(top = 8.dp), style = MaterialTheme.typography.titleMedium)
                }
            }
            items(others, key = { it.deviceId }) { host ->
                DeviceCard(
                    name = host.name,
                    os = host.os,
                    address = host.address,
                    online = true,
                    onClick = { model.connect(host) },
                    menu = listOf("Copy address" to { copy(host.address) }),
                )
            }
        }
    }
    renaming?.let { device ->
        RenameDialog(device.name, onDismiss = { renaming = null }) {
            model.rename(device, it)
            renaming = null
        }
    }
}

@Composable
private fun ConnectBar(connect: (String) -> Boolean) {
    var address by rememberSaveable { mutableStateOf("") }
    var invalid by rememberSaveable { mutableStateOf(false) }
    val submit = { invalid = !connect(address) }
    Row(
        Modifier.fillMaxWidth().padding(top = 16.dp),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        OutlinedTextField(
            value = address,
            onValueChange = {
                address = it
                invalid = false
            },
            modifier = Modifier.weight(1f),
            placeholder = { Text("Address or Tailscale name", maxLines = 1, overflow = TextOverflow.Ellipsis) },
            isError = invalid,
            supportingText = if (invalid) ({ Text("Enter a name or an IP address") }) else null,
            singleLine = true,
            shape = RoundedCornerShape(14.dp),
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, imeAction = ImeAction.Go),
            keyboardActions = KeyboardActions(onGo = { submit() }),
        )
        Button(submit, Modifier.height(56.dp), enabled = address.isNotBlank(), shape = RoundedCornerShape(14.dp)) {
            Text("Connect")
        }
    }
}

/** What to do without any device. */
@Composable
private fun NoDevices() = Column(
    Modifier.fillMaxSize().padding(horizontal = 16.dp).verticalScroll(rememberScrollState()),
    horizontalAlignment = Alignment.CenterHorizontally,
    verticalArrangement = Arrangement.spacedBy(8.dp, Alignment.CenterVertically),
) {
    Icon(painterResource(R.drawable.ic_monitor), null, Modifier.size(44.dp), tint = Palette.BorderStrong)
    Text("No devices yet", Modifier.padding(top = 8.dp), style = MaterialTheme.typography.titleMedium)
    Text(
        "Open Iris on a computer and start sharing there. If it is on this network, it appears here by itself. " +
            "Otherwise, type its address above.",
        Modifier.widthIn(max = 380.dp),
        color = Palette.Muted,
        textAlign = TextAlign.Center,
    )
}

@Composable
private fun DeviceCard(
    name: String,
    os: HostOs?,
    address: String,
    online: Boolean,
    onClick: () -> Unit,
    menu: List<Pair<String, () -> Unit>>,
    actions: (@Composable RowScope.() -> Unit)? = null,
) = Card(
    onClick = onClick,
    shape = RoundedCornerShape(18.dp),
    colors = CardDefaults.cardColors(containerColor = Palette.Surface),
    border = BorderStroke(1.dp, Palette.Border),
) {
    // Lit like the screen of a device that is on. Others may still answer, so nothing says that they are off.
    val screen = Modifier.fillMaxWidth().padding(6.dp).height(108.dp).clip(RoundedCornerShape(12.dp))
    Box(if (online) screen.background(glow(os)) else screen.background(Palette.Background)) {
        val logo = when (os) {
            HostOs.MACOS -> R.drawable.ic_os_apple
            HostOs.WINDOWS -> R.drawable.ic_os_windows
            null -> R.drawable.ic_monitor
        }
        Icon(
            painterResource(logo),
            os?.label,
            Modifier.align(Alignment.Center).size(36.dp),
            tint = if (online) Palette.Text else Palette.BorderStrong,
        )
        if (online) {
            Row(
                Modifier
                    .padding(8.dp)
                    .background(Color.Black.copy(alpha = 0.35f), CircleShape)
                    .padding(horizontal = 8.dp, vertical = 3.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Box(Modifier.size(6.dp).background(Palette.Online, CircleShape))
                Text("Online", style = MaterialTheme.typography.labelSmall)
            }
        }
        Box(Modifier.align(Alignment.TopEnd)) { OverflowMenu(name, menu) }
    }
    val bottom = if (actions == null) 14.dp else 0.dp
    Column(Modifier.padding(start = 14.dp, top = 4.dp, end = 14.dp, bottom = bottom)) {
        Text(name, style = MaterialTheme.typography.titleMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
        Text(
            address,
            color = Palette.Muted,
            style = MaterialTheme.typography.bodySmall,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
    actions?.let { Row(Modifier.padding(horizontal = 4.dp), content = it) }
}

@Composable
private fun CardAction(@DrawableRes icon: Int, label: String, device: String, onClick: () -> Unit) =
    IconButton(onClick) { Icon(painterResource(icon), "$label, $device", Modifier.size(20.dp), tint = Palette.Muted) }

@Composable
private fun OverflowMenu(name: String, items: List<Pair<String, () -> Unit>>) = Box {
    var open by remember { mutableStateOf(false) }
    IconButton(onClick = { open = true }) {
        Icon(painterResource(R.drawable.ic_more), "Options for $name", tint = Palette.Text)
    }
    DropdownMenu(open, onDismissRequest = { open = false }) {
        items.forEach { (label, action) ->
            DropdownMenuItem(
                text = { Text(label) },
                onClick = {
                    open = false
                    action()
                },
            )
        }
    }
}

@Composable
private fun RenameDialog(name: String, onDismiss: () -> Unit, onRename: (String) -> Unit) {
    var text by remember { mutableStateOf(name) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Rename") },
        text = { OutlinedTextField(text, { text = it }, singleLine = true) },
        confirmButton = {
            TextButton({ onRename(text) }, enabled = text.isNotBlank()) { Text("Save") }
        },
        dismissButton = { TextButton(onDismiss) { Text("Cancel") } },
    )
}

/** One of a few choices. */
@Composable
fun <T> Segments(
    choices: List<T>,
    selected: T,
    label: (T) -> String,
    enabled: (T) -> Boolean = { true },
    onSelect: (T) -> Unit,
) = SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth()) {
    choices.forEachIndexed { index, choice ->
        SegmentedButton(
            selected = choice == selected,
            onClick = { onSelect(choice) },
            shape = SegmentedButtonDefaults.itemShape(index, choices.size),
            enabled = enabled(choice),
            icon = {},
        ) { Text(label(choice), maxLines = 1) }
    }
}

@Composable
private fun rememberWake(): (SavedDevice) -> Unit {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    return { device ->
        scope.launch {
            val text = try {
                device.wake()
                "Sent Wake-on-LAN packet to ${device.name}"
            } catch (error: IOException) {
                "Could not wake ${device.name}: ${error.message}"
            }
            Toast.makeText(context, text, Toast.LENGTH_SHORT).show()
        }
    }
}

@Composable
fun rememberCopy(): (String) -> Unit {
    val clipboard = LocalClipboard.current
    val scope = rememberCoroutineScope()
    return { text -> scope.launch { clipboard.setClipEntry(ClipEntry(ClipData.newPlainText(null, text))) } }
}
