package dev.cagents.mobile.android.push

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.SystemClock
import android.service.notification.StatusBarNotification
import dev.cagents.mobile.android.ConversationLinks
import dev.cagents.mobile.android.MainActivity
import dev.cagents.mobile.android.R
import dev.cagents.mobile.android.ui.asideLine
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
class AgentNotifications(
    private val context: Context,
    private val store: PushStore,
    /** How they show on a secure lock screen; see [LockScreenContent]. */
    private val lockScreen: () -> LockScreenContent = { LockScreenContent.AsSystemDecides },
) {
    private val manager = context.getSystemService(NotificationManager::class.java)

    /** An agent's notification as just posted, under [id]. */
    private class Recent(val key: String, val id: Int, val notification: Notification)

    /** Agents' notifications posted moments ago, which Android may not list yet. */
    private val settling = Settling<Recent>(SETTLE_MILLIS) { SystemClock.elapsedRealtime() }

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
    fun show(computer: String, sessions: List<Session>, notices: List<Notice>, seenInApp: Set<String>) {
        val posted = posted(computer)
        val plan = AgentAlerts.plan(AgentAlerts.of(sessions, notices), posted, store.shown, seenInApp)
        var content = lockScreen()
        var quiet = false
        while (true) {
            plan.cancel.forEach { cancelAgent(computer, it) }
            plan.post.forEach { post(computer, it, content, quiet) }
            reconcile(computer, posted.mapTo(HashSet()) { it.session } - plan.cancel.toSet() + plan.post.map { it.alert.session }, content)
            // The app lock turned on or off meanwhile; what was just posted
            // may not be among the active notifications yet for the
            // switch to find, so post it again under the new rule.
            val now = lockScreen()
            if (now == content) break
            content = now
            quiet = true
        }
        store.shown = plan.shown
        manager.cancel(computer, UNKNOWN)
    }

    /**
     * Takes down what no longer needs the person, as the app sees it while
     * open, without posting anything: the app shows the rest itself.
     */
    @Synchronized
    fun withdraw(computer: String, sessions: List<Session>, notices: List<Notice>) {
        val posted = posted(computer)
        val shown = store.shown
        val cancelled = if (posted.isEmpty() && shown.isEmpty()) {
            emptySet()
        } else {
            val alerts = AgentAlerts.of(sessions, notices)
            val plan = AgentAlerts.plan(alerts, posted, shown)
            plan.cancel.forEach { cancelAgent(computer, it) }
            store.shown = AgentAlerts.retainShown(alerts, shown)
            plan.cancel.toSet()
        }
        reconcile(computer, posted.mapTo(HashSet()) { it.session } - cancelled, lockScreen())
        // The app has the computer's own list, so "an agent needs you, open
        // cagents to see which" has been answered: it shows which.
        manager.cancel(computer, UNKNOWN)
    }

    /**
     * Takes down [session]'s notification: the person opened its
     * conversation, perhaps from the notification, which is gone already.
     */
    @Synchronized
    fun opened(computer: String, session: String) {
        val posted = posted(computer)
        cancelAgent(computer, session)
        reconcile(computer, posted.mapTo(HashSet()) { it.session } - session, lockScreen())
    }

    /**
     * Brings every computer's summary and notice in line with the agents'
     * notifications still showing, as after the person dismissed or opened
     * some from the shade, which tells the app nothing.
     */
    @Synchronized
    fun reconcile() {
        val content = lockScreen()
        val active = manager.activeNotifications
        val showing = agentsShowing(active)
        val computers = showing.keys + active.filter { it.id in CHROME }.mapNotNull { it.tag }
        computers.forEach { reconcile(it, showing[it].orEmpty(), content) }
    }

    /**
     * The person swiped away the agent's notification tagged [tag], or with
     * none, the summary: it no longer shows, even if Android hadn't listed it
     * yet, so its summary and notice may go too.
     */
    @Synchronized
    fun dismissed(tag: String?) {
        if (tag != null) settling.gone(tag)
        reconcile()
    }

    /**
     * Says an agent needs the person without saying which, when a wake
     * said so and the phone couldn't reach the computer to ask. It says
     * nothing more on the lock screen either. [inApp] when cagents is open,
     * which shows which once it reaches the computer.
     *
     * Nothing shows once [offline] stops holding: the app's connection went
     * live, and [withdraw], which takes this down, runs or ran for it. It's
     * checked under [withdraw]'s lock, so this can't come after it.
     */
    @Synchronized
    fun showUnknown(computer: String, inApp: Boolean, offline: () -> Boolean) {
        if (!offline()) return
        manager.notify(
            computer,
            UNKNOWN,
            builder(AGENTS)
                .setContentTitle(NEEDS_YOU)
                .setContentText(
                    if (inApp) "cagents shows which once it reaches your computer." else "Open cagents to see which.",
                )
                .setVisibility(Notification.VISIBILITY_PUBLIC)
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
            .filter { it.id in AGENTS_IDS || it.id in CHROME || it.id == UNKNOWN }
            .forEach { manager.cancel(it.tag, it.id) }
        settling.current().keys.forEach { tag -> AGENTS_IDS.forEach { manager.cancel(tag, it) } }
        settling.clear()
        store.shown = emptySet()
    }

    /** What shows while a woken check runs as a foreground service, before Android 12. */
    fun checking(): Notification = builder(CHECKING)
        .setContentTitle("Checking your agents")
        .setOngoing(true)
        .build()

    /**
     * Shows what is posted under the current [lockScreen] rule, as after
     * the app lock is turned on or off, without alerting again.
     *
     * Each notification moves to the rule's own ID rather than being
     * updated in place: Android drops updates past a few a second from one
     * app, which would leave some showing their full text on the lock
     * screen, but never drops a new notification.
     *
     * It also repairs any left under the other rule's ID, as when the
     * process died partway through a switch, so it runs whenever the app
     * comes to the foreground too.
     */
    @Synchronized
    fun applyLockScreen() {
        val content = lockScreen()
        val active = manager.activeNotifications
        val other = agentId(content.other())
        val listed = active.filter { it.id == other }.associate { it.tag to it.notification }
        // Posted under the other rule moments ago, as by a quick toggle back.
        val unlisted = settling.current()
            .filter { (tag, recent) -> recent.id == other && tag !in listed }
            .mapValues { it.value.notification }
        (listed + unlisted).forEach { (tag, notification) ->
            val rebuilt = Notification.Builder.recoverBuilder(context, notification)
                .setOnlyAlertOnce(true)
                .setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY)
                .onLockScreen(content)
                .build()
            manager.notify(tag, agentId(content), rebuilt)
            manager.cancel(tag, other)
            rebuilt.extras.getString(KEY)?.let { settling.posted(tag, Recent(it, agentId(content), rebuilt)) }
        }
        val showing = agentsShowing(active)
        val computers = showing.keys + active.filter { it.id in CHROME }.mapNotNull { it.tag }
        computers.forEach { reconcile(it, showing[it].orEmpty(), content) }
    }

    /**
     * [computer]'s agents' notifications showing now, including those just
     * posted that Android doesn't list yet; another computer's are taken down.
     */
    private fun posted(computer: String): List<PostedAlert> {
        val prefix = "$computer/"
        val active = manager.activeNotifications
        val listed = active.filter { it.id in AGENTS_IDS }.mapNotNull { posted ->
            val tag = posted.tag.orEmpty()
            val key = posted.notification.extras.getString(KEY)
            if (!tag.startsWith(prefix) || key == null) {
                manager.cancel(posted.tag, posted.id)
                settling.gone(tag)
                return@mapNotNull null
            }
            PostedAlert(tag.removePrefix(prefix), key)
        }
        active
            .filter { (it.id in CHROME || it.id == UNKNOWN) && it.tag != computer }
            .forEach { manager.cancel(it.tag, it.id) }
        val sessions = listed.mapTo(HashSet()) { it.session }
        val unlisted = settling.current().mapNotNull { (tag, recent) ->
            if (!tag.startsWith(prefix)) {
                manager.cancel(tag, recent.id)
                settling.gone(tag)
                return@mapNotNull null
            }
            tag.removePrefix(prefix).takeIf { it !in sessions }?.let { PostedAlert(it, recent.key) }
        }
        return listed + unlisted
    }

    /** The sessions whose notifications show, by computer, including those just posted. */
    private fun agentsShowing(active: Array<StatusBarNotification>): Map<String, Set<String>> =
        (active.filter { it.id in AGENTS_IDS }.mapNotNull { it.tag } + settling.current().keys)
            .mapNotNull { tag -> tag.split('/', limit = 2).takeIf { it.size == 2 } }
            .groupBy({ it[0] }, { it[1] })
            .mapValues { it.value.toSet() }

    private fun cancelAgent(computer: String, session: String) {
        val tag = tag(computer, session)
        AGENTS_IDS.forEach { manager.cancel(tag, it) }
        settling.gone(tag)
    }

    private fun post(computer: String, post: AlertPost, content: LockScreenContent, quiet: Boolean) {
        val alert = post.alert
        val entry = alert.entry
        val session = entry.session ?: return
        val silent = quiet || !post.alerting
        val text = when (alert.kind) {
            // Without the request's own words, the newest aside says what came.
            AlertKind.NeedsYou -> entry.detail
                ?: listOfNotNull(askHeadline(entry.ask), entry.asides.firstOrNull()?.let(::asideLine)).joinToString(" · ")
            AlertKind.Failed -> entry.detail?.let { "Failed: $it" } ?: askHeadline(entry.ask)
        }
        // The request leads; expanded, what else came while it waited follows.
        val expanded = if (entry.detail == null) {
            (listOf(askHeadline(entry.ask)) + entry.asides.map(::asideLine)).joinToString("\n")
        } else {
            (listOf(text) + entry.asides.map(::asideLine)).joinToString("\n")
        }
        val notification = builder(AGENTS)
            .setContentTitle(sessionTitle(session))
            .setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(expanded))
            .onLockScreen(content)
            // A notification posted again under the other rule's ID is new
            // to Android, which would alert for it whatever setOnlyAlertOnce
            // says; as a group's child that defers to its summary, it doesn't.
            .setOnlyAlertOnce(silent)
            .apply { if (silent) setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY) }
            .setGroup(group(computer))
            // Agents waiting on the person before failed runs, and each
            // dated by its agent rather than by the wake that re-posted it.
            .setSortKey(if (alert.kind == AlertKind.NeedsYou) "0" else "1")
            .apply { session.activeAt?.let { setWhen(minOf(it, System.currentTimeMillis())).setShowWhen(true) } }
            .setAutoCancel(true)
            .setContentIntent(ConversationLinks.pendingIntent(context, computer, session.id))
            .setDeleteIntent(onDismissed(tag(computer, session.id)))
            .addExtras(Bundle().apply { putString(KEY, alert.key) })
            .build()
        val tag = tag(computer, session.id)
        manager.notify(tag, agentId(content), notification)
        manager.cancel(tag, agentId(content.other()))
        settling.posted(tag, Recent(alert.key, agentId(content), notification))
    }

    /**
     * Shows [computer]'s summary and notice as [AgentsChrome] says for the
     * agents [showing], posting only what changed: this runs on every update
     * the app sees while open.
     */
    private fun reconcile(computer: String, showing: Set<String>, content: LockScreenContent) {
        val chrome = AgentsChrome.of(showing.size, content)
        val active = manager.activeNotifications.filter { it.tag == computer }
        val title = chrome.summary
        if (title == null) {
            manager.cancel(computer, SUMMARY)
        } else if (active.none { it.id == SUMMARY && it.notification.extras.getString(Notification.EXTRA_TITLE) == title }) {
            // One ID under either rule: taking a summary down takes its
            // group with it, the agents' notifications just posted again
            // under the other rule too. It says no more than how many.
            manager.notify(
                computer,
                SUMMARY,
                builder(AGENTS)
                    .setContentTitle(title)
                    .onLockScreen(LockScreenContent.AsSystemDecides)
                    .setGroup(group(computer))
                    .setGroupSummary(true)
                    .setGroupAlertBehavior(Notification.GROUP_ALERT_CHILDREN)
                    .setOnlyAlertOnce(true)
                    .setContentIntent(openApp())
                    .setDeleteIntent(onDismissed())
                    .setAutoCancel(true)
                    .build(),
            )
        }
        if (!chrome.notice) {
            manager.cancel(computer, LOCKED_NOTICE)
        } else if (active.none { it.id == LOCKED_NOTICE }) {
            showLockedNotice(computer)
        }
    }

    /**
     * With [LockScreenContent.AsSystemDecides] an agent's notification is
     * private, so Android's lock-screen setting decides whether a secure
     * lock screen shows it or only that an agent needs the person. With
     * [LockScreenContent.NeedsYouOnly] it is secret there, and [reconcile]
     * adds a public notice that says only that.
     */
    private fun Notification.Builder.onLockScreen(content: LockScreenContent) = when (content) {
        LockScreenContent.AsSystemDecides -> setVisibility(Notification.VISIBILITY_PRIVATE)
            .setPublicVersion(builder(AGENTS).setContentTitle(NEEDS_YOU).build())
        LockScreenContent.NeedsYouOnly -> setVisibility(Notification.VISIBILITY_SECRET).setPublicVersion(null)
    }

    /**
     * What a secure lock screen shows of [computer]'s agents under the app
     * lock. Android hides a group there when its notifications are secret,
     * summary and all, even with a public one among them, so this stands
     * apart in a group of its own, where a child doesn't alert: the agents'
     * notifications do.
     */
    private fun showLockedNotice(computer: String) {
        manager.notify(
            computer,
            LOCKED_NOTICE,
            builder(AGENTS)
                .setContentTitle(NEEDS_YOU)
                // Unlocked, it sits beside the agents' own notifications;
                // this says why.
                .setContentText("Details are hidden on the lock screen.")
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setGroup("locked/$computer")
                .setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY)
                .setOnlyAlertOnce(true)
                .setContentIntent(openApp())
                // It goes with the agents' notifications, not when tapped:
                // the app coming to the foreground would only post it again.
                .setAutoCancel(false)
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

    /**
     * Tells the app the person swiped a notification away, an agent's by
     * its [tag]; see [NotificationDismissedReceiver]. The tag is the
     * intent's data, so each agent's is an intent of its own.
     */
    private fun onDismissed(tag: String? = null): PendingIntent = PendingIntent.getBroadcast(
        context,
        0,
        Intent(context, NotificationDismissedReceiver::class.java)
            .apply { if (tag != null) data = Uri.fromParts(DISMISSED_SCHEME, tag, null) },
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    companion object {
        const val AGENTS = "agents"
        const val CHECKING = "checking"

        /**
         * The IDs, under the computer's tag (agents' under the computer's
         * and the session's). An agent's notification has one for either
         * [LockScreenContent].
         */
        private const val AGENT = 1
        private const val SUMMARY = 2
        private const val UNKNOWN = 3
        private const val LOCKED_NOTICE = 5
        private const val AGENT_SECRET = 6

        /** The foreground service's while a check runs. */
        const val CHECKING_ID = 4

        private val AGENTS_IDS = setOf(AGENT, AGENT_SECRET)
        private val CHROME = setOf(SUMMARY, LOCKED_NOTICE)

        private const val KEY = "dev.cagents.mobile.alert"

        /** The data of an agent's delete intent, which carries its tag. */
        const val DISMISSED_SCHEME = "cagents-dismissed"

        /** Longer than Android holds a new notification back for its notification assistant. */
        private const val SETTLE_MILLIS = 2_000L
        private const val NEEDS_YOU = AgentsChrome.NEEDS_YOU

        fun tag(computer: String, session: String) = "$computer/$session"

        private fun group(computer: String) = "agents/$computer"

        private fun agentId(content: LockScreenContent) = when (content) {
            LockScreenContent.AsSystemDecides -> AGENT
            LockScreenContent.NeedsYouOnly -> AGENT_SECRET
        }

        private fun LockScreenContent.other() = when (this) {
            LockScreenContent.AsSystemDecides -> LockScreenContent.NeedsYouOnly
            LockScreenContent.NeedsYouOnly -> LockScreenContent.AsSystemDecides
        }
    }
}
