package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.clickable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.Computer
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.ConnectionState

/** Which computer Projects and Work show, each with what waits there, as Attention counts it. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun ComputerSwitcher(app: AppViewModel, onChoose: (String) -> Unit, onPair: () -> Unit, onDismiss: () -> Unit) {
    val standings by app.standings.collectAsStateWithLifecycle()
    val current by app.current.collectAsStateWithLifecycle()
    val sheet = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = sheet) {
        Column(Modifier.keepSheetInView(sheet).verticalScroll(rememberScrollState()).navigationBarsPadding().padding(bottom = 8.dp)) {
            Text(
                "Show projects and work on",
                style = MaterialTheme.typography.titleMedium,
                modifier = Modifier.padding(horizontal = 24.dp, vertical = 8.dp).semantics { heading() },
            )
            Column(Modifier.selectableGroup()) {
                standings.forEach { one ->
                    val shows = one.id == current?.id
                    ListItem(
                        headlineContent = { Text(one.name, maxLines = 2, overflow = TextOverflow.Ellipsis) },
                        supportingContent = { Text(standingText(one)) },
                        leadingContent = { Icon(Icons.Outlined.Computer, null) },
                        trailingContent = if (shows) ({ Icon(Icons.Outlined.Check, null, tint = MaterialTheme.colorScheme.primary) }) else null,
                        colors = ListItemDefaults.colors(containerColor = if (shows) MaterialTheme.colorScheme.secondaryContainer else Color.Transparent),
                        modifier = Modifier.selectable(selected = shows, role = Role.RadioButton) { onChoose(one.id) },
                    )
                }
            }
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            PairAnother(onPair)
        }
    }
}

/** The way to add a computer, beneath the ones there are. */
@Composable
internal fun PairAnother(onPair: () -> Unit) {
    ListItem(
        headlineContent = { Text("Pair another computer", color = MaterialTheme.colorScheme.primary) },
        leadingContent = { Icon(Icons.Outlined.Add, null, tint = MaterialTheme.colorScheme.primary) },
        colors = ListItemDefaults.colors(containerColor = Color.Transparent),
        modifier = Modifier.clickable(role = Role.Button, onClick = onPair),
    )
}

/** How a computer stands: that it can't be reached, or what waits and works there. */
@Composable
internal fun standingText(one: Standing): AnnotatedString {
    val status = LocalStatusColors.current
    val error = MaterialTheme.colorScheme.error
    val age = one.link.lastHeard?.takeIf { one.away }?.let { ageOf(it) }
    return buildAnnotatedString {
        when {
            one.away -> {
                withStyle(SpanStyle(color = error)) {
                    append(
                        when (one.link.connection) {
                            ConnectionState.Offline -> "This phone is offline"
                            is ConnectionState.NeedsAction -> "Can’t connect"
                            else -> "Can’t be reached"
                        },
                    )
                }
                age?.let { append(" · last heard from $it") }
            }
            !one.link.loaded -> append("Connecting…")
            else -> {
                if (one.needsYou > 0) {
                    withStyle(SpanStyle(color = status.attention, fontWeight = FontWeight.Medium)) { append(if (one.needsYou == 1) "1 needs you" else "${one.needsYou} need you") }
                } else {
                    append("Nothing needs you")
                }
                if (one.working > 0) append(" · ${one.working} working")
            }
        }
    }
}
