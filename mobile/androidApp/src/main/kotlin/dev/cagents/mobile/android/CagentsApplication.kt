package dev.cagents.mobile.android

import android.app.Application
import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.os.Build
import android.os.SystemClock
import android.provider.Settings as AndroidSettings
import android.util.Log
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.ProcessLifecycleOwner
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.SettingsStore
import dev.cagents.mobile.android.lock.AppLock
import dev.cagents.mobile.android.lock.StoredLockPreferences
import dev.cagents.mobile.android.lock.hasScreenLock
import dev.cagents.mobile.android.ssh.HostKeyStore
import dev.cagents.mobile.android.ssh.Pairing
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.android.ssh.SshBridgeTransport
import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.RemoteController
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import org.bouncycastle.jce.provider.BouncyCastleProvider
import java.io.File
import java.security.Security

class CagentsApplication : Application() {
    lateinit var graph: AppGraph
        private set

    override fun onCreate() {
        super.onCreate()
        installBouncyCastle()
        graph = AppGraph(this)
    }

    /**
     * sshj looks BouncyCastle up by the name "BC", which Android gives to a
     * cut-down copy without the curves SSH needs. Replace it with the full
     * library, last in line, so the platform keeps serving everything else,
     * including signing with Keystore keys.
     */
    private fun installBouncyCastle() {
        Security.removeProvider(BouncyCastleProvider.PROVIDER_NAME)
        Security.addProvider(BouncyCastleProvider())
    }
}

val Context.graph: AppGraph get() = (applicationContext as CagentsApplication).graph

/** The app's long-lived objects. */
class AppGraph(private val app: Application) {
    val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
    val settings = SettingsStore(app)
    val hostKeys = HostKeyStore(app)
    val drafts = Drafts(DraftStore(File(app.filesDir, "drafts")), scope, current = { settings.settings.value.computer }) {
        Log.w("cagents", "Couldn't keep a draft", it)
    }
    val controller = RemoteController(
        scope = scope,
        transport = SshBridgeTransport(
            phoneKey = { PhoneKey.get(app) },
            settings = { settings.settings.value },
            hostKeys = hostKeys,
        ),
        config = ControllerConfig(clientVersion = BuildConfig.VERSION_NAME),
    )
    /** Conversations the app's own notifications ask to open. */
    val conversationLinks = ConversationLinks()
    /** Asks for the person before the app shows anything; see [AppLock]. */
    val lock = AppLock(
        preferences = StoredLockPreferences(app),
        guarding = { settings.settings.value.isComplete },
        deviceSecure = { app.hasScreenLock() },
        now = SystemClock::elapsedRealtime,
    )
    val pairing = Pairing(
        phoneKey = { PhoneKey.get(app) },
        deviceName = ::deviceName,
        settings = settings,
        hostKeys = hostKeys,
    )

    /** What the computer will call this phone: the name it was given in system settings, or its model. */
    private fun deviceName(): String =
        // Some builds may restrict the setting; the model is still a fine name.
        runCatching { AndroidSettings.Global.getString(app.contentResolver, AndroidSettings.Global.DEVICE_NAME) }
            .getOrNull()
            ?.takeIf { it.isNotBlank() }
            ?: Build.MODEL

    init {
        ProcessLifecycleOwner.get().lifecycle.addObserver(object : DefaultLifecycleObserver {
            override fun onStart(owner: LifecycleOwner) {
                lock.onForeground()
                controller.setForeground(true, connect = settings.settings.value.isComplete)
            }

            override fun onStop(owner: LifecycleOwner) {
                lock.onBackground()
                controller.setForeground(false)
            }
        })

        // A network coming back is worth more than the rest of a backoff. A
        // network lost or replaced, as on leaving Wi-Fi, leaves a connection
        // made over it hanging, so check it at once rather than at the next keepalive.
        app.getSystemService(ConnectivityManager::class.java)?.registerDefaultNetworkCallback(
            object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) {
                    if (visible()) {
                        controller.checkConnection()
                        controller.retryNow()
                    }
                }

                override fun onLost(network: Network) {
                    if (visible()) controller.checkConnection()
                }

                private fun visible() = ProcessLifecycleOwner.get().lifecycle.currentState.isAtLeast(
                    androidx.lifecycle.Lifecycle.State.STARTED,
                )
            },
        )

        exportPublicKeyForDevelopment()
    }

    /**
     * Debug builds leave the public key where `adb shell run-as` can read it,
     * so a developer can authorize the phone without retyping it.
     */
    fun exportPublicKeyForDevelopment() {
        if (BuildConfig.DEBUG) scope.launch(Dispatchers.IO) { writePublicKeyForDevelopment() }
    }

    private fun writePublicKeyForDevelopment() {
        runCatching {
            val key = PhoneKey.get(app)
            File(app.filesDir, "cagents-phone.pub").writeText(key.openSsh + "\n")
            Log.i("cagents", "Phone key (hardware-backed: ${key.hardwareBacked}): ${key.openSsh}")
        }.onFailure { Log.w("cagents", "Couldn't make the phone's key", it) }
    }
}
