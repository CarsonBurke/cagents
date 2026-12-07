package dev.cagents.mobile.android.push

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Bundle
import dev.cagents.mobile.android.ConversationLinks
import dev.cagents.mobile.android.MainActivity
import dev.cagents.mobile.android.R
import dev.cagents.mobile.android.ui.askHeadline
import dev.cagents.mobile.android.ui.sessionTitle
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.AlertKind
import dev.cagents.mobile.client.AlertPost
import dev.cagents.mobile.client.PostedAlert
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.Session

/**
 * The notifications about a computer's agents: one for each session that
 * needs the person or whose run failed, tagged with the computer and the
 * session, grouped under a summary.
 */
class AgentNotifications(private val context: Context, private val store: PushStore) {
    private val manager = context.getSystemService(NotificationManager::class.java)

    /** Makes the channels, or renames them for an update; the system keeps the person's choices. */
    fun createChannels() {
        manager.createNotificationChannels(
            listOf(
                NotificationChannel(AGENTS, "Agents need you", NotificationManager.IMPORTANCE_HIGH).apply {
                    description = "When an agent waits for your answer or a run fails"
                },
                NotificationChannel(CHECKING, "Checking your agents", NotificationManager.IMPORTANCE_LOW).apply {
                    description = "Shown for a moment on some phones while cagents asks your computer what changed"
                    setShowBadge(false)
                },
            ),
        )
    }

    /** Whether the system lets the app post about its agents: notifications are allowed, and their channel isn't off. */
    val allowed: Boolean
        get() = manager.areNotificationsEnabled() &&
            manager.getNotificationChannel(AGENTS)?.importance != NotificationManager.IMPORTANCE_NONE

    /**
     * Brings the notifications for [computer], a computer ID, in line with
     * its [sessions] and [notices], and takes down any other computer's.
     */
    @Synchronized
    fun show(computer: String, sessions: List<Session>, notices: List<Notice>) {
        val posted = posted(computer)
        val plan = AgentAlerts.plan(AgentAlerts.of(sessions, notices), posted, store.shown)
        plan.cancel.forEach { manager.cancel(tag(computer, it), AGENT) }
        plan.post.forEach { post(computer, it) }
        store.shown = plan.shown
        manager.cancel(computer, UNKNOWN)
        summarize(computer, posted.map { it.session }.toSet() - plan.cancel.toSet() + plan.post.map { it.alert.session })
    }

    /**
     * Takes down what no longer needs the person, as the app sees it while
     * open, without posting anything: the app shows the rest itself.
     */
    @Synchronized
    fun withdraw(computer: String, sessions: List<Session>, notices: List<Notice>) {
        val posted = posted(computer)
        val shown = store.shown
        if (posted.isEmpty() && shown.isEmpty()) return
        val plan = AgentAlerts.plan(AgentAlerts.of(sessions, notices), posted, shown)
        plan.cancel.forEach { manager.cancel(tag(computer, it), AGENT) }
        // Only what showed stays shown; what the app showed instead may still alert later.
        store.shown = shown intersect plan.shown
        if (plan.cancel.isNotEmpty()) summarize(computer, posted.map { it.session }.toSet() - plan.cancel.toSet())
    }

    /** Takes down [session]'s notification: the person opened its conversation. */
    @Synchronized
    fun opened(computer: String, session: String) {
        val posted = posted(computer)
        if (posted.none { it.session == session }) return
        manager.cancel(tag(computer, session), AGENT)
        summarize(computer, posted.map { it.session }.toSet() - session)
    }

    /**
     * Says an agent needs the person without saying which, when a wake
     * said so and the phone couldn't reach the computer to ask.
     */
    fun showUnknown(computer: String) {
        manager.notify(
            computer,
            UNKNOWN,
            builder(AGENTS)
                .setContentTitle(NEEDS_YOU)
                .setContentText("Open cagents to see which.")
                .setContentIntent(openApp())
                .setAutoCancel(true)
                .setOnlyAlertOnce(true)
                .build(),
        )
    }

    /** Takes down every agent's notification, for any computer. */
    @Synchronized
    fun clear() {
        manager.activeNotifications
            .filter { it.id == AGENT || it.id == SUMMARY || it.id == UNKNOWN }
            .forEach { manager.cancel(it.tag, it.id) }
        store.shown = emptySet()
    }

    /** What shows while a woken check runs as a foreground service, before Android 12. */
    fun checking(): Notification = builder(CHECKING)
        .setContentTitle("Checking your agents")
        .setOngoing(true)
        .build()

    /** [computer]'s agents' notifications showing now; another computer's are taken down. */
    private fun posted(computer: String): List<PostedAlert> {
        val prefix = "$computer/"
        return manager.activeNotifications.filter { it.id == AGENT }.mapNotNull { posted ->
            val tag = posted.tag.orEmpty()
            val key = posted.notification.extras.getString(KEY)
            if (!tag.startsWith(prefix) || key == null) {
                manager.cancel(posted.tag, AGENT)
                return@mapNotNull null
            }
            PostedAlert(tag.removePrefix(prefix), key)
        }.also {
            manager.activeNotifications
                .filter { (it.id == SUMMARY || it.id == UNKNOWN) && it.tag != computer }
                .forEach { manager.cancel(it.tag, it.id) }
        }
    }

    private fun post(computer: String, post: AlertPost) {
        val alert = post.alert
        val entry = alert.entry
        val session = entry.session ?: return
        val text = when (alert.kind) {
            AlertKind.NeedsYou -> entry.detail ?: askHeadline(entry.ask)
            AlertKind.Failed -> entry.detail?.let { "Failed: $it" } ?: askHeadline(entry.ask)
        }
        val notification = builder(AGENTS)
            .setContentTitle(sessionTitle(session))
            .setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(text))
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setPublicVersion(builder(AGENTS).setContentTitle(NEEDS_YOU).build())
            .setOnlyAlertOnce(!post.alerting)
            .setGroup(group(computer))
            // Agents waiting on the person before failed runs, and each
            // dated by its agent rather than by the wake that re-posted it.
            .setSortKey(if (alert.kind == AlertKind.NeedsYou) "0" else "1")
            .apply { session.activeAt?.let { setWhen(minOf(it, System.currentTimeMillis())).setShowWhen(true) } }
            .setAutoCancel(true)
            .setContentIntent(ConversationLinks.pendingIntent(context, computer, session.id))
            .addExtras(Bundle().apply { putString(KEY, alert.key) })
            .build()
        manager.notify(tag(computer, session.id), AGENT, notification)
    }

    /** Shows the group's summary while [showing] has a session, which a bundle of them collapses to. */
    private fun summarize(computer: String, showing: Set<String>) {
        if (showing.isEmpty()) {
            manager.cancel(computer, SUMMARY)
            return
        }
        val count = showing.size
        manager.notify(
            computer,
            SUMMARY,
            builder(AGENTS)
                .setContentTitle(if (count == 1) NEEDS_YOU else "$count agents need you")
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(builder(AGENTS).setContentTitle(NEEDS_YOU).build())
                .setGroup(group(computer))
                .setGroupSummary(true)
                .setGroupAlertBehavior(Notification.GROUP_ALERT_CHILDREN)
                .setOnlyAlertOnce(true)
                .setContentIntent(openApp())
                .setAutoCancel(true)
                .build(),
        )
    }

    private fun builder(channel: String) = Notification.Builder(context, channel).setSmallIcon(R.drawable.ic_notification)

    private fun openApp(): PendingIntent = PendingIntent.getActivity(
        context,
        0,
        Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    companion object {
        const val AGENTS = "agents"
        const val CHECKING = "checking"

        /** The IDs, under the computer's tag (agents' under the computer's and the session's). */
        private const val AGENT = 1
        private const val SUMMARY = 2
        private const val UNKNOWN = 3

        /** The foreground service's while a check runs. */
        const val CHECKING_ID = 4

        private const val KEY = "dev.cagents.mobile.alert"
        private const val NEEDS_YOU = "An agent needs you"

        fun tag(computer: String, session: String) = "$computer/$session"

        private fun group(computer: String) = "agents/$computer"
    }
}
