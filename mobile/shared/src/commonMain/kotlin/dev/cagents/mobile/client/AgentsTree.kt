package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.Session

/**
 * The computer's sessions as its desktop sidebar arranges them: projects,
 * then their channels, then each channel's sessions.
 *
 * Projects and channels keep the order the computer sends, which is the
 * sidebar's: the person's arrangement, else newest channel first. A
 * project's sessions outside every channel follow its channels, as the
 * sidebar lists such panes after them. Within a group, sessions keep the
 * order the computer lists them in, so nothing moves as their states
 * change. An agent another session started is nested beneath it.
 */
data class AgentsTree(
    val projects: List<ProjectGroup>,
    /** Sessions in no listed project, such as a shell opened outside every project. */
    val elsewhere: List<SessionEntry> = emptyList(),
) {
    val isEmpty: Boolean get() = projects.isEmpty() && elsewhere.isEmpty()

    /** Every session listed that no other listed one started, with the agents it started. */
    val entries: List<SessionEntry> get() =
        projects.flatMap { project -> project.channels.flatMap { it.entries } + project.loose } + elsewhere

    /** Every session listed, agents included. */
    val sessions: List<Session> get() = entries.flatMap { listOf(it.session) + it.agents }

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
                            val members = byChannel[channel.id].orEmpty()
                            ChannelGroup(
                                id = channel.id,
                                // The computer's app names a channel after its chat, but only while it is open.
                                title = channel.title.ifBlank { members.firstNotNullOfOrNull { it.session.title?.ifBlank { null } }.orEmpty() },
                                worktree = channel.worktree,
                                entries = members,
                            )
                        },
                        loose = loose[project.id].orEmpty(),
                    )
                },
                elsewhere = elsewhere,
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
                    ProjectGroup(id = "name/$name", name = name, channels = emptyList(), loose = members)
                }
            return AgentsTree(projects, unnamed)
        }

        /**
         * Waiting on the person, then working, then idle, then ended; the
         * most recently active first among equals: for lists that rank by
         * urgency, as Work does, not the tree, whose rows stay put.
         */
        val SessionOrder: Comparator<Session> = compareBy<Session> { rank(it) }
            .thenByDescending { it.activeAt ?: 0L }
            .thenBy { it.id }

        private fun rank(session: Session): Int = when {
            session.exited -> 4
            session.activity == Activity.Waiting -> 0
            session.atWork -> 1
            session.activity == Activity.Idle || session.standing == AgentStanding.Limited -> 2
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
    /** The most pressing state among its sessions, as a collapsed project shows it; see [RowMark.of]. */
    fun mark(dismissed: Set<String> = emptySet()): RowMark = RowMark.of(channels.flatMap { it.entries } + loose, dismissed)
}

data class ChannelGroup(
    val id: String,
    /** Its first chat's title until it is named; empty while that has none either. */
    val title: String,
    /** The linked worktree the channel works in, by branch; null for the main checkout. */
    val worktree: String?,
    val entries: List<SessionEntry>,
) {
    /** What its row shows of its sessions; see [RowMark.of]. */
    fun mark(dismissed: Set<String> = emptySet()): RowMark = RowMark.of(entries, dismissed)
}

/**
 * Each session with the agents it started beneath it, all in the order the
 * computer lists them. An agent whose owner isn't listed stands on its own.
 */
internal fun nestAgents(sessions: List<Session>): List<SessionEntry> {
    val lineages = sessions.mapTo(HashSet()) { it.lineage }
    fun ownerOf(session: Session): String? = session.agent
        ?.takeIf { it.owner == dev.cagents.mobile.protocol.AgentOwner.Session }
        ?.ownerLineage
        ?.takeIf { it != session.lineage && it in lineages }

    val agentsByOwner = sessions.filter { ownerOf(it) != null }.groupBy { ownerOf(it)!! }
    return sessions
        .filter { ownerOf(it) == null }
        .map { SessionEntry(it, agentsByOwner[it.lineage].orEmpty()) }
}

/**
 * What a channel's screen shows as tabs, by [key]: a channel's sessions, or
 * a session outside every channel with the agents it started. Its tabs keep
 * the computer's order, each session followed by the agents it started, so
 * none moves as their states change.
 */
data class ChannelPlace(
    val key: String,
    val project: ProjectGroup?,
    /** The channel it shows; null for a session outside every channel. */
    val channel: ChannelGroup?,
    val entries: List<SessionEntry>,
) {
    val tabs: List<Session> get() = entries.flatMap { listOf(it.session) + it.agents }

    /**
     * The tab to open on: the session most in need of the person, as its row
     * marks it, else the first. Null with no tabs.
     */
    fun opening(dismissed: Set<String> = emptySet()): Session? =
        RowMark.of(entries, dismissed).takeIf { it.needsYou }?.about ?: tabs.firstOrNull()

    companion object {
        fun channelKey(channel: String) = "channel/$channel"
        fun sessionKey(session: String) = "session/$session"
    }
}

/** The place [key] names, as [ChannelPlace.channelKey] or [ChannelPlace.sessionKey] made it; null once it's gone. */
fun AgentsTree.place(key: String): ChannelPlace? {
    key.removePrefixOrNull("channel/")?.let { id ->
        for (project in projects) {
            project.channels.firstOrNull { it.id == id }?.let { return ChannelPlace(key, project, it, it.entries) }
        }
        return null
    }
    val id = key.removePrefixOrNull("session/") ?: return null
    for (project in projects) {
        project.loose.firstOrNull { it.session.id == id }?.let { return ChannelPlace(key, project, null, listOf(it)) }
    }
    return elsewhere.firstOrNull { it.session.id == id }?.let { ChannelPlace(key, null, null, listOf(it)) }
}

/**
 * The key of the place that shows [session] as a tab: its channel, else the
 * session outside every channel that it is, or that started it. Null when
 * the computer doesn't list it.
 */
fun AgentsTree.placeOf(session: String): String? {
    fun SessionEntry.holds() = this.session.id == session || agents.any { it.id == session }
    for (project in projects) {
        project.channels.firstOrNull { channel -> channel.entries.any { it.holds() } }?.let { return ChannelPlace.channelKey(it.id) }
        project.loose.firstOrNull { it.holds() }?.let { return ChannelPlace.sessionKey(it.session.id) }
    }
    return elsewhere.firstOrNull { it.holds() }?.let { ChannelPlace.sessionKey(it.session.id) }
}

private fun String.removePrefixOrNull(prefix: String): String? = if (startsWith(prefix)) substring(prefix.length) else null
