package dev.cagents.mobile.android.push

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.service.notification.StatusBarNotification
import dev.cagents.mobile.android.ConversationLinks
import dev.cagents.mobile.android.MainActivity
import dev.cagents.mobile.android.R
import dev.cagents.mobile.android.ui.asideLine
import dev.cagents.mobile.android.ui.askHeadline
import dev.cagents.mobile.android.ui.sessionPlace
import dev.cagents.mobile.android.ui.sessionTitle
import dev.cagents.mobile.client.AgentAlert
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.AlertKind
import dev.cagents.mobile.client.AlertPost
import dev.cagents.mobile.client.AttentionEntry
import dev.cagents.mobile.client.NotifiedAnswer
import dev.cagents.mobile.client.OUT_OF_USAGE
import dev.cagents.mobile.client.PostedAlert
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.Session

/** What [entry] says of its agent before any details. */
private fun alertHeadline(entry: AttentionEntry): String = if (entry.outOfUsage) OUT_OF_USAGE else askHeadline(entry.ask)

/** What [alert]'s notification says under the conversation's name. */
internal fun alertText(alert: AgentAlert): String {
    val entry = alert.entry
    return when (alert.kind) {
        // Without the request's own words, the newest aside says what came.
        AlertKind.NeedsYou -> entry.detail
            ?: listOfNotNull(alertHeadline(entry), entry.asides.firstOrNull()?.let(::asideLine)).joinToString(" · ")
        AlertKind.Failed -> listOfNotNull(alertHeadline(entry), entry.detail).joinToString(": ")
    }
}

/**
 * The notifications about a computer's agents: one for each session that
 * needs the person or whose run failed, tagged with the computer and the
 * session, grouped under a summary.
 */
class AgentNotifications(
    private val context: Context,
    /** What the phone keeps of a computer's notifications, by computer ID; null for one it no longer has. */
    private val storeOf: (computer: String) -> PushStore?,
    /** What to call a computer, by its ID. */
    private val nameOf: (computer: String) -> String?,
    /** Whether the phone has several, so each notification says which. */
    private val several: () -> Boolean,
    /** Whether the app shows what waits: it is open, and past its lock. */
    private val inApp: () -> Boolean,
    /** How they show on a secure lock screen; see [LockScreenContent]. */
    private val lockScreen: () -> LockScreenContent = { LockScreenContent.AsSystemDecides },
) {
    private val manager = context.getSystemService(NotificationManager::class.java)

    /** An agent's notification as just posted, under [id]. */
    private class Recent(val key: String, val id: Int, val notification: Notification)

    /** Agents' notifications posted moments ago, which Android may not list yet. */
    private val settling = Settling<Recent>(SETTLE_MILLIS) { SystemClock.elapsedRealtime() }

    /** The answers on their way, so none is offered again meanwhile. */
    private val onTheirWay = OnTheirWay<Showing>()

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
     * its [sessions] and [notices].
     */
    @Synchronized
    fun show(computer: String, sessions: List<Session>, notices: List<Notice>, seenInApp: Set<String>) {
        val store = storeOf(computer) ?: return
        val posted = posted(computer)
        val plan = AgentAlerts.plan(AgentAlerts.of(sessions, notices), posted, store.shown, seenInApp)
        val showing = posted.associate { it.session to it.key } - plan.cancel.toSet() + plan.post.map { it.alert.session to it.alert.key }
        store.seen = AgentAlerts.retainSeen(store.seen, showing.values) + AgentAlerts.seenBefore(plan.post, posted, seenInApp)
        var content = lockScreen()
        var quiet = false
        while (true) {
            plan.cancel.forEach { cancelAgent(computer, it) }
            plan.post.forEach { post(computer, it, content, quiet) }
            reconcile(computer, showing.keys, content)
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
        val store = storeOf(computer) ?: return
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
        val left = posted.filter { it.session !in cancelled }
        // Attention lists them, from the computer itself.
        if (inApp()) store.seen = left.mapTo(HashSet()) { it.key }
        reconcile(computer, left.mapTo(HashSet()) { it.session }, lockScreen())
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
        if (!offline() || storeOf(computer) == null) return
        val name = nameOf(computer)
        val locked = if (lockScreen() == LockScreenContent.NeedsYouOnly) LockedNotice.of(name, asks = true) else null
        manager.notify(
            computer,
            UNKNOWN,
            builder(AGENTS)
                .setContentTitle(
                    when {
                        locked != null -> locked.title
                        name != null && several() -> "An agent on $name needs you"
                        else -> NEEDS_YOU
                    },
                )
                .setContentText(
                    when {
                        locked != null -> locked.text
                        inApp -> "cagents shows which once it reaches your computer."
                        else -> "Open cagents to see which."
                    },
                )
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setContentIntent(ConversationLinks.attentionIntent(context, computer))
                .setAutoCancel(true)
                .setOnlyAlertOnce(true)
                .build(),
        )
    }

    /** Takes down every notification about [computer]'s agents. */
    @Synchronized
    fun clear(computer: String) {
        val prefix = tag(computer, "")
        manager.activeNotifications
            .filter { it.id in AGENTS_IDS && it.tag.orEmpty().startsWith(prefix) }
            .mapTo(HashSet()) { it.tag }
            .plus(settling.current().keys.filter { it.startsWith(prefix) })
            .forEach { cancelAgent(computer, it.removePrefix(prefix)) }
        (CHROME + UNKNOWN).forEach { manager.cancel(computer, it) }
        storeOf(computer)?.run {
            shown = emptySet()
            seen = emptySet()
        }
    }

    /**
     * Has every notification showing say which computer it is about, or not,
     * as after the phone was paired with a second one or a computer was
     * renamed. Nothing alerts again.
     */
    @Synchronized
    fun applyNames() {
        val content = lockScreen()
        val active = manager.activeNotifications
        for (posted in active) {
            val tag = posted.tag ?: continue
            if (posted.id !in AGENTS_IDS && posted.id !in CHROME) continue
            val computer = tag.substringBefore('/')
            if (posted.id == LOCKED_NOTICE) {
                showLockedNotice(computer, unseen(computer, agentsShowing(active)[computer].orEmpty(), active), active)
                continue
            }
            if (posted.notification.extras.getString(Notification.EXTRA_SUB_TEXT) == labelOf(computer)) continue
            val rebuilt = Notification.Builder.recoverBuilder(context, posted.notification)
                .setSubText(labelOf(computer))
                .onLockScreen(content, labelOf(computer))
                .setOnlyAlertOnce(true)
                .build()
            manager.notify(tag, posted.id, rebuilt)
        }
    }

    /** [computer]'s name where notifications say it; null with only one. */
    private fun labelOf(computer: String): String? = if (several()) nameOf(computer) else null

    /** What came of tapping an answer. */
    enum class Tapped {
        /** Its notification says it is on its way: send it. */
        Taken,

        /** One to the same request is on its way already, and is the one that counts. */
        AlreadyAnswering,

        /** No notification asks for it any more. */
        NoLongerAsked,
    }

    /**
     * The person tapped [answer]. Once taken, its notification says so and
     * offers nothing meanwhile.
     */
    @Synchronized
    fun tapped(answer: NotifiedAnswer): Tapped {
        val tag = tag(answer.computer, answer.session)
        if (beingAnswered(tag, answer.token)) return Tapped.AlreadyAnswering
        val shown = offering(tag, answer.token) ?: return Tapped.NoLongerAsked
        answering(tag, answer, shown)
        return Tapped.Taken
    }

    /** Says [why] [answer], tapped, can't be sent as things are, unless one to the same request is on its way. */
    @Synchronized
    fun notTaken(answer: NotifiedAnswer, why: String) {
        if (!beingAnswered(tag(answer.computer, answer.session), answer.token)) notAnswered(answer, why, again = true)
    }

    /**
     * [answer], tapped before, is being sent: this says so again if the app
     * was started again since. The person may have swiped it away by then,
     * which takes nothing back.
     */
    @Synchronized
    fun sending(answer: NotifiedAnswer) {
        val tag = tag(answer.computer, answer.session)
        if (!onTheirWay.has(tag, answer.token)) answering(tag, answer, offering(tag, answer.token))
    }

    private fun answering(tag: String, answer: NotifiedAnswer, shown: Showing?) {
        onTheirWay.begin(tag, answer.token, shown)
        if (shown == null) return
        again(shown, "Sending \u201c${answer.answer.label}\u201d\u2026") {
            addExtras(Bundle().apply { putString(SENDING, answer.encode()) })
            setProgress(0, 0, true).setOnlyAlertOnce(true).setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY)
        }
    }

    /**
     * Whether an answer to the request [token] is on its way: as this
     * process knows, or as the notification says, when one before it took
     * the answer. The notification is believed only while that answer would
     * still be sent, in case it never got as far as being queued.
     */
    private fun beingAnswered(tag: String, token: String): Boolean = onTheirWay.has(tag, token) ||
        showing(tag)?.notification?.extras?.getString(SENDING)?.let(NotifiedAnswer::decode)
            ?.let { it.token == token && !it.expired(System.currentTimeMillis()) } == true

    /** The computer took [answer]: its notification goes, unless it asks for something else by now. */
    @Synchronized
    fun answered(answer: NotifiedAnswer) {
        val tag = tag(answer.computer, answer.session)
        onTheirWay.end(tag, answer.token)
        if (offering(tag, answer.token) == null) return
        val others = posted(answer.computer).mapTo(HashSet()) { it.session } - answer.session
        cancelAgent(answer.computer, answer.session)
        reconcile(answer.computer, others, lockScreen())
    }

    /**
     * Says [why] [answer] wasn't taken, or may not have been, in its
     * notification, alerting: the person has likely looked away by now,
     * believing it was. [again] when it can be given again, which takes
     * reading the request again: what pops up says only [why].
     */
    @Synchronized
    fun notAnswered(answer: NotifiedAnswer, why: String, again: Boolean) {
        val tag = tag(answer.computer, answer.session)
        val kept = onTheirWay.end(tag, answer.token)
        val shown = showing(tag) ?: kept ?: return
        // It asks for something else by now.
        if (!shown.asks(answer.token)) return
        again(shown, why) {
            addExtras(
                Bundle().apply {
                    putBoolean(DIRECT, false)
                    putString(SENDING, null)
                },
            )
            if (again) offer(offers(shown.notification), direct = false)
            setProgress(0, 0, false).setOnlyAlertOnce(false).setGroupAlertBehavior(Notification.GROUP_ALERT_ALL)
        }
        // It alerts for the lock screen too, though the request was seen.
        storeOf(answer.computer)?.let { store ->
            shown.notification.extras.getString(KEY)?.let { store.seen = AgentAlerts.unsee(store.seen, it) }
        }
        // Swiped away meanwhile, its summary went too.
        reconcile(answer.computer, posted(answer.computer).mapTo(HashSet()) { it.session }, lockScreen())
    }

    /** An agent's notification under [tag], showing or just posted. */
    private class Showing(val tag: String, val notification: Notification)

    /** The notification showing under [tag]. */
    private fun showing(tag: String): Showing? =
        manager.activeNotifications.firstOrNull { it.tag == tag && it.id in AGENTS_IDS }?.let { Showing(tag, it.notification) }
            ?: settling.current()[tag]?.let { Showing(tag, it.notification) }

    /** The notification under [tag] that asks for the request [token], if it still shows. */
    private fun offering(tag: String, token: String): Showing? = showing(tag)?.takeIf { it.asks(token) }

    private fun Showing.asks(token: String): Boolean = offers(notification).any { it.token == token }

    /**
     * Posts [shown] again with [says] above what it asks, offering nothing
     * but what [change] adds. The app lock may have been turned on or off
     * since, so it follows the rule of now, under that rule's ID.
     */
    private fun again(shown: Showing, says: String, change: Notification.Builder.() -> Unit) {
        val asked = shown.notification.extras.getString(ASKED).orEmpty()
        val content = lockScreen()
        val rebuilt = Notification.Builder.recoverBuilder(context, shown.notification)
            .setContentText(says)
            .setStyle(Notification.BigTextStyle().bigText("$says\n$asked"))
            .setActions()
            .onLockScreen(content, labelOf(shown.tag.substringBefore('/')))
            .apply(change)
            .build()
        manager.notify(shown.tag, agentId(content), rebuilt)
        manager.cancel(shown.tag, agentId(content.other()))
        rebuilt.extras.getString(KEY)?.let { settling.posted(shown.tag, Recent(it, agentId(content), rebuilt)) }
    }

    /** What [notification] was posted to offer, kept with it since the app may not be running when that is asked. */
    private fun offers(notification: Notification): List<NotifiedAnswer> =
        notification.extras.getStringArray(OFFERS).orEmpty().mapNotNull(NotifiedAnswer::decode)

    /** Adds the answers [notification] was posted to offer, as the app lock now has them given. */
    private fun Notification.Builder.offer(notification: Notification): Notification.Builder =
        offer(offers(notification), notification.extras.getBoolean(DIRECT))

    /** Offers [answers] as its buttons when [direct], or else one that shows the whole request with them. */
    private fun Notification.Builder.offer(answers: List<NotifiedAnswer>, direct: Boolean): Notification.Builder {
        val locks = lockScreen() == LockScreenContent.NeedsYouOnly
        val buttons = when {
            answers.isEmpty() -> emptyList()
            direct -> answers.map { it.answer.label to NotificationAnswers.give(context, it, locks) }
            else -> listOf("Review" to NotificationAnswers.review(context, answers.first()))
        }
        val actions = buttons.map { (label, does) ->
            Notification.Action.Builder(null, label, does)
                .apply { if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) setAuthenticationRequired(true) }
                .build()
        }
        return setActions(*actions.toTypedArray())
    }

    /** What an agent's notification asks, in full, [where] it works and the [answers] it takes. */
    class Asked(val agent: String, val computer: String?, val where: String?, val request: String, val answers: List<NotifiedAnswer>)

    /** What the notification about [session] on [computer] asks, while it still asks for the request [token]. */
    @Synchronized
    fun asked(computer: String, session: String, token: String): Asked? {
        val notification = offering(tag(computer, session), token)?.notification ?: return null
        val extras = notification.extras
        return Asked(
            extras.getCharSequence(Notification.EXTRA_TITLE)?.toString().orEmpty(),
            labelOf(computer),
            extras.getString(WHERE),
            extras.getString(ASKED).orEmpty(),
            offers(notification),
        )
    }

    /** What shows while [doing] something as a foreground service. Under the app lock, not on the lock screen. */
    fun working(doing: String): Notification = builder(CHECKING)
        .setContentTitle(doing)
        .setVisibility(lockScreen().visibility)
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
                .onLockScreen(content, labelOf(tag.substringBefore('/')))
                // What an answer does follows the app lock too.
                .apply { if (!notification.actions.isNullOrEmpty()) offer(notification) }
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
     * The person opened the app, past its lock: what shows now is seen, and
     * the lock screen's notices go. The agents' own notifications stay.
     */
    @Synchronized
    fun appOpened() {
        // Asked again now: the lock may have closed, or the person left, since what led here.
        if (!inApp()) return
        val active = manager.activeNotifications
        val showing = agentsShowing(active)
        showing.forEach { (computer, sessions) ->
            storeOf(computer)?.seen = alertKeys(computer, sessions, active).values.toSet()
        }
        val computers = showing.keys + active.filter { it.id in CHROME }.mapNotNull { it.tag }
        computers.forEach { reconcile(it, showing[it].orEmpty(), lockScreen()) }
    }

    /**
     * [computer]'s agents' notifications showing now, including those just
     * posted that Android doesn't list yet. Those of a computer the phone no
     * longer has are taken down.
     */
    private fun posted(computer: String): List<PostedAlert> {
        val prefix = "$computer/"
        val active = manager.activeNotifications
        val listed = active.filter { it.id in AGENTS_IDS }.mapNotNull { posted ->
            val tag = posted.tag.orEmpty()
            val key = posted.notification.extras.getString(KEY)
            if (storeOf(tag.substringBefore('/')) == null || key == null) {
                manager.cancel(posted.tag, posted.id)
                settling.gone(tag)
                return@mapNotNull null
            }
            if (!tag.startsWith(prefix)) return@mapNotNull null
            PostedAlert(tag.removePrefix(prefix), key)
        }
        active
            .filter { (it.id in CHROME || it.id == UNKNOWN) && storeOf(it.tag.orEmpty()) == null }
            .forEach { manager.cancel(it.tag, it.id) }
        val sessions = listed.mapTo(HashSet()) { it.session }
        val unlisted = settling.current().mapNotNull { (tag, recent) ->
            if (!tag.startsWith(prefix)) return@mapNotNull null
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
        onTheirWay.takenDown(tag)
    }

    private fun post(computer: String, post: AlertPost, content: LockScreenContent, quiet: Boolean) {
        val alert = post.alert
        val entry = alert.entry
        val session = entry.session ?: return
        val offers = if (alert.kind == AlertKind.NeedsYou) NotifiedAnswer.offered(computer, entry) else emptyList()
        // Being answered: what shows says so until it's known how that went.
        if (offers.isNotEmpty() && beingAnswered(tag(computer, session.id), offers.first().token)) return
        val silent = quiet || !post.alerting
        val text = alertText(alert)
        // The request leads; expanded, what else came while it waited follows.
        val expanded = if (entry.detail == null) {
            (listOf(alertHeadline(entry)) + entry.asides.map(::asideLine)).joinToString("\n")
        } else {
            (listOf(text) + entry.asides.map(::asideLine)).joinToString("\n")
        }
        val direct = entry.detail != null && AnswerRoom.fits(context, text, offers.map { it.answer.label })
        val notification = builder(AGENTS)
            .setContentTitle(sessionTitle(session))
            .setContentText(text)
            .setSubText(labelOf(computer))
            .setStyle(Notification.BigTextStyle().bigText(expanded))
            .onLockScreen(content, labelOf(computer))
            // A notification posted again under the other rule's ID is new
            // to Android, which would alert for it whatever setOnlyAlertOnce
            // says; as a group's child that defers to its summary, it doesn't.
            .setOnlyAlertOnce(silent)
            .apply { if (silent) setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY) }
            .setGroup(group(computer))
            // Agents waiting on the person before failed runs, and each
            // dated by its agent rather than by the wake that re-posted it.
            .setSortKey(if (alert.kind == AlertKind.NeedsYou) ASKS else FAILED)
            .apply { session.activeAt?.let { setWhen(minOf(it, System.currentTimeMillis())).setShowWhen(true) } }
            .setAutoCancel(true)
            .setContentIntent(ConversationLinks.pendingIntent(context, computer, session.id))
            .setDeleteIntent(onDismissed(tag(computer, session.id)))
            .offer(offers, direct)
            .addExtras(
                Bundle().apply {
                    putString(KEY, alert.key)
                    putString(ASKED, expanded)
                    putString(WHERE, sessionPlace(session))
                    putBoolean(DIRECT, direct)
                    putStringArray(OFFERS, offers.map { it.encode() }.toTypedArray())
                },
            )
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
        val active = manager.activeNotifications
        val unseen = unseen(computer, showing, active)
        val chrome = AgentsChrome.of(showing.size, unseen.size, content)
        val title = chrome.summary
        val label = labelOf(computer)
        if (title == null) {
            manager.cancel(computer, SUMMARY)
        } else if (active.none { it.tag == computer && it.id == SUMMARY && it.notification.shows(title, label, content) }) {
            // One ID under either rule: taking a summary down takes its
            // group with it, the agents' notifications just posted again
            // under the other rule too. It says no more than how many, and
            // under the app lock not even that until the phone is unlocked.
            manager.notify(
                computer,
                SUMMARY,
                builder(AGENTS)
                    .setContentTitle(title)
                    .setSubText(label)
                    .onLockScreen(content, label)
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
        } else {
            showLockedNotice(computer, unseen, active)
        }
    }

    private fun Notification.shows(title: String?, label: String?, content: LockScreenContent): Boolean =
        extras.getString(Notification.EXTRA_TITLE) == title &&
            extras.getString(Notification.EXTRA_SUB_TEXT) == label &&
            visibility == content.visibility

    /** What each of [computer]'s agents [showing] was posted for, by session. */
    private fun alertKeys(computer: String, showing: Set<String>, active: Array<StatusBarNotification>): Map<String, String> {
        val listed = active.filter { it.id in AGENTS_IDS }.associate { it.tag to it.notification.extras.getString(KEY) }
        // Android may still list what one posted moments ago replaced.
        val posted = settling.current()
        return showing.mapNotNull { session ->
            val tag = tag(computer, session)
            (posted[tag]?.key ?: listed[tag])?.let { session to it }
        }.toMap()
    }

    /** Those of [computer]'s agents [showing] whose notification the person hasn't seen in the app. */
    private fun unseen(computer: String, showing: Set<String>, active: Array<StatusBarNotification>): Set<String> =
        AgentAlerts.unseen(alertKeys(computer, showing, active), storeOf(computer)?.seen.orEmpty())

    /** Whether any of [computer]'s agents [showing] waits for an answer, rather than having failed. */
    private fun anyAsks(computer: String, showing: Set<String>, active: Array<StatusBarNotification>): Boolean {
        val listed = active.filter { it.id in AGENTS_IDS }.associate { it.tag to it.notification }
        // Android may still list what one posted moments ago replaced.
        val posted = settling.current()
        return showing.any { session ->
            val tag = tag(computer, session)
            (posted[tag]?.notification ?: listed[tag])?.sortKey == ASKS
        }
    }

    /**
     * With [LockScreenContent.AsSystemDecides] an agent's notification is
     * private, so Android's lock-screen setting decides whether a secure
     * lock screen shows it or only that an agent needs the person. With
     * [LockScreenContent.NeedsYouOnly] it is secret there, and [reconcile]
     * adds a public [LockedNotice].
     */
    private fun Notification.Builder.onLockScreen(content: LockScreenContent, label: String?) = when (content) {
        LockScreenContent.AsSystemDecides -> setVisibility(content.visibility)
            .setPublicVersion(builder(AGENTS).setContentTitle(NEEDS_YOU).setSubText(label).build())
        LockScreenContent.NeedsYouOnly -> setVisibility(content.visibility).setPublicVersion(null)
    }

    /**
     * Shows the [LockedNotice] of [computer]'s agents [unseen], unless it
     * is among the [active] notifications already. Android hides a group
     * on a secure lock screen when its notifications are secret, summary
     * and all, even with a public one among them, so this stands apart in a
     * group of its own, where a child doesn't alert: the agents'
     * notifications do.
     */
    private fun showLockedNotice(computer: String, unseen: Set<String>, active: Array<StatusBarNotification>) {
        val notice = LockedNotice.of(nameOf(computer), anyAsks(computer, unseen, active))
        val shown = active.any {
            it.tag == computer && it.id == LOCKED_NOTICE &&
                it.notification.extras.getString(Notification.EXTRA_TITLE) == notice.title &&
                it.notification.extras.getString(Notification.EXTRA_TEXT) == notice.text
        }
        if (shown) return
        manager.notify(
            computer,
            LOCKED_NOTICE,
            builder(AGENTS)
                .setContentTitle(notice.title)
                .setContentText(notice.text)
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setGroup("locked/$computer")
                .setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY)
                .setOnlyAlertOnce(true)
                .setContentIntent(ConversationLinks.attentionIntent(context, computer))
                // The app opening takes it down, also when not from here.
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

        /** The foreground service's while an answer is given. */
        const val ANSWERING_ID = 7

        /** [UploadWorker]'s, while a message's files are on their way. */
        const val UPLOADING_ID = 8

        /** The foreground service's while a computer is told the phone's new endpoint. */
        const val REGISTERING_ID = 9

        private val AGENTS_IDS = setOf(AGENT, AGENT_SECRET)
        private val CHROME = setOf(SUMMARY, LOCKED_NOTICE)

        private const val KEY = "dev.cagents.mobile.alert"

        /** All that an agent's notification asks, the answers it takes and whether its buttons give them, to post it again from. */
        private const val ASKED = "dev.cagents.mobile.asked"
        private const val DIRECT = "dev.cagents.mobile.direct"
        private const val OFFERS = "dev.cagents.mobile.offers"

        /** Where the agent works, for the person. */
        private const val WHERE = "dev.cagents.mobile.where"

        /** The answer on its way, while one is. */
        private const val SENDING = "dev.cagents.mobile.sending"

        /** The data of an agent's delete intent, which carries its tag. */
        const val DISMISSED_SCHEME = "cagents-dismissed"

        /** Longer than Android holds a new notification back for its notification assistant. */
        private const val SETTLE_MILLIS = 2_000L
        private const val NEEDS_YOU = AgentsChrome.NEEDS_YOU

        /** How agents' notifications sort: those waiting for an answer first. */
        private const val ASKS = "0"
        private const val FAILED = "1"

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
