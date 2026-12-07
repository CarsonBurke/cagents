package dev.cagents.mobile.android.push

import dev.cagents.mobile.protocol.ErrorCode

/**
 * This phone's subscription with its push distributor for one computer:
 * [instance] is the computer's [dev.cagents.mobile.android.data.ConnectionSettings.computerId],
 * [vapid] the key it was made for. The endpoint and keys arrive once the
 * distributor has made it.
 */
data class Subscription(
    val instance: String,
    val vapid: String,
    val endpoint: String? = null,
    val p256dh: String? = null,
    val auth: String? = null,
) {
    val ready: Boolean get() = endpoint != null && p256dh != null && auth != null

    /** What the computer acknowledges for the phone whose key is [fingerprint]. */
    fun receipt(fingerprint: String) = Receipt(instance, fingerprint, endpoint.orEmpty())

    // The endpoint addresses this phone; it stays out of logs.
    override fun toString() = "Subscription($instance, ready=$ready)"
}

/** That the computer [instance] took the registration of [endpoint] for the phone whose key is [fingerprint]. */
data class Receipt(val instance: String, val fingerprint: String, val endpoint: String) {
    override fun toString() = "Receipt($instance, $fingerprint)"
}

/** What decides the next step; see [PushPlan.next]. */
data class PushFacts(
    /** The person's switch. */
    val enabled: Boolean,
    /** Whether the system lets the app post to its channel. */
    val allowed: Boolean,
    /** The paired computer's ID; null with none. */
    val instance: String?,
    /** The key the paired computer wakes the phone with, as it last said; null when it doesn't. */
    val vapid: String?,
    val subscription: Subscription?,
    /** Whether the distributor turned the phone down, as without Google Play services. */
    val unavailable: Boolean,
    /**
     * The challenge the paired computer drew for this connection, which
     * the phone signs to register or unregister; null while not connected.
     */
    val challenge: String?,
    /**
     * The challenge of the connection the computer last took the
     * registration on. The computer forgets a registration when the phone
     * pairs again, so the phone registers once on every connection.
     */
    val registeredOn: String?,
    /** Why the computer refused the registration on this connection; null when it hasn't. */
    val refusal: Refusal? = null,
    /** The phone's key; null until it has loaded. */
    val fingerprint: String?,
    val receipt: Receipt?,
)

sealed interface PushStep {
    /** Ask the distributor for an endpoint for [instance], signed with [vapid]. */
    data class Subscribe(val instance: String, val vapid: String) : PushStep

    /** Give up the distributor's endpoint for [instance]. */
    data class Unsubscribe(val instance: String) : PushStep

    /** Ask the computer to wake the phone at [subscription]'s endpoint, signing [challenge]. */
    data class Register(val subscription: Subscription, val fingerprint: String, val challenge: String) : PushStep

    /** Ask the computer to stop waking the phone whose key is [fingerprint], signing [challenge]. */
    data class Unregister(val fingerprint: String, val challenge: String) : PushStep
}

/** Why the computer refused a registration. */
enum class Refusal {
    /** It doesn't have this phone paired, or its key: pairing again fixes it. */
    NotPaired,

    /** It couldn't take it now, as when it can't read its settings; the next connection tries again. */
    Failed,
}

/** What Settings says of notifications. */
enum class PushStatus {
    Off,
    Blocked,
    Unavailable,
    /** Waiting for the push distributor's endpoint. */
    TurningOn,

    /** The endpoint is ready; the computer hears of it on the next connection. */
    WaitingForComputer,
    On,

    /** The computer turned the registration down; pairing again fixes it. */
    Refused,

    /** The computer couldn't take the registration; the next connection tries again. */
    Failed,
}

object PushPlan {
    /** Whether the phone should be woken: switched on, allowed, and paired with a computer that wakes phones. */
    fun wanted(facts: PushFacts): Boolean =
        facts.enabled && facts.allowed && facts.instance != null && facts.vapid != null && !facts.unavailable

    /**
     * The next step toward what [facts] call for, or null once there. The
     * distributor comes first, then the computer, which hears only while
     * connected.
     */
    fun next(facts: PushFacts): PushStep? {
        val wanted = wanted(facts)
        val subscription = facts.subscription
        val current = subscription != null && subscription.instance == facts.instance && subscription.vapid == facts.vapid
        if (subscription != null && (!wanted || !current)) return PushStep.Unsubscribe(subscription.instance)
        if (wanted && subscription == null) return PushStep.Subscribe(facts.instance!!, facts.vapid!!)
        val challenge = facts.challenge ?: return null
        val receipt = facts.receipt?.takeIf { it.instance == facts.instance }
        if (wanted) {
            val fingerprint = facts.fingerprint ?: return null
            if (subscription == null || !subscription.ready) return null
            if (receipt != subscription.receipt(fingerprint) || facts.registeredOn != challenge) {
                return PushStep.Register(subscription, fingerprint, challenge)
            }
            return null
        }
        return receipt?.let { PushStep.Unregister(it.fingerprint, challenge) }
    }

    /**
     * What a refused registration means: the computer doesn't know this
     * phone or its key, which pairing again fixes, or it couldn't take it
     * now, as when it can't read its settings or isn't offering wakes.
     */
    fun refusal(code: ErrorCode): Refusal = when (code) {
        ErrorCode.NotFound, ErrorCode.NotAllowed -> Refusal.NotPaired
        else -> Refusal.Failed
    }

    fun status(facts: PushFacts): PushStatus = when {
        !facts.enabled -> PushStatus.Off
        !facts.allowed -> PushStatus.Blocked
        facts.unavailable -> PushStatus.Unavailable
        facts.refusal == Refusal.NotPaired -> PushStatus.Refused
        facts.refusal == Refusal.Failed -> PushStatus.Failed
        // On once the computer has taken this endpoint, not just the distributor made it.
        facts.subscription?.let {
            it.ready && it.instance == facts.instance && it.vapid == facts.vapid &&
                facts.fingerprint != null && facts.receipt == it.receipt(facts.fingerprint)
        } == true -> PushStatus.On
        facts.subscription?.ready == true && facts.challenge == null -> PushStatus.WaitingForComputer
        else -> PushStatus.TurningOn
    }
}
