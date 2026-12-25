package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.Session

/** Why the phone shows a notification about a session. */
enum class AlertKind {
    /** It waits on the person: an approval, a question, a plan, a reply. */
    NeedsYou,

    /** Its run failed. */
    Failed,
}

/**
 * A notification the phone shows about [session] while [entry] stays
 * pending. [key] names what it is about, such as one request, so a new
 * request in the same session alerts again and the same one doesn't.
 */
data class AgentAlert(
    val session: String,
    val kind: AlertKind,
    val entry: AttentionEntry,
    val key: String,
    /** The key an older app may have left in the shade or dismissal history. */
    val legacyKey: String? = null,
)

/** A notification showing now: which session it is about, and its [AgentAlert.key]. */
data class PostedAlert(val session: String, val key: String)

/** An alert to post; [alerting] when it is new, so it makes a sound, rather than an update to one showing. */
data class AlertPost(val alert: AgentAlert, val alerting: Boolean)

/**
 * What to do with the notifications: post or update [post], take down the
 * ones for [cancel]'s sessions, and remember [shown], the keys of the
 * alerts already shown, from then on.
 */
data class AlertPlan(val post: List<AlertPost>, val cancel: List<String>, val shown: Set<String>)

object AgentAlerts {
    /**
     * The notifications [sessions] and [notices] call for: one for each
     * session that needs the person, as Attention lists them, and one for
     * each failed run. A session the computer no longer lists has none.
     */
    fun of(sessions: List<Session>, notices: List<Notice>): List<AgentAlert> {
        val inbox = AttentionInbox.of(sessions, notices)
        val needsYou = inbox.needsYou.mapNotNull { entry -> alert(entry, AlertKind.NeedsYou) }
        val failed = inbox.failed.filter { it.ask == Ask.Failed }.mapNotNull { entry -> alert(entry, AlertKind.Failed) }
        // One per session: what waits on the person outranks how a run went.
        return (needsYou + failed).distinctBy { it.session }
    }

    private fun alert(entry: AttentionEntry, kind: AlertKind): AgentAlert? {
        val session = entry.session ?: return null
        val legacy = legacyKeyOf(entry, session)
        val key = seenKey(entry) ?: legacy
        return AgentAlert(session.id, kind, entry, key, legacyKey = legacy.takeIf { it != key })
    }

    /**
     * How earlier Android versions identified alerts. Also used for waits
     * the computer doesn't identify by an exact request or notice.
     */
    private fun legacyKeyOf(entry: AttentionEntry, session: Session): String =
        session.request?.id?.takeIf { entry.ask.needsAnswer && it.isNotBlank() }?.let { "request/$it" }
            ?: entry.notices.firstOrNull()?.let { "notice/$it" }
            ?: "waiting/${session.id}/${session.activeAt ?: 0}"

    /**
     * The exact request a session row shows, when the computer identifies it.
     * A saved one goes by what it says, whether or not its notice came yet or
     * was read on the computer.
     */
    fun seenKey(session: Session): String? {
        if (session.activity != Activity.Waiting || session.exited) return null
        val request = session.request
            ?: return session.savedRequest?.let { savedRequests(session.id) + it }
        val identity = request.token?.takeIf { it.isNotBlank() }?.let { "token/$it" }
            ?: request.id?.takeIf { it.isNotBlank() }?.let { "id/$it" }
            ?: return null
        return "request-version/${session.id.length}/${session.id}/$identity"
    }

    /**
     * The request or notice an Attention card represents. A card that leads
     * with a request and adds newer notices, such as messages, represents
     * both, so a new message alerts though the request was seen.
     */
    fun seenKey(entry: AttentionEntry): String? {
        val session = entry.session ?: return null
        if (entry.ask.needsAnswer && entry.ask != Ask.Messages && entry.ask != Ask.Automation && (session.request != null || session.savedRequest != null)) {
            val request = seenKey(session) ?: return null
            val newest = entry.notices.firstOrNull { id -> entry.asides.any { id in it.notices } }
            return newest?.let { "$request+${seenNoticeKey(it)}" } ?: request
        }
        return entry.notices.firstOrNull()?.let(::seenNoticeKey)
    }

    fun seenNoticeKey(id: String): String = "notice/$id"

    /**
     * Whether [key] says no more than [earlier]: the same, or the request
     * [earlier] showed with messages, once those messages are gone.
     */
    private fun coveredBy(key: String, earlier: String): Boolean = earlier == key || earlier.startsWith("$key+notice/")

    private fun Set<String>.covers(key: String): Boolean = key in this || any { coveredBy(key, it) }

    private fun AgentAlert.wasShown(shown: Set<String>): Boolean = shown.covers(key) || legacyKey?.let { it in shown } == true

    /** Keep the shade's history for pending alerts, upgrading their keys. */
    fun retainShown(alerts: List<AgentAlert>, shown: Set<String>): Set<String> =
        alerts.mapNotNullTo(savedOf(alerts, shown)) { alert -> alert.key.takeIf { alert.wasShown(shown) } }

    /** What the keys of the saved requests of [session] start with. */
    private fun savedRequests(session: String): String = "saved-request/${session.length}/$session/"

    /**
     * Of [shown], the saved requests of sessions that still wait: what a
     * provider asks goes before one, which is back once that is answered.
     */
    private fun savedOf(alerts: List<AgentAlert>, shown: Set<String>): HashSet<String> {
        val waiting = alerts.filter { it.kind == AlertKind.NeedsYou }.map { savedRequests(it.session) }
        return shown.filterTo(HashSet()) { key -> waiting.any { key.startsWith(it) } }
    }

    /**
     * The sessions of [showing], each with the key of its notification, that
     * the person hasn't [seen] in the app, for the notice a locked phone shows.
     */
    fun unseen(showing: Map<String, String>, seen: Set<String>): Set<String> =
        showing.filterValues { !seen.covers(it) }.keys

    /** Of [seen], what still says that a notification with one of the keys [showing] was. */
    fun retainSeen(seen: Set<String>, showing: Collection<String>): Set<String> =
        seen.filterTo(HashSet()) { earlier -> showing.any { coveredBy(it, earlier) } }

    /** [seen] once the notification with [key] has something new to say. */
    fun unsee(seen: Set<String>, key: String): Set<String> = seen.filterNotTo(HashSet()) { coveredBy(key, it) }

    /** The keys of those of [posts] not [posted] before that the person had [seenInApp] by then. */
    fun seenBefore(posts: List<AlertPost>, posted: List<PostedAlert>, seenInApp: Set<String>): Set<String> =
        posts.map { it.alert }
            .filter { PostedAlert(it.session, it.key) !in posted }
            .filter { alert -> seenKey(alert.entry)?.let { seenInApp.covers(it) } == true }
            .mapTo(HashSet()) { it.key }

    /**
     * Brings the [posted] notifications in line with [alerts]. A new one
     * alerts unless its request or notice was [seenInApp]. One showing for
     * the same key is updated quietly. One the person swiped away, whose
     * key is in [shown], stays away until its
     * session needs them for something else. What no longer needs them is
     * taken down.
     */
    fun plan(
        alerts: List<AgentAlert>,
        posted: List<PostedAlert>,
        shown: Set<String>,
        seenInApp: Set<String> = emptySet(),
    ): AlertPlan {
        val showing = posted.associate { it.session to it.key }
        val saved = savedOf(alerts, shown)
        val post = alerts.mapNotNull { alert ->
            val previous = showing[alert.session]
            if (previous == null && alert.wasShown(shown)) return@mapNotNull null
            val seen = seenKey(alert.entry)?.let { seenInApp.covers(it) } == true
            val same = previous != null && (coveredBy(alert.key, previous) || previous == alert.legacyKey)
            AlertPost(alert, alerting = !same && !seen && !saved.covers(alert.key))
        }
        val wanted = alerts.mapTo(HashSet()) { it.session }
        return AlertPlan(
            post = post,
            cancel = posted.map { it.session }.filter { it !in wanted }.distinct(),
            // Only what is still pending, so the set doesn't grow.
            shown = alerts.mapTo(saved.toHashSet()) { it.key },
        )
    }
}
