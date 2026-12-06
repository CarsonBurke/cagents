package dev.cagents.mobile.android.data

import android.content.SharedPreferences
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.security.MessageDigest

/**
 * The projects and channels the person collapsed in Agents, for each
 * computer, kept across launches as the desktop sidebar keeps its own.
 * Everything starts expanded.
 */
class CollapsedGroups(private val prefs: SharedPreferences, private val computer: () -> String) {
    private val _collapsed = MutableStateFlow(read())
    /** Group keys, as [projectKey] and [channelKey] make them. */
    val collapsed: StateFlow<Set<String>> = _collapsed.asStateFlow()

    // The computer's identity joins its parts with NULs, which the
    // preferences' XML can't hold.
    private fun key() = "collapsed/" + MessageDigest.getInstance("SHA-256")
        .digest(computer().toByteArray())
        .joinToString("") { "%02x".format(it) }
        .take(32)

    private fun read(): Set<String> = prefs.getStringSet(key(), emptySet()).orEmpty().toSet()

    /** Reads the current computer's groups again, as after switching computers. */
    fun reload() {
        _collapsed.value = read()
    }

    fun toggle(group: String) {
        val next = _collapsed.value.let { if (group in it) it - group else it + group }
        _collapsed.value = next
        prefs.edit().putStringSet(key(), next).apply()
    }

    companion object {
        fun projectKey(id: String) = "project/$id"
        fun channelKey(id: String) = "channel/$id"
    }
}
