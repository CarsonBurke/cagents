package dev.cagents.mobile.android

import android.app.Application
import android.util.Log
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.push.AgentNotifications
import dev.cagents.mobile.android.push.PushComputer
import dev.cagents.mobile.android.push.PushRegistrar
import dev.cagents.mobile.android.push.PushStore
import dev.cagents.mobile.android.push.UnifiedPushDistributor
import dev.cagents.mobile.android.ssh.HostKeyStore
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.android.ssh.SshBridgeTransport
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.ControllerConfig
import dev.cagents.mobile.client.RemoteController
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.IntroducedComputer
import dev.cagents.mobile.protocol.Welcome
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/** The app's connection to one computer, and its notifications' registration there. */
class ComputerLink(
    private val app: Application,
    appScope: CoroutineScope,
    first: ConnectionSettings,
    private val hostKeys: HostKeyStore,
    val pushStore: PushStore,
    private val notifications: AgentNotifications,
    /** Calls it by a name it gave itself. */
    private val onNamed: (String) -> Unit,
    /** Keeps which of its addresses worked. */
    private val onReached: (host: String) -> Unit,
    /** Adds the person's other computers it tells of. */
    private val onIntroduced: (List<IntroducedComputer>) -> Unit,
) : Followed {
    private val scope = CoroutineScope(SupervisorJob(appScope.coroutineContext.job) + Dispatchers.Default)
    private val _settings = MutableStateFlow(first)
    override val settings: StateFlow<ConnectionSettings> = _settings.asStateFlow()

    /** Which computer it is; see [ConnectionSettings.computerId]. */
    val id: String = first.computerId

    val controller = RemoteController(
        scope = scope,
        transport = transport { settings.value },
        config = ControllerConfig(clientVersion = BuildConfig.VERSION_NAME),
        ages = SinceBoot,
    )

    /** Notifications' registration with the push distributor and the computer. */
    val push = PushRegistrar(
        scope,
        pushStore,
        settings,
        computer = object : PushComputer {
            override val welcome: Flow<Welcome?> =
                controller.state.map { state -> state.welcome.takeIf { state.connection == ConnectionState.Connected } }

            override suspend fun register(challenge: String, request: Call.RegisterPush) = controller.registerPush(challenge, request)

            override suspend fun unregister(challenge: String, request: Call.UnregisterPush) = controller.unregisterPush(challenge, request)
        },
        distributor = UnifiedPushDistributor(app),
        phoneKey = { PhoneKey.get(app) },
        mayNotify = { notifications.allowed },
        turnedOff = { notifications.clear(id) },
    )

    /** What to call it. */
    val name: String get() = settings.value.label

    /** Reaches the computer as [settings] say, for the app's connection or one of its own. */
    fun transport(settings: () -> ConnectionSettings) = SshBridgeTransport(
        phoneKey = { PhoneKey.get(app) },
        settings = settings,
        hostKeys = hostKeys,
        onReached = onReached,
    )

    override fun changed(now: ConnectionSettings) {
        val before = _settings.value
        _settings.value = now
        val reconnects = before.hosts != now.hosts || before.reach != now.reach
        // Closing the old connection may wait on the network.
        if (reconnects) scope.launch { controller.restart(computerChanged = before.reach != now.reach) }
    }

    fun start() {
        push.start()
        // One set up by hand goes by what it calls itself, from its first answer on.
        scope.launch {
            controller.state.mapNotNull { it.welcome?.host?.ifBlank { null } }.distinctUntilChanged().collect {
                if (settings.value.name.isBlank()) onNamed(it)
            }
        }
        // Pairing one that was itself introduced lets it introduce, by what it said already.
        scope.launch {
            combine(controller.state.map { it.computers }, settings.map { it.byCode }) { told, byCode ->
                if (byCode) told else emptyList()
            }.distinctUntilChanged().collect { if (it.isNotEmpty()) onIntroduced(it) }
        }
        // While the app shows the computer live, what no longer needs the person comes down.
        scope.launch {
            controller.state
                .map { state -> state.sessions?.takeIf { state.live }?.let { it to state.notices } }
                .distinctUntilChanged()
                .collect { seen ->
                    val (sessions, notices) = seen ?: return@collect
                    // A failure here must not end the watch, or crash the app.
                    try {
                        notifications.withdraw(id, sessions, notices)
                    } catch (e: RuntimeException) {
                        Log.w("cagents-push", "Couldn't take down notifications", e)
                    }
                }
        }
    }

    /** Lets the computer go: its notifications, their registration, as far as it can be reached, and the connection. */
    suspend fun end() {
        try {
            withTimeoutOrNull(LEAVING) { push.leave() }
        } catch (e: CancellationException) {
            throw e
        } catch (e: RuntimeException) {
            Log.w("cagents-push", "Couldn't let the push registration go", e)
        } finally {
            controller.stop()
            scope.cancel()
            notifications.clear(id)
            pushStore.clear()
        }
    }

    private companion object {
        val LEAVING = 5.seconds
    }
}
