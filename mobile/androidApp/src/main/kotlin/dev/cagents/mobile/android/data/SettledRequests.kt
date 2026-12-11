package dev.cagents.mobile.android.data

import android.content.SharedPreferences
import dev.cagents.mobile.client.SettledRequest
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.serialization.json.Json

/** Where [SettledRequests] keeps each computer's list, by key. */
interface TextStore {
    fun read(key: String): String?
    fun write(key: String, value: String)
}

/** A [TextStore] in [prefs]. */
class PreferencesTextStore(private val prefs: SharedPreferences) : TextStore {
    override fun read(key: String): String? = prefs.getString(key, null)
    override fun write(key: String, value: String) {
        prefs.edit().putString(key, value).apply()
    }
}

/**
 * The requests this phone answered, for each computer, kept across launches
 * so a conversation's transcript still shows them. Only the [limit] most
 * recent are kept, each answer once ([SettledRequest.sameAnswerAs]).
 *
 * Like [ComputerSet], it holds one computer's list at a time, and a change
 * made from what showed of another computer is dropped.
 */
class SettledRequests(
    private val store: TextStore,
    computer: String,
    private var changes: Int,
    private val limit: Int = 200,
) {
    private val json = Json { ignoreUnknownKeys = true }
    private var key = keyOf(computer)
    private val _values = MutableStateFlow(read(key))
    val values: StateFlow<List<SettledRequest>> = _values.asStateFlow()

    private fun keyOf(computer: String) = "settled/" + ConnectionSettings.idOf(computer)

    private fun read(key: String): List<SettledRequest> =
        store.read(key)?.let { runCatching { json.decodeFromString<List<SettledRequest>>(it) }.getOrNull() }.orEmpty()

    /** Holds [computer]'s list, as what the app shows turns to it after [changes] changes of computer. */
    @Synchronized
    fun load(computer: String, changes: Int) {
        if (changes == this.changes) return
        this.changes = changes
        key = keyOf(computer)
        _values.value = read(key)
    }

    /** Keeps [settled], answered on what showed after [changes] changes of computer; dropped if that's another's. */
    @Synchronized
    fun add(settled: SettledRequest, changes: Int) {
        if (changes != this.changes) return
        val next = (_values.value.filterNot { it.sameAnswerAs(settled) } + settled)
            .takeLast(limit)
        _values.value = next
        store.write(key, json.encodeToString(next))
    }
}
