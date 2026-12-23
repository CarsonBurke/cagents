package dev.cagents.mobile.client

import dev.cagents.mobile.protocol.AccountProvider
import dev.cagents.mobile.protocol.AccountState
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

/** Where new agents of [provider] are to start: on [account], or, without one, where the computer picks. Chosen from the accounts of [revision]. */
data class DefaultChoice(val provider: AccountProvider, val account: AccountUsage?, val revision: Long)

/** What the person can choose for [provider], in the order it shows: null in place of an account leaves it to the computer. */
fun Accounts.defaultChoices(provider: AccountProvider): List<DefaultChoice> {
    val from = revision ?: return emptyList()
    // With one account there is nothing to choose between.
    if (provider.accounts.size < 2) return emptyList()
    val accounts = provider.accounts.filter { it.id != null && !it.default }.map { DefaultChoice(provider, it, from) }
    return listOfNotNull(DefaultChoice(provider, null, from).takeUnless { provider.automatic }) + accounts
}

/** What asks whether to make [choice]. */
fun defaultQuestion(choice: DefaultChoice): String =
    choice.account?.let { "Use ${it.name} for new chats?" } ?: "Let cagents choose the account?"

/** What [choice] changes on [computer], and what it doesn't, said before it is made. */
fun defaultWarning(choice: DefaultChoice, computer: String, clock: LocalClock): String {
    val provider = choice.provider
    val account = choice.account
    val new = if (provider.shells) "New ${provider.label} chats, agents and shell terminals" else "New ${provider.label} chats and agents"
    val change = if (account == null) {
        "$new on $computer each start with the account cagents picks, by what every account has left."
    } else {
        "$new on $computer start with ${account.name}. While it is signed out or out of usage, they start with another account."
    }
    val now = account?.let {
        when (it.state) {
            AccountState.Limited -> "It is out of usage now${it.backAt?.takeUnless(clock::passed)?.let { at -> ", until ${clock.moment(at)}" }.orEmpty()}."
            AccountState.SignedOut -> "It is signed out now: sign in again on $computer."
            else -> null
        }
    }
    val kept = "Open chats stay with the account they have, and a project with its own account keeps to it."
    return listOfNotNull(change, now, kept).joinToString(" ")
}

/** The computer's accounts as last read, and why the latest try to read them failed. */
data class AccountsShown(
    val accounts: Accounts? = null,
    val reading: Boolean = false,
    val failure: Exception? = null,
    /** The default the person chose, until the computer answers. */
    val choosing: DefaultChoice? = null,
)

/** Reads the computer's accounts, keeping the last answer while the next is awaited or fails, and chooses the default ones. */
class AccountsReading(
    private val scope: CoroutineScope,
    private val decide: suspend (DefaultChoice) -> Accounts?,
    private val ask: suspend () -> Accounts,
) {
    private val _shown = MutableStateFlow(AccountsShown())
    val shown: StateFlow<AccountsShown> = _shown.asStateFlow()

    private var asking: Job? = null

    fun read() {
        // What the person chose is answered before anything else, with the accounts as they then are.
        if (_shown.value.choosing != null) return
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

    /**
     * Makes [choice], unless another is under way, and throws why it wasn't
     * made or may not have been. It is asked for once: after a lost answer
     * the accounts are read again, which shows what became of it.
     */
    suspend fun choose(choice: DefaultChoice) {
        if (_shown.value.choosing != null) return
        asking?.cancel()
        _shown.update { it.copy(reading = false, choosing = choice) }
        val now = try {
            decide(choice)
        } catch (e: Exception) {
            _shown.update { it.copy(choosing = null) }
            if (e !is CancellationException) read()
            throw e
        }
        _shown.update { if (now != null) AccountsShown(now) else it.copy(choosing = null) }
        if (now == null) read()
    }
}
