package dev.cagents.mobile.android.push

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import dev.cagents.mobile.android.graph

/**
 * Takes down a summary or the app lock's notice once the person swipes away
 * the agents' notifications they went with.
 */
class NotificationDismissedReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        try {
            context.applicationContext.graph.agentNotifications.reconcile()
        } catch (e: RuntimeException) {
            Log.w("cagents-push", "Couldn't bring the notifications in line after a dismissal", e)
        }
    }
}
