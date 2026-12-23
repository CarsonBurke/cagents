package dev.cagents.mobile.android.push

import android.util.Log
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.client.WakeCheck
import dev.cagents.mobile.client.WakeKind
import org.unifiedpush.android.connector.FailedReason
import org.unifiedpush.android.connector.PushService
import org.unifiedpush.android.connector.UnifiedPush
import org.unifiedpush.android.connector.data.PushEndpoint
import org.unifiedpush.android.connector.data.PushMessage

/**
 * Hears from the push distributor: the endpoint it made for the phone, and
 * each wake the computer sends there. A wake only says what kind of thing
 * happened; [WakeWorker] asks the computer what. [RegisterWorker] tells the
 * computer a new endpoint.
 */
class WakePushService : PushService() {
    override fun onNewEndpoint(endpoint: PushEndpoint, instance: String) {
        val link = graph.computers.byId(instance)
        // For one removed since: its messages would wake the phone for nothing.
        if (link == null) {
            UnifiedPush.unregister(this, instance)
            return
        }
        val keys = endpoint.pubKeySet
        // The app may not be open for long, or at all: the computer is told without it.
        if (link.push.onNewEndpoint(endpoint.url, keys?.pubKey, keys?.auth, instance)) RegisterWorker.enqueue(this, instance)
    }

    override fun onMessage(message: PushMessage, instance: String) {
        // Not from a computer the phone was paired with before; that registration is being undone.
        val link = graph.computers.byId(instance)?.takeIf { it.push.isCurrent(instance) } ?: return
        // Only a wake the computer encrypted, of a kind this app knows; a newer computer may send others.
        val kind = WakeKind.of(message.content.decodeToString()).takeIf { message.decrypted }
        if (kind == null) {
            Log.i(TAG, "Ignored a wake this app can't read")
            return
        }
        Log.i(TAG, "Woken: $kind")
        val ledger = link.pushStore.update { it.woken(kind) }
        WakeWorker.enqueue(this, instance, ledger.waitBeforeCheck(System.currentTimeMillis(), WakeCheck.GAP))
    }

    override fun onRegistrationFailed(reason: FailedReason, instance: String) {
        graph.computers.byId(instance)?.push?.onRegistrationFailed(reason, instance)
    }

    override fun onUnregistered(instance: String) {
        graph.computers.byId(instance)?.push?.onUnregistered(instance)
    }

    private companion object {
        const val TAG = "cagents-push"
    }
}
