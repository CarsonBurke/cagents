package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.DataUsage
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.repeatOnLifecycle
import dev.cagents.mobile.client.AccountsWatch
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.client.resetsIn
import dev.cagents.mobile.protocol.AccountProvider
import dev.cagents.mobile.protocol.AccountUsage
import dev.cagents.mobile.protocol.UsageLimit
import kotlinx.coroutines.delay

/** What each account on the computer has left, and when it resets. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun AccountsScreen(
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    /** Null where the list it came from shows beside it. */
    onBack: (() -> Unit)?,
    onSettings: () -> Unit,
) {
    val link by vm.link.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val computer = computerName(settings.name, link.host, settings.host).ifBlank { "your computer" }
    val watch = vm.accounts
    val shown by watch.shown.collectAsStateWithLifecycle()
    val now = rememberNow()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(watch, link.live) {
        if (!link.live) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            try {
                while (true) {
                    watch.refresh()
                    delay(AccountsWatch.STALE_AFTER)
                }
            } finally {
                watch.stop()
            }
        }
    }

    Scaffold(
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            Column {
                TopAppBar(
                    navigationIcon = {
                        onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
                    },
                    title = {
                        Column {
                            Text("Usage", maxLines = 1, overflow = TextOverflow.Ellipsis)
                            Text(
                                "Accounts on $computer",
                                style = MaterialTheme.typography.labelMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    },
                )
                ConnectionBanner(
                    connection = link.connection,
                    hasData = shown.accounts != null,
                    live = link.live,
                    lastHeard = link.lastHeard,
                    computer = computer,
                    onRetry = vm::retryNow,
                    onSettings = onSettings,
                    onReviewHostKey = vm::reviewHostKey,
                )
            }
        },
    ) { padding ->
        val providers = shown.accounts?.providers
        val failure = shown.failure
        when {
            providers == null && failure != null -> EmptyState(
                Icons.Outlined.DataUsage,
                "Couldn't read the accounts",
                vm.explainAccounts(failure),
                Modifier.padding(padding),
                action = { TextButton(onClick = watch::refresh, enabled = link.live) { Text("Try again") } },
            )
            providers == null -> if (shown.reading) {
                Column(Modifier.fillMaxSize().padding(padding), Arrangement.Center, Alignment.CenterHorizontally) { CircularProgressIndicator() }
            }
            providers.isEmpty() -> EmptyState(
                Icons.Outlined.DataUsage,
                "No accounts",
                "Accounts of the agents you use on $computer appear here with what they have left.",
                Modifier.padding(padding),
            )
            else -> LazyColumn(
                contentPadding = PaddingValues(top = padding.calculateTopPadding(), bottom = padding.calculateBottomPadding() + 16.dp),
                modifier = Modifier.fillMaxSize(),
            ) {
                failure?.let {
                    item(key = "failure") {
                        Text(
                            "Couldn't read them again: ${vm.explainAccounts(it)}",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.clearOfSides().padding(horizontal = 16.dp, vertical = 8.dp).semantics { liveRegion = LiveRegionMode.Polite },
                        )
                    }
                }
                providers.forEach { provider ->
                    item(key = "provider/${provider.id}", contentType = "provider") { ProviderHeader(provider) }
                    items(provider.accounts, key = { "account/${it.id}" }, contentType = { "account" }) { account ->
                        AccountCard(
                            account,
                            // With one there is nothing to tell apart.
                            showsDefault = provider.accounts.size > 1,
                            computer = computer,
                            checking = shown.checking == account.id,
                            problem = shown.problems[account.id]?.let(vm::explainAccounts),
                            now = now,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun ProviderHeader(provider: AccountProvider) {
    Column(Modifier.fillMaxWidth().clearOfSides().padding(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 4.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (hasProviderMark(provider.id)) ProviderMark(provider.id, 18.dp)
            Text(provider.label, style = MaterialTheme.typography.titleMedium, modifier = Modifier.semantics { heading() })
        }
        if (provider.automatic && provider.accounts.size > 1) {
            Text(
                "Moves to another account by itself when one runs out",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

/** An account: what is left of each of its limits, or why that isn't known. */
@Composable
private fun AccountCard(account: AccountUsage, showsDefault: Boolean, computer: String, checking: Boolean, problem: String?, now: Long) {
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainer,
        shape = MaterialTheme.shapes.medium,
        modifier = Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp, vertical = 4.dp),
    ) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Column {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        account.label,
                        style = MaterialTheme.typography.titleSmall,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f).alignByBaseline(),
                    )
                    account.plan?.let {
                        Text(it, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.alignByBaseline())
                    }
                }
                if (showsDefault && account.default) {
                    Text("New conversations start here", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                when {
                    account.signedOut -> Standing("Signed out. Sign in again on $computer.", MaterialTheme.colorScheme.error)
                    account.limited -> Standing("Out of usage", MaterialTheme.colorScheme.error)
                }
            }
            account.limits.forEach { LimitRow(it, now) }
            account.extraUsage?.let {
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("Extra usage", style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f))
                    Text(it, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            if (!account.signedOut && account.limits.isEmpty()) {
                Text(
                    account.detail ?: if (account.readAt == null) "Not read yet." else "It reports no limits.",
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            Freshness(account, checking, problem, now)
        }
    }
}

@Composable
private fun Standing(text: String, color: Color) {
    Text(text, style = MaterialTheme.typography.bodyMedium, color = color)
}

/** A limit: what is left of it as a bar and a figure, and when it resets. */
@Composable
private fun LimitRow(limit: UsageLimit, now: Long) {
    val left = limit.leftPercent
    val resets = resetsIn(limit.resetsAt, now)
    val figure = left?.let { "$it% left" }
    // Yellow asks for nothing here, so only what has run out or nearly has stands out.
    val color = when {
        left == null -> MaterialTheme.colorScheme.outline
        left == 0 -> MaterialTheme.colorScheme.error
        left <= NEARLY_OUT -> LocalStatusColors.current.attention
        else -> MaterialTheme.colorScheme.primary
    }
    Column(
        Modifier.clearAndSetSemantics { contentDescription = listOfNotNull(limit.label, figure, resets).joinToString(", ") },
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(limit.label, style = MaterialTheme.typography.bodyMedium, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f))
            figure?.let { Text(it, style = MaterialTheme.typography.bodyMedium, color = if (left <= NEARLY_OUT) color else Color.Unspecified) }
        }
        LinearProgressIndicator(
            progress = { (left ?: 0) / 100f },
            color = color,
            trackColor = MaterialTheme.colorScheme.surfaceContainerHighest,
            strokeCap = StrokeCap.Round,
            gapSize = 0.dp,
            drawStopIndicator = {},
            modifier = Modifier.fillMaxWidth(),
        )
        resets?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant) }
    }
}

/** At or below what is left, in percent, a limit is nearly out. */
private const val NEARLY_OUT = 10

/** How old the figures are, that they are being asked for, or why they couldn't be. */
@Composable
private fun Freshness(account: AccountUsage, checking: Boolean, problem: String?, now: Long) {
    val read = spokenAge(account.readAt, now)?.let { "Checked $it" }
    // One height, so the cards below stay put as each is checked.
    Row(Modifier.heightIn(min = 20.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        if (checking) CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 2.dp)
        val text = when {
            checking -> "Checking…"
            problem != null -> listOfNotNull(read, "couldn't check again: $problem".replaceFirstChar { if (read == null) it.uppercaseChar() else it }).joinToString("; ")
            else -> read
        }
        text?.let {
            Text(
                it,
                style = MaterialTheme.typography.bodySmall,
                color = if (problem != null && !checking) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}
