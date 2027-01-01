package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Session

/**
 * The one state a sidebar row marks, most pressing first, as the desktop's
 * sidebar ranks them: a permission, then a plan to review, then a question,
 * then a wait no one named, then a failure, then a limit that won't go on by
 * itself, then work, then a quiet wait for usage, then what goes on without
 * the agent.
 */
enum class RowState {
    Approval,
    Plan,
    Question,
    Waiting,
    Failed,

    /** A usage limit stopped it, and it won't go on by itself. */
    Limited,
    Working,

    /** Out of usage, and going on by itself once there is some again. */
    UsageWait,

    /** It does nothing itself while something it left running goes on. */
    Background;

    /** Whether it needs the person: a request to answer, or a failure. */
    val needsYou: Boolean get() = this < Limited
}

/**
 * What a channel's row, or a session's outside every channel, shows of the
 * sessions it holds, as the desktop's sidebar row does: whose provider's
 * mark leads it, how many are live, and its most pressing state, with the
 * session that state is about.
 */
data class RowMark(
    val state: RowState?,
    /** The session [state] is about, whose ask, failure or limit the row says beneath its title. */
    val about: Session?,
    /**
     * The session whose provider's mark leads the row: its first live agent
     * in the computer's order, else its first live plain terminal, so the
     * mark stays put as their states change, as the desktop leads a channel
     * by its leftmost agent. Null when none is live.
     *
     * The order is the computer's, each session followed by the agents it
     * started. The bridge doesn't send the desktop's tab order, so the lead
     * can differ from the desktop's when its tabs were rearranged.
     */
    val lead: Session?,
    /** How many of its sessions are live, as the desktop counts a channel's members on its mark. */
    val live: Int,
) {
    /** Whether its state needs the person: a request to answer, or a failure. */
    val needsYou: Boolean get() = state?.needsYou == true

    companion object {
        val None = RowMark(state = null, about = null, lead = null, live = 0)

        /**
         * The mark of [entries], agents they started included, leaving out
         * the problems the person cleared in Attention, as
         * [AttentionInbox.problemKey] and [AttentionInbox.quietKey] name them.
         */
        fun of(entries: List<SessionEntry>, dismissed: Set<String> = emptySet()): RowMark {
            val all = entries.flatMap { listOf(it.session) + it.agents }
            if (all.isEmpty()) return None
            var state: RowState? = null
            var about: Session? = null
            for (session in all) {
                val own = stateOf(session, dismissed) ?: continue
                if (state == null || own < state) {
                    state = own
                    about = session
                }
            }
            val live = all.filterNot { it.exited }
            return RowMark(state, about, live.firstOrNull { !it.provider.isNullOrBlank() } ?: live.firstOrNull(), live.size)
        }

        /** What [session] alone would mark its row with. */
        fun stateOf(session: Session, dismissed: Set<String> = emptySet()): RowState? {
            val problem = AttentionInbox.problemKey(session)
            val cleared = AttentionInbox.quietKey(session.id) in dismissed || (problem != null && problem in dismissed)
            val failed = !cleared && (problem != null || session.wentWrong)
            val usageState = if (session.limit?.goesOn == true) RowState.UsageWait else RowState.Limited
            return when {
                session.exited -> RowState.Failed.takeIf { failed }
                session.activity == Activity.Waiting -> when (AttentionInbox.askOf(session)) {
                    Ask.Approval, Ask.Consent -> RowState.Approval
                    Ask.Plan -> RowState.Plan
                    Ask.Question -> RowState.Question
                    else -> RowState.Waiting
                }
                // Its subagents may go on.
                session.standing == AgentStanding.Limited && !cleared -> usageState
                inBackground(session.activity, session.standing, session.background) && !(failed && session.activity != Activity.Working) -> RowState.Background
                session.atWork -> RowState.Working
                failed -> if (session.limit != null) usageState else RowState.Failed
                else -> null
            }
        }

    }
}
