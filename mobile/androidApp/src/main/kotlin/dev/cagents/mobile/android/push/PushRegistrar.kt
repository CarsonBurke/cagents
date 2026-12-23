package dev.cagents.mobile.android.push

import android.util.Log
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.ssh.SigningKey
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.PushProof
import dev.cagents.mobile.protocol.Welcome
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.unifiedpush.android.connector.FailedReason

/** The app's own connection to the computer, as the registration uses it. */
interface PushComputer {
    /** What the computer said on the connection there is now; null while there is none. */
    val welcome: Flow<Welcome?>

    /** Sends [request] on the connection that drew the [challenge] it is signed for, and on no other. */
    suspend fun register(challenge: String, request: Call.RegisterPush)

    /** Sends [request] on the connection that drew the [challenge] it is signed for, and on no other. */
    suspend fun unregister(challenge: String, request: Call.UnregisterPush)
}

/**
 * Keeps this phone's push registration for one computer in line with the
 * person's switch, what the system allows and that computer: subscribes with the
 * distributor for that computer's key, tells the computer the endpoint
 * while connected, and undoes both when it should no longer wake the phone.
 * An endpoint that arrives while the app is away goes with [RegisterWorker].
 */
class PushRegistrar(
    private val scope: CoroutineScope,
    private val store: PushStore,
    private val settings: StateFlow<ConnectionSettings>,
    private val computer: PushComputer,
    private val distributor: PushDistributor,
    /** The phone's key. Blocking. */
    private val phoneKey: () -> SigningKey,
    /** Whether the system lets the app post about its agents. */
    private val mayNotify: () -> Boolean,
    /** Takes down the computer's notifications, once they are turned off. */
    private val turnedOff: () -> Unit,
    private val io: CoroutineDispatcher = Dispatchers.IO,
) {
    private val allowed = MutableStateFlow(mayNotify())
    private val fingerprint = MutableStateFlow<String?>(null)

    /** Whether a distributor that couldn't serve the phone was asked again, and hasn't yet. */
    private val askedAgain = MutableStateFlow(false)

    /** What came of the app's connection. A refusal belongs to the connection whose [challenge] it answered. */
    private data class Heard(
        /** This connection's challenge, as its welcome gave it; null while not connected. */
        val challenge: String? = null,
        /** The computer offers wakes on this connection, but no challenge to register with. */
        val unsigned: Boolean = false,
        /** The challenge of the connection the computer last took the registration on. */
        val registeredOn: String? = null,
        /** Why the computer refused the registration on this connection, if it did. */
        val refusal: Refusal? = null,
    )

    private val heard = MutableStateFlow(Heard())

    private data class Local(
        val enabled: Boolean,
        val allowed: Boolean,
        val unavailable: Boolean,
        val askedAgain: Boolean,
        val fingerprint: String?,
    )

    private val facts: StateFlow<PushFacts> = combine(
        combine(store.enabled, allowed, store.unavailable, askedAgain, fingerprint) { enabled, allowed, unavailable, _, fingerprint ->
            // Read here: it is set before the distributor is taken to be there
            // again, but may be collected after.
            Local(enabled, allowed, unavailable, askedAgain.value, fingerprint)
        },
        settings,
        store.offer,
        combine(store.subscription, store.receipt, ::Pair),
        heard,
    ) { local, settings, offer, (subscription, receipt), heard ->
        facts(local, settings, offer, subscription, receipt, heard)
    }.stateIn(scope, SharingStarted.Eagerly, currentFacts())

    private fun currentFacts() = facts(
        Local(store.enabled.value, allowed.value, store.unavailable.value, askedAgain.value, fingerprint.value),
        settings.value,
        store.offer.value,
        store.subscription.value,
        store.receipt.value,
        heard.value,
    )

    private fun facts(
        local: Local,
        settings: ConnectionSettings,
        offer: Offer?,
        subscription: Subscription?,
        receipt: Receipt?,
        heard: Heard,
    ): PushFacts {
        val instance = settings.computerId.takeIf { settings.isComplete }
        return PushFacts(
            enabled = local.enabled,
            allowed = local.allowed,
            instance = instance,
            vapid = offer?.takeIf { it.instance == instance }?.vapid,
            subscription = subscription,
            unavailable = local.unavailable,
            askedAgain = local.askedAgain,
            challenge = heard.challenge,
            unsigned = heard.unsigned,
            registeredOn = heard.registeredOn,
            refusal = heard.refusal,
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

    /**
     * Held while the computer is told of an endpoint, or to forget it, on
     * whichever connection: what it took last is then what the receipt says.
     */
    private val telling = Mutex()

    fun start() {
        reloadFingerprint()
        // What the computer says of push wakes, each time it answers.
        scope.launch {
            computer.welcome.distinctUntilChanged().collect { welcome ->
                // Steps refused on another connection may be taken on this one.
                synchronized(refused) { refused.clear() }
                val challenge = welcome?.let(::heardOffer)
                heard.update {
                    it.copy(challenge = challenge, unsigned = welcome?.pushOffer != null && challenge == null, refusal = null)
                }
            }
        }
        scope.launch {
            facts.collectLatest {
                // By what is so now: these facts may be from before the last step was kept.
                val step = PushPlan.next(currentFacts()) ?: return@collectLatest
                if (synchronized(refused) { step in refused }) return@collectLatest
                // A step the phone itself couldn't take is tried again, until
                // the facts change; it must not end this watch, or crash the app.
                var wait = RETRY
                while (true) {
                    try {
                        take(step)
                        break
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        Log.w(TAG, "Couldn't take ${step::class.simpleName}", e)
                    }
                    delay(wait)
                    wait = (wait * 2).coerceAtMost(LONGEST_RETRY)
                }
            }
        }
        // Notifications from before they were turned off go.
        scope.launch { store.enabled.drop(1).collect { if (!it) turnedOff() } }
    }

    private val Welcome.pushOffer get() = push?.takeIf { supports(Feature.PushWake) && it.vapid.isNotBlank() }

    /** Keeps what [welcome] offers, and returns its challenge if it has one the phone can sign. */
    private fun heardOffer(welcome: Welcome): String? {
        val offer = welcome.pushOffer
        store.setOffer(Offer(settings.value.computerId, offer?.vapid))
        return offer?.challenge?.takeIf { PushProof.challenge(it) != null }
    }

    /** Stops the computer waking the phone, which is about to forget it: tells the distributor, and the computer if it is connected. */
    suspend fun leave() {
        val challenge = heard.value.challenge
        store.setEnabled(false)
        store.subscription.value?.let { take(PushStep.Unsubscribe(it.instance)) }
        if (challenge == null) return
        store.receipt.value?.let { take(PushStep.Unregister(it.fingerprint, challenge)) }
    }

    /**
     * Looks again at what may have changed while the app was away: whether
     * the system allows notifications, the phone's key, and whether a
     * distributor that refused may take the phone now.
     */
    fun recheck() {
        allowed.value = mayNotify()
        reloadFingerprint()
        if (store.unavailable.value) {
            askedAgain.value = true
            store.setUnavailable(false)
        }
        // One the distributor never answered, as without a network, is asked again.
        val subscription = store.subscription.value
        if (subscription != null && !subscription.ready && PushPlan.wanted(currentFacts())) {
            subscribe(subscription.instance, subscription.vapid)
        }
    }

    fun setEnabled(enabled: Boolean) {
        allowed.value = mayNotify()
        askedAgain.value = false
        if (enabled) store.setUnavailable(false)
        store.setEnabled(enabled)
    }

    private fun reloadFingerprint() {
        scope.launch {
            try {
                loadKey()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "Couldn't load the phone's key", e)
            }
        }
    }

    private suspend fun loadKey(): SigningKey = withContext(io) { phoneKey() }.also { fingerprint.value = it.fingerprint }

    private suspend fun take(step: PushStep) {
        when (step) {
            is PushStep.Subscribe -> {
                store.setSubscription(Subscription(step.instance, step.vapid))
                subscribe(step.instance, step.vapid)
            }
            is PushStep.Unsubscribe -> {
                distributor.unsubscribe(step.instance)
                store.updateSubscription { it?.takeIf { current -> current.instance != step.instance } }
            }
            is PushStep.Register -> tell(step) {
                if (tellEndpoint(step.subscription, step.fingerprint, step.challenge) { computer.register(step.challenge, it) }) {
                    heard.update { it.copy(registeredOn = step.challenge) }
                }
            }
            is PushStep.Unregister -> tell(step) {
                val proof = PushProof.unregister(PushProof.challenge(step.challenge)!!, step.fingerprint)
                val signature = sign(step.fingerprint, proof) ?: return@tell
                computer.unregister(step.challenge, Call.UnregisterPush(step.fingerprint, signature))
                store.setReceipt(null)
            }
        }
    }

    /**
     * Sends the computer [subscription]'s endpoint with [send], signed for
     * the connection that drew [challenge], and keeps that it took it. False
     * when the phone's key isn't the one [fingerprint] names any more, and
     * nothing was sent. Call it holding [telling].
     */
    private suspend fun tellEndpoint(
        subscription: Subscription,
        fingerprint: String,
        challenge: String,
        send: suspend (Call.RegisterPush) -> Unit,
    ): Boolean {
        val endpoint = subscription.endpoint!!
        val p256dh = subscription.p256dh!!
        val auth = subscription.auth!!
        val proof = PushProof.register(PushProof.challenge(challenge)!!, fingerprint, endpoint, p256dh, auth)
        val signature = sign(fingerprint, proof) ?: return false
        send(Call.RegisterPush(fingerprint, endpoint, p256dh, auth, signature))
        store.setReceipt(subscription.receipt(fingerprint))
        return true
    }

    /**
     * The phone key's signature over [proof], as the computer reads it, or
     * null when the key isn't the one [fingerprint] names any more: a
     * registration made with the old key is the computer's to forget, and
     * the next is made with the new one.
     */
    private suspend fun sign(fingerprint: String, proof: ByteArray): String? {
        val key = loadKey()
        if (key.fingerprint != fingerprint) {
            Log.w(TAG, "The phone's key changed; not signing for the old one")
            return null
        }
        return withContext(io) { PushProof.ed25519(key.sign(proof)) }
    }

    private suspend fun tell(step: PushStep, request: suspend () -> Unit) {
        try {
            telling.withLock { request() }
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
                    heard.update { if (it.challenge == step.challenge) it.copy(refusal = PushPlan.refusal(e.code)) else it }
                }
            }
        } catch (e: Exception) {
            // The connection dropped; the next one tries again.
            Log.i(TAG, "Couldn't reach the computer for ${step::class.simpleName}: ${e.message}")
        }
    }

    /** What came of telling the computer the endpoint on a connection made for that. */
    enum class Told {
        /** The computer took it. */
        Taken,

        /** There is nothing to tell it, or it can't be told until the person does something. */
        Nothing,

        /** It still has to hear of it. */
        NotYet,
    }

    /** Whether the computer has yet to take the endpoint the distributor last gave. Throws when the phone's key can't be loaded. */
    suspend fun untold(): Boolean {
        allowed.value = mayNotify()
        loadKey()
        return PushPlan.untold(currentFacts())
    }

    /**
     * Tells the computer the endpoint on a connection made for that, whose
     * [welcome] it gave, as the app's own connection would: signed for this
     * connection's challenge. Throws what [send] does.
     */
    suspend fun tellOn(welcome: Welcome, send: suspend (Call.RegisterPush) -> Unit): Told {
        val challenge = heardOffer(welcome)
        return telling.withLock {
            // Read now: the app's own connection may have told it meanwhile, or the person turned this off.
            val facts = currentFacts()
            when {
                !PushPlan.untold(facts) || challenge == null -> Told.Nothing
                tellEndpoint(facts.subscription!!, facts.fingerprint!!, challenge, send) -> Told.Taken
                else -> Told.NotYet
            }
        }
    }

    /**
     * Subscribes with the distributor. Launched on its own, so a
     * change of facts the subscription itself makes doesn't cancel it.
     */
    private fun subscribe(instance: String, vapid: String) = scope.launch {
        try {
            if (!distributor.subscribe(instance, vapid)) store.setUnavailable(true)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            // The next start or recheck asks again.
            Log.w(TAG, "Couldn't subscribe with the push distributor", e)
        }
    }

    // -- From the distributor, through WakePushService ------------------------

    /** The distributor gave [instance] an endpoint, its first or a new one. Whether it is this computer's, to be told of it. */
    fun onNewEndpoint(url: String, p256dh: String?, auth: String?, instance: String): Boolean {
        var current = false
        store.updateSubscription { subscription ->
            if (subscription?.instance != instance) return@updateSubscription subscription
            current = true
            subscription.copy(endpoint = url, p256dh = p256dh, auth = auth)
        }
        if (current) {
            store.setUnavailable(false)
            askedAgain.value = false
        } else {
            scope.launch {
                try {
                    distributor.unsubscribe(instance)
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    Log.w(TAG, "Couldn't give up an endpoint no longer wanted", e)
                }
            }
        }
        return current
    }

    fun onRegistrationFailed(reason: FailedReason, instance: String) {
        Log.w(TAG, "The distributor refused the phone: $reason")
        if (store.subscription.value?.instance != instance) return
        // Without a network it is asked again when the app next starts.
        if (reason == FailedReason.NETWORK) {
            askedAgain.value = false
            return
        }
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

        /** How long before a step the phone couldn't take is tried again, doubled each time up to the longest. */
        val RETRY = 30.seconds
        val LONGEST_RETRY = 10.minutes
    }
}
