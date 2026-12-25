package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.QuickAnswer
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.RequestSummary
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.WaitingFor

/** What an [AttentionEntry] asks of the person, or tells them. */
enum class Ask(val needsAnswer: Boolean) {
    Approval(true),
    Question(true),
    Plan(true),
    Consent(true),
    /** Its turn ended and it waits for the person's reply, or its provider doesn't say what for. */
    Reply(true),
    Messages(true),
    Automation(true),
    Failed(false),
    /** It hit a problem it reported, such as a usage limit. */
    Problem(false),
    NotResumed(false),
    Interrupted(false),
    Finished(false),
    Stopped(false),
}

/**
 * What else a session's notices say, besides the request its card leads
 * with: the [notices] of one [ask], such as messages that came while it
 * waited, newest first, with the newest one's [preview].
 */
data class AttentionAside(val ask: Ask, val notices: List<String>, val preview: String?)

data class AttentionEntry(
    val key: String,
    val ask: Ask,
    /** The session it concerns, when the computer still lists it. */
    val session: Session?,
    /** What was asked or said, such as the question or the command to allow, when the computer sent it. */
    val detail: String?,
    /** The notices it stands for, which clearing it acknowledges. */
    val notices: List<String> = emptyList(),
    /**
     * What its session's newer notices say, such as messages, when a
     * request the person must answer outranks them and leads the card.
     */
    val asides: List<AttentionAside> = emptyList(),
    /**
     * What clearing it dismisses on this phone of the problem its session
     * reports, which the computer keeps no notice of to acknowledge: that
     * problem, as [AttentionInbox.problemKey] names it, or for a run's
     * outcome whatever problem its session reports until it works again,
     * as [AttentionInbox.quietKey] names it.
     */
    val problem: String? = null,
    /** Whether a usage limit ended the run that failed. */
    val outOfUsage: Boolean = false,
) {
    /**
     * Whether clearing it makes sense. A request still waiting for an answer
     * stays until it is answered: clearing only its notice would look like
     * declining it while the agent kept waiting.
     */
    val clearable: Boolean get() =
        (notices.isNotEmpty() || problem != null) && !(ask.needsAnswer && session?.waitingNow == true)

    /** The request it leads with, as the session's own account of it says in [detail]; null when it leads with something else. */
    val request: RequestSummary? get() =
        session?.takeIf { ask.needsAnswer && ask != Ask.Messages && ask != Ask.Automation && detail != null && it.asking == detail }?.request

    /**
     * The answers that can be given to [request] from the list, in one tap,
     * the one that turns it down first. The computer offers them only where
     * [detail] is the whole of what is asked.
     */
    val answers: List<QuickAnswer> get() =
        request?.takeIf { !it.token.isNullOrBlank() }?.quick.orEmpty().sortedByDescending { it.declines }
}

private val Session.waitingNow get() = activity == Activity.Waiting && !exited

/** What a waiting session's request asks, in a line, when the computer says. */
private val Session.asking: String? get() = (request?.summary ?: savedRequest)?.takeIf { waitingNow && it.isNotBlank() }

/**
 * Everything that needs the person, first what waits on them (approvals,
 * questions, plans, replies), then failures, then what finished since they
 * last looked; each newest first.
 */
data class AttentionInbox(
    val needsYou: List<AttentionEntry>,
    val failed: List<AttentionEntry>,
    val finished: List<AttentionEntry>,
) {
    val isEmpty: Boolean get() = needsYou.isEmpty() && failed.isEmpty() && finished.isEmpty()

    /** What a navigation badge counts: what waits on the person. */
    val count: Int get() = needsYou.size

    /**
     * The notices behind its news: what failed or finished. A problem a
     * session still reports, which has no notice, isn't news.
     */
    val news: Set<String> get() = (failed + finished).flatMapTo(HashSet()) { it.notices }

    /**
     * Whether anything waits on them or is news they haven't seen, given the
     * notices showing when they last looked at Attention.
     */
    fun unseen(seen: Set<String>): Boolean = count > 0 || news.any { it !in seen }

    companion object {
        /**
         * Names the problem [session] reports, so dismissing it hides only
         * this one: should it report another, or this again after working
         * past it, that shows. Null when it reports none.
         */
        fun problemKey(session: Session): String? = session.failure?.takeIf { it.isNotBlank() }?.let { failure ->
            "${session.id}/${failure.length}/${failure.hashCode().toUInt().toString(16)}"
        }

        /**
         * Names [session]'s problems until it next works, whatever they say,
         * so clearing a failed run also hides the failure its session
         * reports, though that arrives after the run's notice, or the
         * computer rewrites it.
         */
        fun quietKey(session: String): String = "quiet/$session"

        /** The problems [sessions] report, as [problemKey] names them, dismissed or not. */
        fun problems(sessions: List<Session>): Set<String> = sessions.mapNotNullTo(HashSet(), ::problemKey)

        /**
         * What of [dismissed] still applies to [sessions]: each problem a
         * session still reports, and each session quieted until it works
         * again that is still listed and hasn't. The rest are forgotten, so
         * the same problem coming back later shows again.
         */
        fun stillDismissed(dismissed: Set<String>, sessions: List<Session>): Set<String> {
            val reported = problems(sessions)
            val quiet = sessions.filterNot { it.atWork }.mapTo(HashSet()) { quietKey(it.id) }
            return dismissed.filterTo(HashSet()) { it in reported || it in quiet }
        }

        /**
         * What [sessions] and [notices] ask of the person, leaving out the
         * problems they [dismissed], as [problemKey] names them.
         */
        fun of(sessions: List<Session>, notices: List<Notice>, dismissed: Set<String> = emptySet()): AttentionInbox =
            of(SessionOverview.of(sessions, notices), sessions, dismissed)

        fun of(overview: SessionOverview, sessions: List<Session>, dismissed: Set<String> = emptySet()): AttentionInbox {
            val needsYou = overview.attention.map { item ->
                when (item) {
                    is AttentionItem.FromNotice -> {
                        val decision = decisionOf(item)
                        if (decision == null) {
                            AttentionEntry(
                                key = item.key,
                                ask = askOf(item.notice, item.session),
                                session = item.session,
                                detail = item.notice.preview?.takeIf { it.isNotBlank() },
                                notices = item.covers,
                            )
                        } else {
                            // What the agent is blocked on leads its card whatever
                            // came after it, such as a message to the session,
                            // which the card adds beneath it.
                            AttentionEntry(
                                key = item.key,
                                ask = decision.first,
                                session = item.session,
                                detail = decision.second,
                                notices = item.covers,
                                asides = item.group
                                    .filter { it.kind != NoticeKind.Waiting }
                                    .groupBy { askOf(it, item.session) }
                                    // A notice the app can't tell apart says no more than the request.
                                    .filterKeys { it == Ask.Messages || it == Ask.Automation }
                                    .map { (ask, notices) ->
                                        AttentionAside(
                                            ask = ask,
                                            notices = notices.map { it.id },
                                            preview = notices.firstNotNullOfOrNull { notice -> notice.preview?.takeIf { it.isNotBlank() } },
                                        )
                                    },
                            )
                        }
                    }
                    is AttentionItem.Waiting -> AttentionEntry(
                        key = item.key,
                        ask = askOf(item.entry.session),
                        session = item.entry.session,
                        detail = item.entry.session.asking,
                    )
                }
            }
            val asking = needsYou.mapNotNullTo(HashSet()) { it.session?.id }
            val bySession = sessions.associateBy { it.id }
            val newestFirst = compareByDescending<AttentionEntry> { it.session?.activeAt ?: 0L }

            val outcomes = overview.outcomes.values
                .filter { it.session !in asking }
                .map { notice ->
                    val session = bySession[notice.session]
                    AttentionEntry(
                        key = "notice/${notice.id}",
                        ask = when (notice.kind) {
                            NoticeKind.Succeeded -> Ask.Finished
                            NoticeKind.Cancelled -> Ask.Stopped
                            NoticeKind.NotResumed -> Ask.NotResumed
                            NoticeKind.Interrupted -> Ask.Interrupted
                            else -> Ask.Failed
                        },
                        session = session,
                        detail = notice.preview?.takeIf { it.isNotBlank() } ?: session?.failure?.takeIf { it.isNotBlank() },
                        notices = listOf(notice.id),
                        // Its session's failure would show as a problem once
                        // the notice is gone, though it arrives later or is
                        // reworded; clearing the card clears both.
                        problem = notice.session?.let(::quietKey),
                        // An older computer says so only of the session.
                        outOfUsage = notice.kind == NoticeKind.Failed && (notice.outOfUsage || session?.limit != null),
                    )
                }
            val reported = outcomes.mapNotNullTo(HashSet()) { it.session?.id }
            // A problem the provider reported, such as a usage limit, with no notice for it.
            val problems = sessions
                .filter { !it.failure.isNullOrBlank() && !it.exited && !it.atWork }
                .filter { it.id !in asking && it.id !in reported }
                .mapNotNull { session ->
                    if (quietKey(session.id) in dismissed) return@mapNotNull null
                    val problem = problemKey(session)?.takeIf { it !in dismissed } ?: return@mapNotNull null
                    AttentionEntry(key = "problem/${session.id}", ask = Ask.Problem, session = session, detail = session.failure, problem = problem)
                }

            val (finished, failed) = outcomes.partition { it.ask == Ask.Finished || it.ask == Ask.Stopped }
            return AttentionInbox(
                needsYou = needsYou,
                failed = (failed + problems).sortedWith(newestFirst),
                finished = finished.sortedWith(newestFirst),
            )
        }

        /**
         * What [item]'s session waits on the person for now, with what it
         * asks: the session's own account of its request, which outranks what
         * a notice said then of what may have been an earlier one, or else
         * the newest waiting notice's, or else only that it waits, as a
         * terminal agent at a prompt its provider doesn't name. Null when it
         * doesn't wait.
         */
        private fun decisionOf(item: AttentionItem.FromNotice): Pair<Ask, String?>? {
            val session = item.session?.takeIf { it.waitingNow } ?: return null
            val noticed = item.group.firstOrNull { it.kind == NoticeKind.Waiting }
            return when {
                session.asking != null -> askOf(session) to session.asking
                noticed != null -> askOf(noticed, session) to noticed.preview?.takeIf { it.isNotBlank() }
                else -> askOf(session) to null
            }
        }

        private fun askOf(notice: Notice, session: Session?): Ask = when (notice.kind) {
            NoticeKind.Waiting -> when (notice.request) {
                RequestKind.Approval -> Ask.Approval
                RequestKind.Question -> Ask.Question
                RequestKind.Consent -> Ask.Consent
                else -> askOf(session?.waitingFor)
            }
            NoticeKind.MessageReceived -> Ask.Messages
            NoticeKind.AutomationPaused, NoticeKind.AutomationBlocked -> Ask.Automation
            else -> askOf(session?.waitingFor)
        }

        /** What a waiting [session]'s provider says it waits for, or else what its request is. */
        fun askOf(session: Session): Ask = when (session.waitingFor) {
            null, WaitingFor.Unknown -> when (session.request?.kind) {
                RequestKind.Approval -> Ask.Approval
                RequestKind.Question -> Ask.Question
                RequestKind.Consent -> Ask.Consent
                else -> Ask.Reply
            }
            else -> askOf(session.waitingFor)
        }

        private fun askOf(waitingFor: WaitingFor?): Ask = when (waitingFor) {
            WaitingFor.Approval -> Ask.Approval
            WaitingFor.Question -> Ask.Question
            WaitingFor.Plan -> Ask.Plan
            else -> Ask.Reply
        }
    }
}
