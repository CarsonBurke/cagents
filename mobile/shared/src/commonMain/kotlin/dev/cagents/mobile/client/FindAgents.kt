package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface

/** What an agent is doing, as the groups of the desktop's Agents page tell them apart, in its order. */
enum class AgentState {
    NeedsYou,
    /** It stopped before its work was done, and the person hasn't cleared that. */
    NotFinished,
    Working,
    /** It has nothing under way: finished, idle, or set to run again later. */
    Done,
}

/**
 * The agents the desktop's Agents page would list, by session. A plain
 * terminal isn't one. An agent another started is part of that one's work,
 * so it counts by itself only while it needs the person.
 */
data class AgentStates(
    val bySession: Map<String, AgentState> = emptyMap(),
    /** Why those that stopped without a failure to tell did, as [Ask.NotResumed] or [Ask.Interrupted]. */
    val stopped: Map<String, Ask> = emptyMap(),
) {
    companion object {
        /** [dismissed] names the problems the person cleared in Attention, which are settled. */
        fun of(tree: AgentsTree, notices: List<Notice>, dismissed: Set<String> = emptySet()): AgentStates {
            val stopped = HashMap<String, Ask>()
            for ((session, notice) in SessionOverview.of(tree.sessions, notices).outcomes) {
                if (AttentionInbox.quietKey(session) in dismissed) continue
                when (notice.kind) {
                    NoticeKind.NotResumed -> stopped[session] = Ask.NotResumed
                    NoticeKind.Interrupted -> stopped[session] = Ask.Interrupted
                    else -> Unit
                }
            }
            val states = HashMap<String, AgentState>()
            for (entry in tree.entries) {
                val own = stateOf(entry.session, stopped, dismissed)
                if (own == null) {
                    // Nothing to fold them into: a terminal isn't an agent.
                    entry.agents.forEach { helper -> stateOf(helper, stopped, dismissed)?.let { states[helper.id] = it } }
                    continue
                }
                val waiting = entry.agents.filter { stateOf(it, stopped, dismissed) == AgentState.NeedsYou }
                waiting.forEach { states[it.id] = AgentState.NeedsYou }
                val helped = waiting.isNotEmpty() || entry.agents.any { !it.exited && it.activity == Activity.Working }
                states[entry.session.id] = if (own == AgentState.Done && helped) AgentState.Working else own
            }
            return AgentStates(states, stopped)
        }

        private fun stateOf(session: Session, stopped: Map<String, Ask>, dismissed: Set<String>): AgentState? = when {
            session.provider.isNullOrBlank() -> null
            !session.exited && session.activity == Activity.Waiting -> AgentState.NeedsYou
            !session.exited && session.activity == Activity.Working -> AgentState.Working
            session.id in stopped -> AgentState.NotFinished
            RowMark.stateOf(session, dismissed).let { it == RowState.Failed || it == RowState.Limited } -> AgentState.NotFinished
            // A terminal agent whose provider doesn't say is taken to be at work, as on the desktop.
            !session.exited && session.surface == Surface.Terminal && session.activity == Activity.Unknown -> AgentState.Working
            else -> AgentState.Done
        }
    }
}

/** A channel found, with those of its tabs to list beneath it. */
data class FoundChannel(
    val channel: ChannelGroup,
    val tabs: List<Session> = emptyList(),
    /** Its only tab, found under the channel's own name, so that a row of its own would say the same twice. */
    val only: Session? = null,
)

data class FoundProject(val project: ProjectGroup, val channels: List<FoundChannel>, val loose: List<SessionEntry>)

/**
 * What of the tree matches what the person looks for, in the tree's order,
 * each match in its project and channel. With nothing to look for, it is the
 * whole tree.
 */
data class FoundAgents(
    val projects: List<FoundProject>,
    val elsewhere: List<SessionEntry>,
    /** How many agents match the words in each state, whichever state is asked for. */
    val counts: Map<AgentState, Int>,
) {
    val isEmpty: Boolean get() = projects.isEmpty() && elsewhere.isEmpty()

    /** The sessions with a row of their own. */
    val listed: Set<String> get() = buildSet {
        for (project in projects) {
            for (found in project.channels) {
                found.tabs.forEach { add(it.id) }
                found.only?.let { add(it.id) }
            }
            project.loose.forEach { entry -> add(entry.session.id); entry.agents.forEach { add(it.id) } }
        }
        elsewhere.forEach { entry -> add(entry.session.id); entry.agents.forEach { add(it.id) } }
    }

    companion object {
        /**
         * Finds [query]'s words, in any order and case, each somewhere in a
         * chat's own names or its channel's or project's; only agents in
         * [state], when given. A project or channel whose own names have
         * them all shows whole.
         */
        fun of(tree: AgentsTree, query: String, state: AgentState? = null, states: AgentStates = AgentStates()): FoundAgents {
            val words = Words(query)
            val counts = HashMap<AgentState, Int>()
            /** Whether [session], whose names [match], is looked for; counts it if its names are. */
            fun finds(session: Session, match: Boolean): Boolean {
                if (!match) return false
                val own = states.bySession[session.id]
                own?.let { counts[it] = (counts[it] ?: 0) + 1 }
                return state == null || own == state
            }

            fun find(entries: List<SessionEntry>, project: String): List<SessionEntry> = entries.mapNotNull { entry ->
                val own = finds(entry.session, words.allIn(project, namesOf(entry.session)))
                val agents = entry.agents.filter { finds(it, words.allIn(project, namesOf(it))) }
                // An agent found shows beneath the one that started it, which its place is named by.
                if (own || agents.isNotEmpty()) SessionEntry(entry.session, agents) else null
            }

            val projects = tree.projects.mapNotNull { project ->
                val channels = project.channels.mapNotNull { channel ->
                    val place = listOfNotNull(project.name, channel.title, channel.worktree).joinToString("\n")
                    val whole = words.allIn(place)
                    val all = channel.entries.flatMap { listOf(it.session) + it.agents }
                    val tabs = all
                        .filter { finds(it, whole || words.allIn(place, namesOf(it))) }
                        // The channel's row stands for its tabs when its names match, save for those named so themselves.
                        .filter { state != null || !whole || words.anyIn(it.title.orEmpty()) }
                    val only = tabs.singleOrNull()?.takeIf { all.size == 1 && (it.title.isNullOrBlank() || it.title == channel.title) }
                    when {
                        only != null -> FoundChannel(channel, only = only)
                        tabs.isNotEmpty() || (whole && state == null) -> FoundChannel(channel, tabs)
                        else -> null
                    }
                }
                val loose = find(project.loose, project.name)
                if (channels.isNotEmpty() || loose.isNotEmpty() || (state == null && words.allIn(project.name))) {
                    FoundProject(project, channels, loose)
                } else {
                    null
                }
            }
            return FoundAgents(projects, find(tree.elsewhere, ""), counts)
        }

        /** What [session]'s own row names it by; one outside every project is known by its folder too. */
        private fun namesOf(session: Session): String = listOfNotNull(
            session.title,
            session.providerLabel,
            session.worktree,
            session.project,
            session.directory?.takeIf { session.project.isNullOrBlank() }?.trimEnd('/', '\\')?.substringAfterLast('/')?.substringAfterLast('\\'),
        ).joinToString("\n")
    }
}

/** The words of a query, to look for whatever their case. */
private class Words(query: String) {
    private val words = query.lowercase().split(Regex("\\s+")).filter { it.isNotEmpty() }

    /** Whether each is in one of [names]. */
    fun allIn(vararg names: String): Boolean {
        if (words.isEmpty()) return true
        val lower = names.map { it.lowercase() }
        return words.all { word -> lower.any { word in it } }
    }

    fun anyIn(name: String): Boolean = words.isNotEmpty() && name.lowercase().let { lower -> words.any { it in lower } }
}
