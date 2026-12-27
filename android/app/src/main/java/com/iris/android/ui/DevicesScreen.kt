package com.iris.android.ui

import android.content.ClipData
import android.widget.Toast
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyGridScope
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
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
import androidx.compose.material3.Surface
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
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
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

private enum class Tab(val label: String) { SAVED("Saved"), NEARBY("Nearby") }

@Composable
fun DevicesScreen(model: IrisViewModel, onUpdate: () -> Unit) {
    val devices by model.devices.collectAsStateWithLifecycle()
    val nearby by model.nearby.collectAsStateWithLifecycle()
    val update by model.updater.state.collectAsStateWithLifecycle()
    var tab by rememberSaveable { mutableStateOf(Tab.SAVED) }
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
        Segments(Tab.entries, tab, Tab::label) { tab = it }
        val online = nearby.map { it.deviceId }
        when (tab) {
            Tab.SAVED -> if (devices.isEmpty()) {
                Empty("Devices you connect to stay here.")
            } else {
                DeviceGrid {
                    items(devices, key = { it.certSha256 }) { device ->
                        DeviceCard(
                            name = device.name,
                            os = device.os,
                            address = device.address,
                            online = device.deviceId in online,
                            onClick = { model.connect(device) },
                            menu = listOfNotNull(
                                "Connect" to { model.connect(device) },
                                "Rename" to { renaming = device },
                                "Copy address" to { copy(device.address) },
                                "Camera & Mic" to { model.monitor(device) },
                                if (device.macAddresses.isEmpty()) null else "Wake (WoL)" to { wake(device) },
                                "Remove" to { model.remove(device) },
                            ),
                        )
                    }
                }
            }
            Tab.NEARBY -> if (nearby.isEmpty()) {
                Empty("No devices are sharing on this network.")
            } else {
                DeviceGrid {
                    items(nearby, key = { it.deviceId }) { host ->
                        DeviceCard(
                            name = host.name,
                            os = host.os,
                            address = host.address,
                            online = true,
                            onClick = { model.connect(host) },
                            menu = listOf(
                                "Connect" to { model.connect(host) },
                                "Copy address" to { copy(host.address) },
                            ),
                        )
                    }
                }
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
            placeholder = { Text("IP address or host:port", maxLines = 1, overflow = TextOverflow.Ellipsis) },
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

@Composable
private fun DeviceGrid(content: LazyGridScope.() -> Unit) = BoxWithConstraints {
    LazyVerticalGrid(
        columns = GridCells.Fixed((maxWidth / 220.dp).toInt().coerceIn(1, 4)),
        contentPadding = PaddingValues(bottom = 16.dp),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        content = content,
    )
}

@Composable
private fun Empty(text: String) = Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
    Text(text, color = Palette.Muted, textAlign = TextAlign.Center)
}

@Composable
private fun DeviceCard(
    name: String,
    os: HostOs?,
    address: String,
    online: Boolean,
    onClick: () -> Unit,
    menu: List<Pair<String, () -> Unit>>,
) = Card(
    onClick = onClick,
    shape = RoundedCornerShape(18.dp),
    colors = CardDefaults.cardColors(containerColor = tint(os)),
    border = BorderStroke(1.dp, Palette.Border),
) {
    Row(Modifier.padding(start = 16.dp, top = 8.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(painterResource(R.drawable.ic_monitor), null, tint = Palette.Text)
        os?.let { Text(it.label, Modifier.padding(start = 10.dp), color = Palette.Muted) }
        Spacer(Modifier.weight(1f))
        if (online) {
            Surface(
                Modifier.size(8.dp).semantics { contentDescription = "Online" },
                shape = CircleShape,
                color = Palette.Online,
                content = {},
            )
        }
        OverflowMenu(name, menu)
    }
    Column(Modifier.padding(start = 16.dp, top = 12.dp, end = 16.dp, bottom = 16.dp)) {
        Text(name, style = MaterialTheme.typography.titleMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
        Text(
            address,
            color = Palette.Muted,
            style = MaterialTheme.typography.bodyMedium,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun OverflowMenu(name: String, items: List<Pair<String, () -> Unit>>) = Box {
    var open by remember { mutableStateOf(false) }
    IconButton(onClick = { open = true }) {
        Icon(painterResource(R.drawable.ic_more), "Options for $name", tint = Palette.Muted)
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
