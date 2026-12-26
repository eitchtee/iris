package com.iris.android.data

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import androidx.core.content.FileProvider
import com.iris.android.BuildConfig
import com.iris.android.core.json
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

private const val LATEST = "https://api.github.com/repos/eitchtee/iris/releases/latest"
private const val APK = "Iris-android-arm64.apk"
private const val CHECKSUMS = "SHA256SUMS.txt"
private const val TIMEOUT_MS = 15_000

/** Ordered as Semantic Versioning says: by number, and a prerelease before its release. */
class Version private constructor(
    private val numbers: List<Int>,
    private val prerelease: List<String>,
) : Comparable<Version> {
    override fun compareTo(other: Version): Int {
        numbers.zip(other.numbers).forEach { (mine, its) -> if (mine != its) return mine.compareTo(its) }
        if (prerelease.isEmpty() || other.prerelease.isEmpty()) {
            return other.prerelease.size.compareTo(prerelease.size)
        }
        prerelease.zip(other.prerelease).forEach { (mine, its) ->
            // Numbers come before text.
            val order = compareValuesBy(mine, its, { it.toLongOrNull() ?: Long.MAX_VALUE }, { it })
            if (order != 0) return order
        }
        return prerelease.size.compareTo(other.prerelease.size)
    }

    companion object {
        private val FORMAT = Regex("""v?(\d{1,9})\.(\d{1,9})\.(\d{1,9})(?:-([0-9A-Za-z.-]+))?(?:\+.*)?""")

        fun parse(tag: String): Version? {
            val parts = FORMAT.matchEntire(tag)?.groupValues ?: return null
            return Version(parts.subList(1, 4).map(String::toInt), parts[4].split('.').filter(String::isNotEmpty))
        }
    }
}

/** A newer version. */
data class Release(val version: String, val apkUrl: String, val apkSize: Long, val checksumsUrl: String?)

@Serializable
private class GitHubRelease(@SerialName("tag_name") val tagName: String, val assets: List<Asset>) {
    @Serializable
    class Asset(val name: String, @SerialName("browser_download_url") val url: String, val size: Long)
}

/** Reads GitHub's description of a release. `null` if it is not newer than [current]. */
fun parseRelease(text: String, current: String): Release? {
    val release = json.decodeFromString<GitHubRelease>(text)
    val tag = release.tagName
    val latest = Version.parse(tag) ?: throw IOException("The latest release has no version: $tag")
    if (Version.parse(current)?.let { latest <= it } == true) return null
    val apk = release.assets.find { it.name == APK } ?: throw IOException("$tag comes without $APK")
    return Release(tag.removePrefix("v"), apk.url, apk.size, release.assets.find { it.name == CHECKSUMS }?.url)
}

/** Reads the output of `sha256sum`, which marks binary files with an asterisk. */
fun verifyChecksum(checksums: String, hash: String) {
    val expected = checksums.lineSequence()
        .map { it.trim().split(Regex("""\s+"""), limit = 2) }
        .find { it.getOrNull(1)?.removePrefix("*") == APK }
        ?.first() ?: throw IOException("$CHECKSUMS does not list $APK")
    if (!hash.equals(expected, ignoreCase = true)) {
        throw IOException("The download does not match its checksum")
    }
}

sealed interface UpdateState {
    /** The newer version, once one is found. */
    val release: Release? get() = null

    data object Unknown : UpdateState
    data object Checking : UpdateState
    data object UpToDate : UpdateState
    data class Failed(val reason: String) : UpdateState
    data class Available(override val release: Release, val problem: String? = null) : UpdateState
    data class Downloading(override val release: Release, val percent: Int) : UpdateState

    /** Downloaded and checked. */
    data class Ready(override val release: Release) : UpdateState
}

/** Finds newer versions of the app on GitHub, and hands them to Android's installer. */
class Updater(private val context: Context, private val scope: CoroutineScope) {
    private val folder = File(context.cacheDir, "updates")
    private val apk = File(folder, APK)
    private val mutableState = MutableStateFlow<UpdateState>(UpdateState.Unknown)
    val state: StateFlow<UpdateState> = mutableState

    init {
        // Installed by now, or outdated.
        folder.deleteRecursively()
    }

    /** [quiet] keeps failures to itself. */
    fun check(quiet: Boolean = false) {
        if (state.value is UpdateState.Checking || state.value is UpdateState.Downloading) return
        mutableState.value = UpdateState.Checking
        scope.launch {
            mutableState.value = try {
                val text = withContext(Dispatchers.IO) { text(LATEST, "application/vnd.github+json") }
                parseRelease(text, BuildConfig.VERSION_NAME)?.let { UpdateState.Available(it) } ?: UpdateState.UpToDate
            } catch (error: IOException) {
                failed(quiet, error)
            } catch (error: IllegalArgumentException) {
                failed(quiet, error)
            }
        }
    }

    private fun failed(quiet: Boolean, error: Exception) =
        if (quiet) UpdateState.Unknown else UpdateState.Failed("Could not check for updates: ${error.message}")

    fun download() {
        val release = (state.value as? UpdateState.Available)?.release ?: return
        mutableState.value = UpdateState.Downloading(release, 0)
        scope.launch {
            try {
                withContext(Dispatchers.IO) { fetch(release) }
                mutableState.value = UpdateState.Ready(release)
                install()
            } catch (error: IOException) {
                apk.delete()
                mutableState.value = UpdateState.Available(release, "The download failed: ${error.message}")
            }
        }
    }

    /** Android asks the user, and refuses an APK that is signed with another key. */
    fun install() {
        val release = (state.value as? UpdateState.Ready)?.release ?: return
        // Android may empty the cache at any time.
        if (!apk.exists()) {
            mutableState.value = UpdateState.Available(release)
            return
        }
        val uri = FileProvider.getUriForFile(context, "${context.packageName}.files", apk)
        val intent = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, "application/vnd.android.package-archive")
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        try {
            context.startActivity(intent)
        } catch (_: ActivityNotFoundException) {
            mutableState.value = UpdateState.Available(release, "This device does not let apps install updates")
        }
    }

    private fun fetch(release: Release) {
        val checksums = release.checksumsUrl?.let { text(it) }
        folder.mkdirs()
        val digest = MessageDigest.getInstance("SHA-256")
        var done = 0L
        get(release.apkUrl) { input ->
            apk.outputStream().use { output ->
                val buffer = ByteArray(64 shl 10)
                while (true) {
                    val count = input.read(buffer)
                    if (count < 0) break
                    output.write(buffer, 0, count)
                    digest.update(buffer, 0, count)
                    done += count
                    if (done > release.apkSize) throw IOException("GitHub sent more than expected")
                    mutableState.value = UpdateState.Downloading(release, (done * 100 / release.apkSize).toInt())
                }
            }
        }
        if (done != release.apkSize) throw IOException("The file is incomplete")
        checksums?.let { verifyChecksum(it, digest.digest().joinToString("") { byte -> "%02x".format(byte) }) }
    }

    private fun text(url: String, accept: String = "*/*") =
        get(url, accept) { it.readBytes().decodeToString() }

    private fun <T> get(url: String, accept: String = "*/*", read: (InputStream) -> T): T {
        if (!url.startsWith("https://")) throw IOException("Not HTTPS")
        val connection = URL(url).openConnection() as HttpURLConnection
        try {
            connection.connectTimeout = TIMEOUT_MS
            connection.readTimeout = TIMEOUT_MS
            connection.setRequestProperty("User-Agent", "Iris-Android/${BuildConfig.VERSION_NAME}")
            connection.setRequestProperty("Accept", accept)
            val status = connection.responseCode
            if (status != HttpURLConnection.HTTP_OK) throw IOException("GitHub answered $status")
            return connection.inputStream.use(read)
        } finally {
            connection.disconnect()
        }
    }
}
