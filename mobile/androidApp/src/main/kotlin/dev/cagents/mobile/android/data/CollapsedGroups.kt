package dev.cagents.mobile.android.data

import android.content.SharedPreferences
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.security.MessageDigest

/** A set of strings kept for each computer across launches. */
open class ComputerSet(
    private val prefs: SharedPreferences,
    private val prefix: String,
    private val computer: () -> String,
) {
    private val _values = MutableStateFlow(read())
    val values: StateFlow<Set<String>> = _values.asStateFlow()

    // The computer's identity joins its parts with NULs, which the
    // preferences' XML can't hold.
    private fun key() = prefix + MessageDigest.getInstance("SHA-256")
        .digest(computer().toByteArray())
        .joinToString("") { "%02x".format(it) }
        .take(32)

    private fun read(): Set<String> = prefs.getStringSet(key(), emptySet()).orEmpty().toSet()

    /** Reads the current computer's set again, as after switching computers. */
    fun reload() {
        _values.value = read()
    }

    fun set(next: Set<String>) {
        if (next == _values.value) return
        _values.value = next
        prefs.edit().putStringSet(key(), next).apply()
    }
}

/**
 * The projects and channels the person collapsed in Agents, for each
 * computer, kept across launches as the desktop sidebar keeps its own.
 * Everything starts expanded.
 */
class CollapsedGroups(prefs: SharedPreferences, computer: () -> String) : ComputerSet(prefs, "collapsed/", computer) {
    /** Group keys, as [projectKey] and [channelKey] make them. */
    val collapsed: StateFlow<Set<String>> get() = values

    fun toggle(group: String) = set(values.value.let { if (group in it) it - group else it + group })

    companion object {
        fun projectKey(id: String) = "project/$id"
        fun channelKey(id: String) = "channel/$id"
    }
}

/**
 * The notices Attention showed as news when the person last looked at it,
 * for each computer, so its dot marks only what came since.
 */
class SeenNotices(prefs: SharedPreferences, computer: () -> String) : ComputerSet(prefs, "seen/", computer)
