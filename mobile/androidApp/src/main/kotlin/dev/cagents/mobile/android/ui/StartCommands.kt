package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Catalog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch

/** The commands and skills [asked] for; [catalog] is null until the computer has said. */
internal data class CommandsState(val asked: Call.ReadWorkCommands? = null, val catalog: Catalog? = null) {
    /** What a chat started as [request] can begin with, never what another could. */
    fun of(request: Call.ReadWorkCommands?): Catalog = catalog?.takeIf { knows(request) } ?: NONE

    /** Whether the computer has said what a chat started as [request] can begin with. */
    fun knows(request: Call.ReadWorkCommands?): Boolean = catalog != null && request != null && asked == request

    private companion object {
        val NONE = Catalog()
    }
}

/**
 * The commands and skills a new chat can begin with, loaded as its sheet
 * asks. They only spare typing, so one that can't be read is no problem to
 * tell of: the message box is then as plain as an older computer leaves it.
 */
internal class StartCommands(
    private val scope: CoroutineScope,
    private val read: suspend (Call.ReadWorkCommands) -> Catalog,
) {
    private val _state = MutableStateFlow(CommandsState())
    val state: StateFlow<CommandsState> = _state.asStateFlow()

    private var loading: Job? = null

    /** Loads what [request] asks for, unless that is loaded or loading already; after a failure it is asked again. */
    fun load(request: Call.ReadWorkCommands) {
        if (request == _state.value.asked && (_state.value.catalog != null || loading?.isActive == true)) return
        loading?.cancel()
        _state.value = CommandsState(request)
        loading = scope.launch {
            val catalog = try {
                read(request)
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                return@launch
            }
            _state.value = CommandsState(request, catalog)
        }
    }

    fun close() {
        loading?.cancel()
    }
}
