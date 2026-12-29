package com.iris.android

import android.app.Application
import android.os.Build
import android.provider.Settings
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.iris.android.core.Capabilities
import com.iris.android.core.IrisCore
import com.iris.android.core.SessionEvent
import com.iris.android.data.HostOs
import com.iris.android.data.HostSessionPrefs
import com.iris.android.data.NearbyHost
import com.iris.android.data.SavedDevice
import com.iris.android.data.Store
import com.iris.android.data.TouchMode
import com.iris.android.data.Updater
import com.iris.android.data.candidates
import com.iris.android.data.nearbyHosts
import com.iris.android.data.parseMac
import com.iris.android.data.resolveTyped
import com.iris.android.data.withConnected
import com.iris.android.session.CameraMonitor
import com.iris.android.session.RemoteControl
import com.iris.android.session.SessionController
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.stateIn

class IrisViewModel(application: Application) : AndroidViewModel(application) {
    private val store = Store(application.filesDir)

    val deviceId: String = IrisCore.initIdentity(application.filesDir.path)
    val devices: StateFlow<List<SavedDevice>> = store.devices.value
    val settings = store.settings.value
    val updater = Updater(application, viewModelScope)

    /** Looked for only while the screen shows. */
    val nearby: StateFlow<List<NearbyHost>> = nearbyHosts(application, deviceId)
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), emptyList())

    private val mutableSession = MutableStateFlow<SessionController?>(null)
    val session: StateFlow<SessionController?> = mutableSession

    /** Never at the same time as a [session], because the core has one connection. */
    private val mutableMonitor = MutableStateFlow<CameraMonitor?>(null)
    val monitor: StateFlow<CameraMonitor?> = mutableMonitor

    /** Never at the same time as the others either. */
    private val mutableRemote = MutableStateFlow<RemoteControl?>(null)
    val remote: StateFlow<RemoteControl?> = mutableRemote

    init {
        if (settings.value.checkForUpdates) updater.check(quiet = true)
    }

    /** Returns whether it is an address at all. */
    fun connect(input: String): Boolean {
        val address = IrisCore.normalizeAddress(input) ?: return false
        val (saved, addresses) = resolveTyped(address, ':' in input, devices.value, nearby.value)
        // A saved host has to show the certificate that it had.
        start(addresses, saved, saved?.name ?: input.trim())
        return true
    }

    fun connect(device: SavedDevice) = start(device.candidates(nearby.value), device, device.name)

    fun connect(host: NearbyHost) {
        val saved = devices.value.find { it.deviceId == host.deviceId }
        if (saved != null) connect(saved) else start(listOf(host.address), null, host.name)
    }

    /** Shows the cameras of the host and plays its microphone. */
    fun monitor(device: SavedDevice) {
        endSession()
        mutableMonitor.value =
            CameraMonitor(device.candidates(nearby.value), device.name, device.certSha256, deviceName())
    }

    /** Points and types on the host without showing its screen. */
    fun control(device: SavedDevice) {
        endSession()
        mutableRemote.value = RemoteControl(
            device.candidates(nearby.value),
            device.name,
            device.certSha256,
            deviceName(),
            isMac = device.os == HostOs.MACOS,
            sensitivity = device.prefs.pointerSensitivity,
        )
    }

    private fun start(addresses: List<String>, saved: SavedDevice?, name: String) {
        endSession()
        val os = saved?.os ?: nearby.value.find { it.address in addresses }?.os
        var certSha256 = saved?.certSha256
        mutableSession.value = SessionController(
            context = getApplication(),
            addresses = addresses,
            hostName = name,
            pinnedCert = saved?.certSha256,
            deviceName = deviceName(),
            prefs = saved?.prefs ?: HostSessionPrefs(),
            isMac = os == HostOs.MACOS,
            onConnected = { host ->
                certSha256 = host.certSha256
                remember(host)
            },
            savePrefs = { prefs -> certSha256?.let { store.updateDevice(it) { device -> device.copy(prefs = prefs) } } },
        )
    }

    private fun remember(host: SessionEvent.Connected): HostSessionPrefs {
        val found = nearby.value.find { it.deviceId == host.deviceId }
        // Only Windows hosts can raise Ctrl+Alt+Del.
        val windows = HostOs.WINDOWS.takeIf { host.capabilities and Capabilities.REMOTE_UNLOCK_SAS != 0 }
        val device = SavedDevice(
            certSha256 = host.certSha256,
            deviceId = host.deviceId,
            name = host.name,
            os = found?.os ?: windows,
            addresses = listOf(host.address) + host.advertisedAddresses,
            macAddresses = host.macAddresses.filter { parseMac(it) != null },
        )
        store.devices.update { it.withConnected(device) }
        return devices.value.first { it.certSha256 == host.certSha256 }.prefs
    }

    fun endSession() {
        mutableSession.value?.close()
        mutableSession.value = null
        mutableMonitor.value?.close()
        mutableMonitor.value = null
        mutableRemote.value?.close()
        mutableRemote.value = null
    }

    fun rename(device: SavedDevice, name: String) =
        store.updateDevice(device.certSha256) { it.copy(name = name.trim(), customName = true) }

    fun remove(device: SavedDevice) =
        store.devices.update { list -> list.filter { it.certSha256 != device.certSha256 } }

    fun setTouchMode(mode: TouchMode) = store.settings.update { it.copy(touchMode = mode) }

    fun setCheckForUpdates(on: Boolean) = store.settings.update { it.copy(checkForUpdates = on) }

    override fun onCleared() = endSession()

    /** What the host's user sees when this device asks to be let in. */
    private fun deviceName(): String =
        Settings.Global.getString(getApplication<Application>().contentResolver, Settings.Global.DEVICE_NAME)
            ?.takeIf { it.isNotBlank() } ?: Build.MODEL
}
