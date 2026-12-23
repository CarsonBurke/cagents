package dev.cagents.mobile.android.push

import android.content.Context
import android.content.pm.PackageManager
import android.util.Log
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.ssh.PhoneKey
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.RemoteController
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.PushProof
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.unifiedpush.android.connector.FailedReason
import org.unifiedpush.android.connector.UnifiedPush
import org.unifiedpush.android.connector.data.PushEndpoint
import org.unifiedpush.android.connector.data.ResolvedDistributor

/**
 * Keeps this phone's push registration for one computer in line with the
 * person's switch, what the system allows and that computer: subscribes with the
 * distributor for that computer's key, tells the computer the endpoint
 * while connected, and undoes both when it should no longer wake the phone.
 */
class PushRegistrar(
    private val context: Context,
    private val scope: CoroutineScope,
    private val store: PushStore,
    private val notifications: AgentNotifications,
    private val settings: StateFlow<ConnectionSettings>,
    private val controller: RemoteController,
) {
    private val allowed = MutableStateFlow(notifications.allowed)
    private val fingerprint = MutableStateFlow<String?>(null)

    /** This connection's challenge, as its welcome gave it; null while not connected. */
    private val challenge = MutableStateFlow<String?>(null)

    /** The challenge of the connection the computer last took the registration on. */
    private val registeredOn = MutableStateFlow<String?>(null)

    /** Why the computer refused the registration on this connection, if it did. */
    private val registrationRefused = MutableStateFlow<Refusal?>(null)

    private data class Local(val enabled: Boolean, val allowed: Boolean, val unavailable: Boolean, val fingerprint: String?)

    private val facts: StateFlow<PushFacts> = combine(
        combine(store.enabled, allowed, store.unavailable, fingerprint, ::Local),
        settings,
        store.offer,
        combine(store.subscription, store.receipt, ::Pair),
        combine(challenge, registeredOn, registrationRefused, ::Triple),
    ) { local, settings, offer, (subscription, receipt), (challenge, registeredOn, refused) ->
        facts(local, settings, offer, subscription, receipt, challenge, registeredOn, refused)
    }.stateIn(scope, SharingStarted.Eagerly, currentFacts())

    private fun currentFacts() = facts(
        Local(store.enabled.value, allowed.value, store.unavailable.value, fingerprint.value),
        settings.value,
        store.offer.value,
        store.subscription.value,
        store.receipt.value,
        challenge.value,
        registeredOn.value,
        registrationRefused.value,
    )

    private fun facts(
        local: Local,
        settings: ConnectionSettings,
        offer: Offer?,
        subscription: Subscription?,
        receipt: Receipt?,
        challenge: String?,
        registeredOn: String?,
        refusal: Refusal?,
    ): PushFacts {
        val instance = settings.computerId.takeIf { settings.isComplete }
        return PushFacts(
            enabled = local.enabled,
            allowed = local.allowed,
            instance = instance,
            vapid = offer?.takeIf { it.instance == instance }?.vapid,
            subscription = subscription,
            unavailable = local.unavailable,
            challenge = challenge,
            registeredOn = registeredOn,
            refusal = refusal,
            fingerprint = local.fingerprint,
            receipt = receipt,
        )
    }

    /** What Settings says of notifications. */
    val status: StateFlow<PushStatus> = facts.map(PushPlan::status).distinctUntilChanged()
        .stateIn(scope, SharingStarted.Eagerly, PushPlan.status(facts.value))

    /** Whether the paired computer can wake the phone, as it last said. */
    val offered: StateFlow<Boolean> = facts.map { it.vapid != null }.distinctUntilChanged()
        .stateIn(scope, SharingStarted.Eagerly, facts.value.vapid != null)

    /** Whether a wake now should be checked: notifications are on, allowed, and the paired computer wakes the phone. */
    fun wanted(): Boolean = PushPlan.wanted(currentFacts())

    /** Steps the computer refused on this connection, not to send again until the next. */
    private val refused = HashSet<PushStep>()

    fun start() {
        loadFingerprint()
        // What the computer says of push wakes, each time it answers.
        scope.launch {
            controller.state
                .map { state -> state.welcome.takeIf { state.connection == ConnectionState.Connected } }
                .distinctUntilChanged()
                .collect { welcome ->
                    // Steps refused on another connection may be taken on this one.
                    synchronized(refused) { refused.clear() }
                    registrationRefused.value = null
                    if (welcome == null) {
                        challenge.value = null
                        return@collect
                    }
                    val push = welcome.push?.takeIf { welcome.supports(Feature.PushWake) }
                    val vapid = push?.vapid?.takeIf { it.isNotBlank() }
                    store.setOffer(Offer(settings.value.computerId, vapid))
                    challenge.value = push?.challenge?.takeIf { PushProof.challenge(it) != null }
                }
        }
        scope.launch {
            facts.collectLatest { facts ->
                val step = PushPlan.next(facts) ?: return@collectLatest
                if (synchronized(refused) { step in refused }) return@collectLatest
                // A step that fails tries again when the facts next change;
                // it must not end this watch, or crash the app.
                try {
                    take(step)
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    Log.w(TAG, "Couldn't take ${step::class.simpleName}", e)
                }
            }
        }
        // Notifications from before they were turned off go.
        scope.launch { store.enabled.drop(1).collect { if (!it) notifications.clear(settings.value.computerId) } }
    }

    /** Stops the computer waking the phone, which is about to forget it: tells the distributor, and the computer if it is connected. */
    suspend fun leave() {
        val facts = facts.value
        store.setEnabled(false)
        store.subscription.value?.let { take(PushStep.Unsubscribe(it.instance)) }
        val challenge = facts.challenge ?: return
        store.receipt.value?.let { take(PushStep.Unregister(it.fingerprint, challenge)) }
    }

    /**
     * Looks again at what may have changed while the app was away: whether
     * the system allows notifications, and whether a distributor that
     * refused may take the phone now.
     */
    fun recheck() {
        allowed.value = notifications.allowed
        if (fingerprint.value == null) loadFingerprint()
        store.setUnavailable(false)
        // One the distributor never answered, as without a network, is asked again.
        val subscription = store.subscription.value
        if (subscription != null && !subscription.ready && PushPlan.wanted(currentFacts())) {
            subscribe(subscription.instance, subscription.vapid)
        }
    }

    fun setEnabled(enabled: Boolean) {
        allowed.value = notifications.allowed
        if (enabled) store.setUnavailable(false)
        store.setEnabled(enabled)
    }

    private fun loadFingerprint() {
        scope.launch(Dispatchers.IO) {
            runCatching { PhoneKey.get(context).fingerprint }
                .onSuccess { fingerprint.value = it }
                .onFailure { Log.w(TAG, "Couldn't load the phone's key", it) }
        }
    }

    private suspend fun take(step: PushStep) {
        when (step) {
            is PushStep.Subscribe -> {
                store.setSubscription(Subscription(step.instance, step.vapid))
                subscribe(step.instance, step.vapid)
            }
            is PushStep.Unsubscribe -> {
                withContext(Dispatchers.Main) { UnifiedPush.unregister(context, step.instance) }
                store.updateSubscription { it?.takeIf { current -> current.instance != step.instance } }
            }
            is PushStep.Register -> tell(step) {
                val subscription = step.subscription
                val endpoint = subscription.endpoint!!
                val p256dh = subscription.p256dh!!
                val auth = subscription.auth!!
                val proof = PushProof.register(PushProof.challenge(step.challenge)!!, step.fingerprint, endpoint, p256dh, auth)
                val signature = sign(step.fingerprint, proof) ?: return@tell
                controller.registerPush(Call.RegisterPush(step.fingerprint, endpoint, p256dh, auth, signature))
                store.setReceipt(subscription.receipt(step.fingerprint))
                registeredOn.value = step.challenge
            }
            is PushStep.Unregister -> tell(step) {
                val proof = PushProof.unregister(PushProof.challenge(step.challenge)!!, step.fingerprint)
                val signature = sign(step.fingerprint, proof) ?: return@tell
                controller.unregisterPush(Call.UnregisterPush(step.fingerprint, signature))
                store.setReceipt(null)
            }
        }
    }

    /**
     * The phone key's signature over [proof], as the computer reads it, or
     * null when the key isn't the one [fingerprint] names any more: a
     * registration made with the old key is the computer's to forget.
     */
    private suspend fun sign(fingerprint: String, proof: ByteArray): String? = withContext(Dispatchers.IO) {
        val key = PhoneKey.get(context)
        if (key.fingerprint != fingerprint) {
            Log.w(TAG, "The phone's key changed; not signing for the old one")
            return@withContext null
        }
        PushProof.ed25519(key.sign(proof))
    }

    private suspend fun tell(step: PushStep, request: suspend () -> Unit) {
        try {
            request()
        } catch (e: CancellationException) {
            throw e
        } catch (e: RequestFailed) {
            Log.w(TAG, "The computer refused ${step::class.simpleName}: ${e.message}")
            // A registration it no longer has needn't be undone.
            if (step is PushStep.Unregister) {
                store.setReceipt(null)
            } else {
                synchronized(refused) { refused += step }
                if (step is PushStep.Register) {
                    registrationRefused.value = PushPlan.refusal(e.code)
                }
            }
        } catch (e: Exception) {
            // The connection dropped; the next one tries again.
            Log.i(TAG, "Couldn't reach the computer for ${step::class.simpleName}: ${e.message}")
        }
    }

    /**
     * Subscribes with [distributor]'s pick. Launched on its own, so a
     * change of facts the subscription itself makes doesn't cancel it.
     */
    private fun subscribe(instance: String, vapid: String) = scope.launch(Dispatchers.Main) {
        val distributor = distributor()
        if (distributor == null) {
            store.setUnavailable(true)
            return@launch
        }
        try {
            UnifiedPush.saveDistributor(context, distributor)
            UnifiedPush.register(context, instance = instance, vapid = vapid)
        } catch (e: UnifiedPush.VapidNotValidException) {
            Log.w(TAG, "The computer's push key isn't valid", e)
            store.setUnavailable(true)
        } catch (e: RuntimeException) {
            // The next start or recheck asks again.
            Log.w(TAG, "Couldn't subscribe with the push distributor", e)
        }
    }

    /**
     * The distributor to use, as `tryUseCurrentOrDefaultDistributor` picks
     * it, the one in use or the person's default, but without a picker,
     * since this may run in the background, and preferring the embedded
     * one: it is used whenever Google Play services can serve it, and
     * passed over for another distributor when they can't.
     */
    private fun distributor(): String? {
        val embedded = context.packageName
        val usable = { name: String -> name != embedded || playServices() }
        val installed = UnifiedPush.getDistributors(context)
        UnifiedPush.getAckDistributor(context)?.takeIf { it in installed && usable(it) }?.let { return it }
        (UnifiedPush.resolveDefaultDistributor(context) as? ResolvedDistributor.Found)?.packageName
            ?.takeIf(usable)?.let { return it }
        return if (playServices()) embedded else installed.firstOrNull { it != embedded }
    }

    private fun playServices(): Boolean = try {
        context.packageManager.getPackageInfo(PLAY_SERVICES, 0)
        true
    } catch (_: PackageManager.NameNotFoundException) {
        false
    }

    // -- From the distributor, through WakePushService ------------------------

    fun onNewEndpoint(endpoint: PushEndpoint, instance: String) {
        val keys = endpoint.pubKeySet
        var current = false
        store.updateSubscription { subscription ->
            if (subscription?.instance != instance) return@updateSubscription subscription
            current = true
            subscription.copy(endpoint = endpoint.url, p256dh = keys?.pubKey, auth = keys?.auth)
        }
        if (current) store.setUnavailable(false) else UnifiedPush.unregister(context, instance)
    }

    fun onRegistrationFailed(reason: FailedReason, instance: String) {
        Log.w(TAG, "The distributor refused the phone: $reason")
        if (store.subscription.value?.instance != instance) return
        // Without a network it is asked again when the app next starts.
        if (reason == FailedReason.NETWORK) return
        store.setUnavailable(true)
        store.updateSubscription { it?.takeIf { current -> current.instance != instance } }
    }

    fun onUnregistered(instance: String) {
        // The distributor let go, as when it was uninstalled: subscribe again, perhaps with another.
        store.updateSubscription { it?.takeIf { current -> current.instance != instance } }
    }

    /** Whether a wake for [instance] is for the computer the phone is paired with now. */
    fun isCurrent(instance: String): Boolean = store.subscription.value?.instance == instance &&
        instance == settings.value.computerId

    private companion object {
        const val TAG = "cagents-push"
        const val PLAY_SERVICES = "com.google.android.gms"
    }
}
