package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.Session

/**
 * The computer's sessions as its desktop sidebar arranges them: projects,
 * then their channels, then each channel's sessions.
 *
 * Projects and channels keep the order the computer sends, which is the
 * sidebar's: the person's arrangement, else newest channel first. A
 * project's sessions outside every channel follow its channels, as the
 * sidebar lists such panes after them. Within a group, sessions go as
 * [SessionOrder] puts them: what waits on the person, then what works, then
 * idle, with ended ones last. An agent another session started is nested
 * beneath it.
 */
data class AgentsTree(
    val projects: List<ProjectGroup>,
    /** Sessions in no listed project, such as a shell opened outside every project. */
    val elsewhere: List<SessionEntry> = emptyList(),
) {
    val isEmpty: Boolean get() = projects.isEmpty() && elsewhere.isEmpty()

    /**
     * The tree for following agents rather than arranging the workspace, as
     * the phone's Agents list shows it: without the channels and projects
     * that hold no agent, and with the projects whose agents wait on the
     * person first, then those with one at work, then the rest; each
     * project's channels and loose sessions go the same way in
     * [ProjectGroup.byUrgency]. Among equals they keep the sidebar's order,
     * so a group moves only when its most pressing agent's state does: it
     * starts or stops waiting on the person, or working.
     */
    fun following(): AgentsTree = AgentsTree(
        projects = projects
            .map { project -> project.copy(channels = project.channels.filter { it.entries.isNotEmpty() }) }
            .filter { it.channels.isNotEmpty() || it.loose.isNotEmpty() }
            .sortedBy { it.tally.urgency },
        elsewhere = elsewhere,
    )

    /** Every session listed, agents included. */
    val sessions: List<Session> get() =
        (projects.flatMap { project -> project.channels.flatMap { it.entries } + project.loose } + elsewhere)
            .flatMap { listOf(it.session) + it.agents }

    /** How many providers run its sessions: the provider tells rows apart only when there are several. */
    val providers: Int get() = sessions.mapNotNullTo(HashSet()) { it.providerLabel?.takeIf(String::isNotBlank) }.size

    companion object {
        /**
         * [projects] is null from a computer without the sidebar feature,
         * or when it couldn't read them: sessions are then grouped by their
         * project's name alone.
         */
        fun of(sessions: List<Session>, projects: List<Project>?): AgentsTree {
            val entries = nestAgents(sessions)
            if (projects == null) return byProjectName(entries)

            val channelOwner = HashMap<String, String>()
            projects.forEach { project -> project.channels.forEach { channelOwner[it.id] = project.id } }
            val byChannel = HashMap<String, MutableList<SessionEntry>>()
            val loose = HashMap<String, MutableList<SessionEntry>>()
            val elsewhere = mutableListOf<SessionEntry>()
            val listed = projects.mapTo(HashSet()) { it.id }
            for (entry in entries) {
                val session = entry.session
                val channel = session.channel?.takeIf { it in channelOwner }
                when {
                    channel != null -> byChannel.getOrPut(channel) { mutableListOf() } += entry
                    session.projectId != null && session.projectId in listed ->
                        loose.getOrPut(session.projectId) { mutableListOf() } += entry
                    else -> elsewhere += entry
                }
            }
            return AgentsTree(
                projects = projects.map { project ->
                    ProjectGroup(
                        id = project.id,
                        name = project.name,
                        channels = project.channels.map { channel ->
                            ChannelGroup(
                                id = channel.id,
                                title = channel.title,
                                worktree = channel.worktree,
                                entries = byChannel[channel.id].orEmpty().sortedWith(SidebarOrder),
                            )
                        },
                        loose = loose[project.id].orEmpty().sortedWith(SidebarOrder),
                    )
                },
                elsewhere = elsewhere.sortedWith(SidebarOrder),
            )
        }

        private fun byProjectName(entries: List<SessionEntry>): AgentsTree {
            val (named, unnamed) = entries.partition { !it.session.project.isNullOrBlank() }
            val projects = named
                .groupBy { it.session.project!! }
                // Case decides only the order: ignoring it alone, "api" and
                // "API" would be one key, keeping only the last's agents.
                .toSortedMap(String.CASE_INSENSITIVE_ORDER.then(naturalOrder()))
                .map { (name, members) ->
                    ProjectGroup(id = "name/$name", name = name, channels = emptyList(), loose = members.sortedWith(SidebarOrder))
                }
            return AgentsTree(projects, unnamed.sortedWith(SidebarOrder))
        }

        /**
         * Waiting on the person, then working, then idle, then ended; the
         * most recently active first among equals.
         */
        val SessionOrder: Comparator<Session> = compareBy<Session> { rank(it) }
            .thenByDescending { it.activeAt ?: 0L }
            .thenBy { it.id }

        /** [SessionOrder], by each entry's session. */
        val SidebarOrder: Comparator<SessionEntry> = compareBy(SessionOrder) { it.session }

        private fun rank(session: Session): Int = when {
            session.exited -> 4
            session.activity == Activity.Waiting -> 0
            session.activity == Activity.Working -> 1
            session.activity == Activity.Idle -> 2
            else -> 3
        }
    }
}

data class ProjectGroup(
    val id: String,
    val name: String,
    val channels: List<ChannelGroup>,
    /** Sessions of the project shown in none of its channels. */
    val loose: List<SessionEntry> = emptyList(),
) {
    /** Every session in the project, agents included. */
    val tally: Tally by lazy { Tally.of(channels.flatMap { it.entries } + loose) }

    /**
     * Its channels, then its sessions outside them, as the sidebar lists
     * them, but those whose agents wait on the person first, then those at
     * work, keeping that order among equals.
     */
    val byUrgency: List<ProjectItem> by lazy {
        (channels.map { ProjectItem.Channel(it) } + loose.map { ProjectItem.Loose(it) }).sortedBy { it.urgency }
    }
}

/** What a project lists beneath it: a channel, or a session in none of its channels. */
sealed interface ProjectItem {
    val urgency: Int

    data class Channel(val channel: ChannelGroup) : ProjectItem {
        override val urgency: Int get() = channel.tally.urgency
    }

    data class Loose(val entry: SessionEntry) : ProjectItem {
        override val urgency: Int = Tally.of(listOf(entry)).urgency
    }
}

data class ChannelGroup(
    val id: String,
    /** Empty until the channel is named. */
    val title: String,
    /** The linked worktree the channel works in, by branch; null for the main checkout. */
    val worktree: String?,
    val entries: List<SessionEntry>,
) {
    val tally: Tally by lazy { Tally.of(entries) }

    /**
     * Its one session, when that is all it holds, agents included: the
     * channel and its session then take one row rather than two.
     */
    val only: SessionEntry? get() = entries.singleOrNull()?.takeIf { it.agents.isEmpty() }
}

/** How many of a group's sessions, agents included, are in each state, for a collapsed group to show. */
data class Tally(val sessions: Int, val working: Int, val waiting: Int) {
    /** How soon a group wants the person's eye: 0 when an agent waits on them, 1 when one works, else 2. */
    val urgency: Int get() = when {
        waiting > 0 -> 0
        working > 0 -> 1
        else -> 2
    }

    companion object {
        fun of(entries: List<SessionEntry>): Tally {
            val all = entries.flatMap { listOf(it.session) + it.agents }
            val live = all.filterNot { it.exited }
            return Tally(
                sessions = all.size,
                working = live.count { it.activity == Activity.Working },
                waiting = live.count { it.activity == Activity.Waiting },
            )
        }
    }
}

/**
 * Each session with the agents it started beneath it. An agent whose owner
 * isn't listed stands on its own.
 */
internal fun nestAgents(sessions: List<Session>): List<SessionEntry> {
    val lineages = sessions.mapTo(HashSet()) { it.lineage }
    fun ownerOf(session: Session): String? = session.agent
        ?.takeIf { it.owner == dev.cagents.mobile.protocol.AgentOwner.Session }
        ?.ownerLineage
        ?.takeIf { it != session.lineage && it in lineages }

    val agentsByOwner = sessions.filter { ownerOf(it) != null }.groupBy { ownerOf(it)!! }
    val newestFirst = compareByDescending<Session> { it.activeAt ?: 0L }
    return sessions
        .filter { ownerOf(it) == null }
        .map { SessionEntry(it, agentsByOwner[it.lineage].orEmpty().sortedWith(newestFirst)) }
}
