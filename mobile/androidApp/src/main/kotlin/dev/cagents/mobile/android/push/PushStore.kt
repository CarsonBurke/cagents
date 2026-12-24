package dev.cagents.mobile.android.push

import android.content.SharedPreferences
import dev.cagents.mobile.client.WakeLedger
import dev.cagents.mobile.client.WakeLedgerStore
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex

/** What the computer last said of push wakes: [vapid] when it wakes phones, for the computer [instance]. */
data class Offer(val instance: String, val vapid: String?)

/**
 * Notifications' saved state for one computer, in [prefs]: the person's switch, the subscription and
 * what the computer acknowledged, the wakes received, and the alerts shown.
 * The push service, the worker and the app all use one in a process.
 */
class PushStore(private val prefs: SharedPreferences) : WakeLedgerStore {
    /** Held while the computer is checked after a wake, so an older answer never shows over a newer one. */
    val checking = Mutex()

    private val _enabled = MutableStateFlow(prefs.getBoolean(ENABLED, false))
    val enabled: StateFlow<Boolean> = _enabled.asStateFlow()

    private val _offer = MutableStateFlow(readOffer())
    val offer: StateFlow<Offer?> = _offer.asStateFlow()

    private val _subscription = MutableStateFlow(readSubscription())
    val subscription: StateFlow<Subscription?> = _subscription.asStateFlow()

    private val _receipt = MutableStateFlow(readReceipt())
    val receipt: StateFlow<Receipt?> = _receipt.asStateFlow()

    private val _unavailable = MutableStateFlow(prefs.getBoolean(UNAVAILABLE, false))
    val unavailable: StateFlow<Boolean> = _unavailable.asStateFlow()

    @Synchronized
    fun setEnabled(enabled: Boolean) {
        prefs.edit().putBoolean(ENABLED, enabled).apply()
        _enabled.value = enabled
    }

    @Synchronized
    fun setOffer(offer: Offer) {
        if (offer == _offer.value) return
        prefs.edit().putString(OFFER_INSTANCE, offer.instance).putString(OFFER_VAPID, offer.vapid).apply()
        _offer.value = offer
    }

    /**
     * Written at once: the process may end straight after the distributor
     * gives a new endpoint, and the work that tells the computer reads it here.
     */
    @Synchronized
    fun setSubscription(subscription: Subscription?) {
        prefs.edit()
            .putString(SUB_INSTANCE, subscription?.instance)
            .putString(SUB_VAPID, subscription?.vapid)
            .putString(SUB_ENDPOINT, subscription?.endpoint)
            .putString(SUB_P256DH, subscription?.p256dh)
            .putString(SUB_AUTH, subscription?.auth)
            .commit()
        _subscription.value = subscription
    }

    /** Replaces the subscription with what [change] makes of it, atomically. */
    @Synchronized
    fun updateSubscription(change: (Subscription?) -> Subscription?) {
        val next = change(_subscription.value)
        if (next != _subscription.value) setSubscription(next)
    }

    @Synchronized
    fun setReceipt(receipt: Receipt?) {
        prefs.edit()
            .putString(RECEIPT_INSTANCE, receipt?.instance)
            .putString(RECEIPT_FINGERPRINT, receipt?.fingerprint)
            .putString(RECEIPT_ENDPOINT, receipt?.endpoint)
            .apply()
        _receipt.value = receipt
    }

    @Synchronized
    fun setUnavailable(unavailable: Boolean) {
        if (unavailable == _unavailable.value) return
        prefs.edit().putBoolean(UNAVAILABLE, unavailable).apply()
        _unavailable.value = unavailable
    }

    /**
     * Applies [change] to the wakes' ledger. Written at once, since the
     * process may end straight after: a wake is all a push service does.
     */
    @Synchronized
    override fun update(change: (WakeLedger) -> WakeLedger): WakeLedger {
        val ledger = WakeLedger(
            received = prefs.getLong(RECEIVED, 0),
            neededAt = prefs.getLong(NEEDED_AT, 0),
            checkedThrough = prefs.getLong(CHECKED_THROUGH, 0),
            lastCheckAt = prefs.getLong(LAST_CHECK_AT, -1).takeIf { it >= 0 },
            triedThrough = prefs.getLong(TRIED_THROUGH, 0),
        )
        val next = change(ledger)
        if (next != ledger) {
            prefs.edit()
                .putLong(RECEIVED, next.received)
                .putLong(NEEDED_AT, next.neededAt)
                .putLong(CHECKED_THROUGH, next.checkedThrough)
                .putLong(LAST_CHECK_AT, next.lastCheckAt ?: -1)
                .putLong(TRIED_THROUGH, next.triedThrough)
                .commit()
        }
        return next
    }

    /** The keys of the alerts shown while they stay pending; see [dev.cagents.mobile.client.AgentAlerts.plan]. */
    @get:Synchronized
    @set:Synchronized
    var shown: Set<String>
        get() = prefs.getStringSet(SHOWN, emptySet()).orEmpty().toSet()
        set(value) {
            prefs.edit().putStringSet(SHOWN, value).apply()
        }

    /** The keys of the alerts the person has seen in the app: the lock screen's notice is for others. */
    @get:Synchronized
    @set:Synchronized
    var seen: Set<String>
        get() = prefs.getStringSet(SEEN, emptySet()).orEmpty().toSet()
        set(value) {
            if (value != seen) prefs.edit().putStringSet(SEEN, value).apply()
        }

    /** Forgets it all, as once the computer is removed from the phone. */
    @Synchronized
    fun clear() = prefs.edit().clear().apply()

    private fun readOffer(): Offer? = prefs.getString(OFFER_INSTANCE, null)?.let { Offer(it, prefs.getString(OFFER_VAPID, null)) }

    private fun readSubscription(): Subscription? {
        val instance = prefs.getString(SUB_INSTANCE, null) ?: return null
        val vapid = prefs.getString(SUB_VAPID, null) ?: return null
        return Subscription(
            instance,
            vapid,
            prefs.getString(SUB_ENDPOINT, null),
            prefs.getString(SUB_P256DH, null),
            prefs.getString(SUB_AUTH, null),
        )
    }

    private fun readReceipt(): Receipt? {
        val instance = prefs.getString(RECEIPT_INSTANCE, null) ?: return null
        return Receipt(instance, prefs.getString(RECEIPT_FINGERPRINT, null).orEmpty(), prefs.getString(RECEIPT_ENDPOINT, null).orEmpty())
    }

    private companion object {
        const val ENABLED = "enabled"
        const val UNAVAILABLE = "unavailable"
        const val OFFER_INSTANCE = "offer.instance"
        const val OFFER_VAPID = "offer.vapid"
        const val SUB_INSTANCE = "subscription.instance"
        const val SUB_VAPID = "subscription.vapid"
        const val SUB_ENDPOINT = "subscription.endpoint"
        const val SUB_P256DH = "subscription.p256dh"
        const val SUB_AUTH = "subscription.auth"
        const val RECEIPT_INSTANCE = "receipt.instance"
        const val RECEIPT_FINGERPRINT = "receipt.fingerprint"
        const val RECEIPT_ENDPOINT = "receipt.endpoint"
        const val RECEIVED = "wakes.received"
        const val NEEDED_AT = "wakes.neededAt"
        const val CHECKED_THROUGH = "wakes.checkedThrough"
        const val LAST_CHECK_AT = "wakes.lastCheckAt"
        const val TRIED_THROUGH = "wakes.triedThrough"
        const val SHOWN = "alerts.shown"
        const val SEEN = "alerts.seen"
    }
}
