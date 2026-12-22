package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.AccountUsage
import dev.cagents.mobile.protocol.Accounts
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/** What the accounts screen shows. */
data class AccountsShown(
    /** Null until the computer first says. */
    val accounts: Accounts? = null,
    /** Whether the computer is being asked for them. */
    val reading: Boolean = false,
    /** The account whose provider is being asked what is left, by its ID. */
    val checking: String? = null,
    /** Why each account's last check gave nothing, by its ID. */
    val problems: Map<String, Exception> = emptyMap(),
    /** Why the last read gave nothing. */
    val failure: Exception? = null,
)

/**
 * What each account on the computer has left, while the person looks. The
 * computer only keeps old figures while nobody is at its window, so those
 * past [STALE_AFTER] are asked for again, one account at a time since each
 * starts its provider's command there.
 */
class AccountsWatch(
    private val scope: CoroutineScope,
    private val now: () -> Long,
    private val read: suspend () -> Accounts,
    private val check: suspend (String) -> Accounts,
) {
    private val _shown = MutableStateFlow(AccountsShown())
    val shown: StateFlow<AccountsShown> = _shown.asStateFlow()

    private var asking: Job? = null

    /** Reads what the computer knows, then has it ask about what is old. One already under way is left to finish. */
    fun refresh() {
        if (asking?.isActive == true) return
        _shown.update { it.copy(reading = true, failure = null) }
        asking = scope.launch {
            val accounts = try {
                read()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                _shown.update { it.copy(reading = false, failure = e) }
                return@launch
            }
            _shown.update { it.copy(accounts = accounts, reading = false, problems = emptyMap()) }
            accounts.providers.flatMap { it.accounts }.filter { it.isOld(now()) }.forEach { check(it) }
        }
    }

    /** The person left, or the connection was lost: nothing more is asked for. */
    fun stop() {
        asking?.cancel()
        _shown.update { it.copy(reading = false, checking = null) }
    }

    private suspend fun check(account: AccountUsage) {
        _shown.update { it.copy(checking = account.id) }
        try {
            val accounts = check(account.id)
            _shown.update { it.copy(accounts = accounts, checking = null) }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            _shown.update { it.copy(checking = null, problems = it.problems + (account.id to e)) }
        }
    }

    companion object {
        /** How old figures are asked for again, as in cagents on the computer while its window is looked at. */
        const val STALE_AFTER = 5 * 60_000L
    }
}

/** Whether what is known of [this] account is worth asking for again. */
private fun AccountUsage.isOld(now: Long): Boolean =
    readAt == null || now - readAt >= AccountsWatch.STALE_AFTER || limits.any { it.leftPercent == null }

/** When a limit resets, such as "Resets in 3 h"; null when the provider doesn't say. */
fun resetsIn(resetsAt: Long?, now: Long): String? = when {
    resetsAt == null -> null
    resetsAt <= now -> "Has reset"
    else -> "Resets in ${shortSpan(resetsAt - now)}"
}
