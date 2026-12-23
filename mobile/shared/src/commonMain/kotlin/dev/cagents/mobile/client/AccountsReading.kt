package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.Accounts
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/** The computer's accounts as last read, and why the latest try to read them failed. */
data class AccountsShown(val accounts: Accounts? = null, val reading: Boolean = false, val failure: Exception? = null)

/** Reads the computer's accounts, keeping the last answer while the next is awaited or fails. */
class AccountsReading(private val scope: CoroutineScope, private val ask: suspend () -> Accounts) {
    private val _shown = MutableStateFlow(AccountsShown())
    val shown: StateFlow<AccountsShown> = _shown.asStateFlow()

    private var asking: Job? = null

    fun read() {
        asking?.cancel()
        _shown.update { it.copy(reading = true) }
        asking = scope.launch {
            _shown.value = try {
                AccountsShown(ask())
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                AccountsShown(_shown.value.accounts, failure = e)
            }
        }
    }
}
