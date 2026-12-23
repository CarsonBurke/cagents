package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Session

/** What a session is doing, as the person narrows the list by it. */
enum class AgentState {
    NeedsYou,
    Working,
    Failed,
    Idle,
    Exited,
    ;

    companion object {
        /**
         * [session]'s, as its row marks it: a failure the person cleared in
         * Attention, by [dismissed], is one no more. Null for a state this
         * version of the app doesn't know.
         */
        fun of(session: Session, dismissed: Set<String> = emptySet()): AgentState? = when (RowMark.stateOf(session, dismissed)) {
            RowState.Approval, RowState.Plan, RowState.Question, RowState.Waiting -> NeedsYou
            RowState.Failed -> Failed
            RowState.Working -> Working
            null -> when {
                session.exited -> Exited
                session.activity == Activity.Idle -> Idle
                else -> null
            }
        }
    }
}

/**
 * What the person looks for among the computer's sessions: every word of
 * [query] somewhere in a session's title, provider, worktree, channel,
 * project or, outside every project, folder, in any order and case, and one
 * of [states], if any is chosen.
 */
data class AgentSearch(val query: String = "", val states: Set<AgentState> = emptySet()) {
    private val words: List<String> = query.lowercase().split(' ', '\t', '\n').filter { it.isNotEmpty() }

    /** Whether it narrows the list at all. */
    val active: Boolean get() = words.isNotEmpty() || states.isNotEmpty()

    /** What of [tree] it finds, each in its place, in the tree's own order. */
    fun find(tree: AgentsTree, dismissed: Set<String> = emptySet()): AgentMatches {
        val counts = mutableMapOf<AgentState, Int>()

        // Whether [session] is one, where [around] are the names it is found under.
        fun wanted(session: Session, around: String): Boolean {
            if (words.isNotEmpty()) {
                val text = "$around\n${session.words()}\n${session.placeWords()}"
                if (!words.all { it in text }) return false
            }
            val state = AgentState.of(session, dismissed)
            if (state != null) counts[state] = (counts[state] ?: 0) + 1
            return states.isEmpty() || state in states
        }

        fun find(entries: List<SessionEntry>, around: String): List<SessionMatch> = entries.mapNotNull { entry ->
            val found = wanted(entry.session, around)
            // The session that started an agent says where the agent is, though it isn't one itself.
            val beneath = if (words.isEmpty()) around else "$around\n${entry.session.words()}"
            val agents = entry.agents.filter { wanted(it, beneath) }
            if (found || agents.isNotEmpty()) SessionMatch(entry.session, agents, found) else null
        }

        fun find(channel: ChannelGroup, project: String): ChannelMatch? {
            val around = "$project\n${channel.title.ifBlank { UNTITLED_CHANNEL }}\n${channel.worktree.orEmpty()}".lowercase()
            val sessions = channel.entries.flatMap { listOf(it.session) + it.agents }
            val found = sessions.filter { wanted(it, around) }
            // Found by its own names, a channel stands for its sessions, unless one has the words in what it is called itself.
            val byName = states.isEmpty() && words.all { it in around }
            if (found.isEmpty() && !byName) return null
            val shown = if (byName) found.filter { session -> session.words().let { own -> words.any { it in own } } } else found
            // Its only session, called as it is, would say the same again.
            val only = sessions.singleOrNull()
            return ChannelMatch(channel, shown.filterNot { it === only && (byName || words.isEmpty() || it.title == channel.title) })
        }

        val projects = tree.projects.mapNotNull { project ->
            val name = project.name.ifBlank { UNTITLED_PROJECT }.lowercase()
            val channels = project.channels.mapNotNull { find(it, name) }
            val loose = find(project.loose, name)
            // An empty project is found by its name too.
            val byName = states.isEmpty() && words.all { it in name }
            if (channels.isEmpty() && loose.isEmpty() && !byName) null else ProjectMatch(project, channels, loose)
        }
        return AgentMatches(projects, find(tree.elsewhere, ""), counts)
    }

    /** What the session is called itself, apart from where it is. */
    private fun Session.words(): String =
        listOfNotNull(title?.ifBlank { null } ?: UNTITLED_SESSION.takeIf { providerLabel.isNullOrBlank() }, providerLabel).joinToString("\n").lowercase()

    /** Where it is, which an untitled one is called by: its project, else its folder; and its worktree. */
    private fun Session.placeWords(): String = listOfNotNull(
        project?.ifBlank { null } ?: directory?.trimEnd('/', '\\')?.substringAfterLast('/')?.substringAfterLast('\\'),
        worktree,
    ).joinToString("\n").lowercase()
}

/** What a session with neither a title nor a provider is called. */
const val UNTITLED_SESSION = "Untitled session"

/** What a channel is called until it is named. */
const val UNTITLED_CHANNEL = "New channel"

/** What a project without a name is called. */
const val UNTITLED_PROJECT = "Untitled project"

/** What an [AgentSearch] found. */
data class AgentMatches(
    val projects: List<ProjectMatch>,
    val elsewhere: List<SessionMatch>,
    /** How many sessions the words alone find in each state, chosen or not. */
    val counts: Map<AgentState, Int>,
) {
    val isEmpty: Boolean get() = projects.isEmpty() && elsewhere.isEmpty()
}

data class ProjectMatch(val project: ProjectGroup, val channels: List<ChannelMatch>, val loose: List<SessionMatch>)

/** A channel found by its own names, or holding [sessions], which were found, to list beneath it. */
data class ChannelMatch(val channel: ChannelGroup, val sessions: List<Session>)

/** A session outside every channel, [found] itself or listed for the [agents] it started that were. */
data class SessionMatch(val session: Session, val agents: List<Session>, val found: Boolean)
