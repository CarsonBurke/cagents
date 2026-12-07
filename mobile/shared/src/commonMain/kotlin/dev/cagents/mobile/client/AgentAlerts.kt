package dev.cagents.mobile.client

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
data class AgentAlert(val session: String, val kind: AlertKind, val entry: AttentionEntry, val key: String)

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
        return AgentAlert(session.id, kind, entry, keyOf(entry, session))
    }

    /**
     * What makes an alert new: the request it waits on, when the computer
     * names it; else the newest notice it stands for; else when the session
     * started waiting.
     */
    private fun keyOf(entry: AttentionEntry, session: Session): String =
        session.request?.id?.takeIf { entry.ask.needsAnswer && it.isNotBlank() }?.let { "request/$it" }
            ?: entry.notices.firstOrNull()?.let { "notice/$it" }
            ?: "waiting/${session.id}/${session.activeAt ?: 0}"

    /**
     * Brings the [posted] notifications in line with [alerts]. A new one
     * alerts; one showing for the same key is updated quietly; one the
     * person swiped away, whose key is in [shown], stays away until its
     * session needs them for something else. What no longer needs them is
     * taken down.
     */
    fun plan(alerts: List<AgentAlert>, posted: List<PostedAlert>, shown: Set<String>): AlertPlan {
        val showing = posted.associate { it.session to it.key }
        val post = alerts.mapNotNull { alert ->
            when (showing[alert.session]) {
                alert.key -> AlertPost(alert, alerting = false)
                null -> AlertPost(alert, alerting = true).takeIf { alert.key !in shown }
                else -> AlertPost(alert, alerting = true)
            }
        }
        val wanted = alerts.mapTo(HashSet()) { it.session }
        return AlertPlan(
            post = post,
            cancel = posted.map { it.session }.filter { it !in wanted }.distinct(),
            // Only what is still pending, so the set doesn't grow.
            shown = alerts.mapTo(HashSet()) { it.key },
        )
    }
}
