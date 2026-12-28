package dev.cagents.mobile.android

import android.app.Application
import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.os.Build
import android.os.Process
import android.os.SystemClock
import android.provider.Settings as AndroidSettings
import android.util.Log
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.ProcessLifecycleOwner
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.PreferencesSetStore
import dev.cagents.mobile.android.data.PreferencesStartStore
import dev.cagents.mobile.android.data.SendsUnderWay
import dev.cagents.mobile.android.data.SettingsStore
import dev.cagents.mobile.android.data.StartsUnderWay
import dev.cagents.mobile.android.lock.AppLock
import dev.cagents.mobile.android.lock.Gate
import dev.cagents.mobile.android.lock.StoredLockPreferences
import dev.cagents.mobile.android.lock.hasScreenLock
import dev.cagents.mobile.android.math.Typesetter
import dev.cagents.mobile.android.push.AgentNotifications
import dev.cagents.mobile.android.push.LockScreenContent
import dev.cagents.mobile.android.push.PushStore
import dev.cagents.mobile.android.push.UploadWorker
import dev.cagents.mobile.android.ssh.HostKeyStore
import dev.cagents.mobile.android.ssh.Pairing
import dev.cagents.mobile.android.ssh.PhoneKey
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.flatMapLatest
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import org.bouncycastle.jce.provider.BouncyCastleProvider
import java.io.File
import java.security.Security

class CagentsApplication : Application() {
    lateinit var graph: AppGraph
        private set

    override fun onCreate() {
        super.onCreate()
        // MathService's process has no use for the rest of the app, nor may it read the app's files.
        if (Process.isIsolated()) return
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
    val hostKeys = HostKeyStore(app)
    /** The saved computers; [computers] changes them. */
    val settings = SettingsStore(app, hostKeys::typedKey)
    val drafts = Drafts(
        DraftStore(File(app.filesDir, "drafts")),
        scope,
        known = { computer -> settings.computers.value.all.any { it.computer == computer } },
    ) { Log.w("cagents", "Couldn't keep a draft", it) }
    /** The messages on their way, to any computer. */
    val sends = SendsUnderWay(PreferencesStartStore(app.getSharedPreferences("sends", Context.MODE_PRIVATE)), scope)

    /** What the New chat sheets' starts hold, on any computer. */
    val starts = StartsUnderWay(PreferencesStartStore(app.getSharedPreferences("starts", Context.MODE_PRIVATE)))

    /** The formulas in agents' answers. */
    val typesetter by lazy { Typesetter(app, scope) }

    /** Conversations the app's own notifications ask to open. */
    val conversationLinks = ConversationLinks { computers.byId(it) != null }

    /** What other apps shared, until it is in a chat's message. */
    val sharedIn = SharedIn()
    val attentionPrefs = PreferencesSetStore(app.getSharedPreferences("attention", Context.MODE_PRIVATE))
    val agentNotifications: AgentNotifications = AgentNotifications(
        app,
        storeOf = { computers.byId(it)?.pushStore },
        nameOf = { id -> settings.computers.value.names[id] ?: computers.byId(id)?.name },
        several = { settings.computers.value.all.size > 1 },
        inApp = { reading },
    ) { LockScreenContent.of(lock.enabled.value) }

    /** The app's connection to each saved computer. */
    val computers: FollowedComputers<ComputerLink> = FollowedComputers(settings, make = ::follow, end = ::letGo)

    /** How many files are on their way, to any computer. */
    @OptIn(ExperimentalCoroutinesApi::class)
    val uploads: Flow<Int> = computers.all.flatMapLatest { links ->
        if (links.isEmpty()) flowOf(0) else combine(links.map { it.controller.uploads }) { it.sum() }
    }

    private fun follow(settings: ConnectionSettings): ComputerLink {
        val store = PushStore(app.getSharedPreferences(settings.pushFile, Context.MODE_PRIVATE))
        return ComputerLink(
            app, scope, settings, hostKeys, store, agentNotifications,
            onNamed = { name -> computers.update { it.naming(settings.key, name) } },
            onReached = { host -> computers.update { it.reaching(settings.key, host) } },
            onIntroduced = { told -> pairing.introduced(settings.key, told) },
        )
    }

    /** Starts what a computer added while the app runs needs. */
    private fun started(link: ComputerLink) {
        link.start()
        if (!inForeground) return
        link.controller.setForeground(true)
        // Left meanwhile, the app told only the links there were.
        if (!inForeground) link.controller.setForeground(false)
    }

    /** Forgets everything the phone keeps for a computer that is no longer saved. */
    private fun letGo(link: ComputerLink) {
        val gone = link.settings.value
        drafts.forgetAll(gone.computer)
        sends.forgetAll(gone.computer)
        hostKeys.forget(gone.hostKeyIds)
        scope.launch {
            link.end()
            // Paired again meanwhile, it has its own of these.
            if (computers.byId(gone.computerId) != null) return@launch
            // By now nothing that ran for it can write any of it again.
            starts.forgetAll(gone.computerId)
            for (file in listOf("attention", "agents", "settled", "started-in", "started-with", "moves")) {
                val prefs = app.getSharedPreferences(file, Context.MODE_PRIVATE)
                val edit = prefs.edit()
                prefs.all.keys.filter { it.substringAfterLast('/') == gone.computerId }.forEach(edit::remove)
                edit.apply()
            }
        }
    }

    /** Whether the phone is set up with any computer. */
    val setUp: Boolean get() = settings.computers.value.all.isNotEmpty()

    /** Whether the person may be looking at the app: then it shows the computer live, and a wake needs no check. */
    @Volatile
    var inForeground = false
        private set

    /** How many of the app's own windows show, leaving out what a notification's answer asks in one of its own. */
    private val windows = MutableStateFlow(0)

    /** [inForeground], once the lock has decided whether to ask for the person. */
    private val returned = MutableStateFlow(false)

    /** Whether the app shows what it is about: a window of its own, past the lock. */
    private val reading: Boolean get() = reads(windows.value, returned.value, lock.gate.value)

    private fun reads(windows: Int, returned: Boolean, gate: Gate) = windows > 0 && returned && gate == Gate.Open

    /** One of the app's own windows shows, or no longer does. */
    fun windowShows(shows: Boolean) = windows.update { if (shows) it + 1 else it - 1 }

    /** Asks for the person before the app shows anything; see [AppLock]. */
    val lock = AppLock(
        preferences = StoredLockPreferences(app),
        guarding = { setUp },
        deviceSecure = { app.hasScreenLock() },
        now = SystemClock::elapsedRealtime,
    )
    val pairing = Pairing(
        phoneKey = { PhoneKey.get(app) },
        deviceName = ::deviceName,
        update = { computers.update(it) },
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
                inForeground = true
                // Notifications may have been blocked or allowed meanwhile.
                computers.all.value.forEach { it.push.recheck() }
                // Or some opened or dismissed from the shade, which leaves
                // a summary or the app lock's notice to take down, or some
                // left under the other lock-screen rule by a switch cut short.
                scope.launch {
                    try {
                        agentNotifications.applyLockScreen()
                    } catch (e: RuntimeException) {
                        Log.w("cagents-push", "Couldn't bring the notifications in line", e)
                    }
                }
                lock.onForeground()
                returned.value = true
                computers.all.value.forEach { it.controller.setForeground(true) }
            }

            override fun onStop(owner: LifecycleOwner) {
                inForeground = false
                returned.value = false
                lock.onBackground()
                computers.all.value.forEach { it.controller.setForeground(false) }
            }
        })

        // A network coming back is worth more than the rest of a backoff. A
        // network lost or replaced, as on leaving Wi-Fi, leaves a connection
        // made over it hanging, so check it at once rather than at the next
        // keepalive, and start one still being made over it again.
        val connectivity = app.getSystemService(ConnectivityManager::class.java)
        connectivity?.registerDefaultNetworkCallback(
            object : ConnectivityManager.NetworkCallback() {
                private var current: Network? = connectivity.activeNetwork

                override fun onAvailable(network: Network) {
                    // Registering reports the one there is, which attempts already use.
                    if (network == current) return
                    current = network
                    val visible = visible()
                    computers.all.value.forEach {
                        // Left behind in the background, too, an attempt would still be stuck on return.
                        if (it.controller.restartAttempt() || !visible) return@forEach
                        it.controller.checkConnection()
                        it.controller.retryNow()
                    }
                }

                override fun onLost(network: Network) {
                    current = null
                    if (visible()) computers.all.value.forEach { it.controller.checkConnection() }
                }

                private fun visible() = ProcessLifecycleOwner.get().lifecycle.currentState.isAtLeast(
                    androidx.lifecycle.Lifecycle.State.STARTED,
                )
            },
        )

        agentNotifications.createChannels()
        scope.launch {
            var running: Set<ComputerLink>? = null
            computers.all.collect { links ->
                val before = running
                links.filter { before == null || it !in before }.forEach { link ->
                    // Another computer notifies as those before it do.
                    if (before.orEmpty().any { it.pushStore.enabled.value }) link.pushStore.setEnabled(true)
                    started(link)
                }
                running = links.toSet()
            }
        }
        // Which computer each notification is about shows once there are two, by the name it has now.
        scope.launch {
            settings.computers.map { it.names }.distinctUntilChanged().drop(1).collect {
                try {
                    agentNotifications.applyNames()
                } catch (e: RuntimeException) {
                    Log.w("cagents-push", "Couldn't say which computer notifications are about", e)
                }
            }
        }
        // A long upload outlives a while in the background.
        scope.launch {
            uploads.map { it > 0 }.distinctUntilChanged().filter { it }.collect { UploadWorker.enqueue(app) }
        }
        // What the lock screen says of the agents waiting has been seen once the app shows them.
        scope.launch {
            combine(windows, returned, lock.gate, ::reads).distinctUntilChanged().filter { it }.collect {
                try {
                    agentNotifications.appOpened()
                } catch (e: RuntimeException) {
                    Log.w("cagents-push", "Couldn't take down the lock screen's notices", e)
                }
            }
        }
        // What shows on the lock screen follows the app lock, for what is already posted too.
        scope.launch {
            lock.enabled.drop(1).collect {
                try {
                    agentNotifications.applyLockScreen()
                } catch (e: RuntimeException) {
                    Log.w("cagents-push", "Couldn't show notifications under the app lock's rule", e)
                }
            }
        }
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
