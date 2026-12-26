package com.iris.android.data

import com.iris.android.core.json
import java.io.File
import java.nio.file.Files
import java.nio.file.StandardCopyOption.REPLACE_EXISTING
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.serialization.KSerializer
import kotlinx.serialization.Serializable
import kotlinx.serialization.builtins.ListSerializer

@Serializable
data class AppSettings(
    /** `null` until the user chooses: phones and tablets start with different ones. */
    val touchMode: TouchMode? = null,
    val checkForUpdates: Boolean = true,
)

/** A value that is kept in a JSON file. */
class JsonFile<T>(private val file: File, private val serializer: KSerializer<T>, default: T) {
    private val state = MutableStateFlow(load() ?: default)
    val value: StateFlow<T> = state

    /** Not for several threads at a time. */
    fun update(change: (T) -> T) {
        val changed = change(state.value)
        if (changed == state.value) return
        state.value = changed
        // Beside the target and then renamed, so that a crash leaves the old file.
        val temp = File(file.path + ".tmp")
        temp.outputStream().use {
            it.write(json.encodeToString(serializer, changed).toByteArray())
            it.fd.sync()
        }
        Files.move(temp.toPath(), file.toPath(), REPLACE_EXISTING)
    }

    private fun load(): T? {
        if (!file.exists()) return null
        return try {
            json.decodeFromString(serializer, file.readText())
        } catch (_: IllegalArgumentException) {
            // Kept, so that the next change can't destroy it.
            Files.move(file.toPath(), File(file.path + ".damaged").toPath(), REPLACE_EXISTING)
            null
        }
    }
}

class Store(dir: File) {
    val devices = JsonFile(File(dir, "devices.json"), ListSerializer(SavedDevice.serializer()), emptyList())
    val settings = JsonFile(File(dir, "settings.json"), AppSettings.serializer(), AppSettings())

    fun updateDevice(certSha256: String, change: (SavedDevice) -> SavedDevice) =
        devices.update { list -> list.map { if (it.certSha256 == certSha256) change(it) else it } }
}
