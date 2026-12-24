package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Session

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
         * chat's own names or its channel's or project's. A project or
         * channel whose own names have them all shows whole.
         */
        fun of(tree: AgentsTree, query: String): FoundAgents {
            val words = Words(query)
            fun find(entries: List<SessionEntry>, project: String): List<SessionEntry> = entries.mapNotNull { entry ->
                val own = words.allIn(project, namesOf(entry.session))
                val agents = entry.agents.filter { words.allIn(project, namesOf(it)) }
                // An agent found shows beneath the one that started it, which its place is named by.
                if (own || agents.isNotEmpty()) SessionEntry(entry.session, agents) else null
            }

            val projects = tree.projects.mapNotNull { project ->
                val channels = project.channels.mapNotNull { channel ->
                    val place = listOfNotNull(project.name, channel.title, channel.worktree).joinToString("\n")
                    val whole = words.allIn(place)
                    val all = channel.entries.flatMap { listOf(it.session) + it.agents }
                    val tabs = all
                        .filter { whole || words.allIn(place, namesOf(it)) }
                        // The channel's row stands for its tabs when its names match, save for those named so themselves.
                        .filter { !whole || words.anyIn(it.title.orEmpty()) }
                    val only = tabs.singleOrNull()?.takeIf { all.size == 1 && (it.title.isNullOrBlank() || it.title == channel.title) }
                    when {
                        only != null -> FoundChannel(channel, only = only)
                        tabs.isNotEmpty() || whole -> FoundChannel(channel, tabs)
                        else -> null
                    }
                }
                val loose = find(project.loose, project.name)
                if (channels.isNotEmpty() || loose.isNotEmpty() || words.allIn(project.name)) {
                    FoundProject(project, channels, loose)
                } else {
                    null
                }
            }
            return FoundAgents(projects, find(tree.elsewhere, ""))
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
