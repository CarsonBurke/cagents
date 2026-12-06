@file:OptIn(ExperimentalMaterial3Api::class)

package dev.cagents.mobile.android.mockups

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.RemoteInput
import android.content.Intent
import android.graphics.drawable.Icon as PlatformIcon
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.automirrored.outlined.Undo
import androidx.compose.material.icons.outlined.AccountCircle
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.AttachFile
import androidx.compose.material.icons.automirrored.outlined.CallSplit
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.ChecklistRtl
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Code
import androidx.compose.material.icons.outlined.Computer
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.EditNote
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.FolderOpen
import androidx.compose.material.icons.outlined.History
import androidx.compose.material.icons.outlined.Inbox
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material.icons.outlined.KeyboardArrowUp
import androidx.compose.material.icons.outlined.Mic
import androidx.compose.material.icons.outlined.MoreVert
import androidx.compose.material.icons.outlined.PanTool
import androidx.compose.material.icons.outlined.Psychology
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material.icons.outlined.SmartToy
import androidx.compose.material.icons.outlined.Speed
import androidx.compose.material.icons.outlined.Stop
import androidx.compose.material.icons.outlined.Tag
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material.icons.outlined.ViewKanban
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExtendedFloatingActionButton
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.PrimaryTabRow
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.VerticalDivider
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import dev.cagents.mobile.android.R
import dev.cagents.mobile.android.ui.CagentsTheme
import dev.cagents.mobile.android.ui.LocalStatusColors

/**
 * Proposed screens for the redesign, rendered with the app's own theme so
 * they can be captured on the emulator. Debug builds only; not product code.
 *
 *   adb shell am start -n dev.cagents.mobile.debug/dev.cagents.mobile.android.mockups.MockupActivity --es screen inbox
 */
class MockupActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        val screen = intent.getStringExtra("screen") ?: "inbox"
        if (screen == "notification") postNotifications()
        setContent { CagentsTheme { Mockup(screen) } }
    }

    private fun postNotifications() {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel("needs-you", "Agents that need you", NotificationManager.IMPORTANCE_HIGH),
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MockupActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val reply = PendingIntent.getActivity(
            this, 1, Intent(this, MockupActivity::class.java), PendingIntent.FLAG_MUTABLE,
        )
        val icon = PlatformIcon.createWithResource(this, R.mipmap.ic_launcher_foreground)
        fun action(label: String, intent: PendingIntent) = Notification.Action.Builder(icon, label, intent).build()
        val approval = Notification.Builder(this, "needs-you")
            .setGroup("approval")
            .setSmallIcon(icon)
            .setContentTitle("Sidebar rail wants to run a command")
            .setContentText("rm -rf target/snapshots && cargo test -p cagents-ui-kit rail::")
            .setStyle(
                Notification.BigTextStyle().bigText(
                    "rm -rf target/snapshots && cargo test -p cagents-ui-kit rail::\nClear stale snapshots and rerun the rail tests",
                ),
            )
            .setSubText("fw16 · cagents")
            .setContentIntent(open)
            .addAction(action("Allow once", open))
            .addAction(action("Deny", open))
            .addAction(action("Open", open))
            .build()
        val question = Notification.Builder(this, "needs-you")
            .setGroup("question")
            .setSmallIcon(icon)
            .setContentTitle("Crash on resume asks: which report first?")
            .setContentText("Newest · Most frequent · Oldest open")
            .setSubText("fw16 · ferry")
            .setContentIntent(open)
            .addAction(action("Most frequent", open))
            .addAction(action("Newest", open))
            .addAction(
                Notification.Action.Builder(icon, "Answer", reply)
                    .addRemoteInput(RemoteInput.Builder("answer").setLabel("Your answer").build())
                    .build(),
            )
            .build()
        val done = Notification.Builder(this, "needs-you")
            .setGroup("done")
            .setSmallIcon(icon)
            .setContentTitle("Markdown export finished")
            .setContentText("Fixed the export's last page · 1 file changed")
            .setSubText("fw16 · journal")
            .setContentIntent(open)
            .addAction(action("Review changes", open))
            .addAction(
                Notification.Action.Builder(icon, "Reply", reply)
                    .addRemoteInput(RemoteInput.Builder("reply").setLabel("Message the agent").build())
                    .build(),
            )
            .build()
        manager.notify(3, done)
        manager.notify(2, question)
        manager.notify(1, approval)
    }
}

@Composable
private fun Mockup(screen: String) {
    when (screen) {
        "agents" -> AgentsScreen()
        "new-agent" -> NewAgentScreen()
        "working" -> WorkingScreen()
        "approval" -> ApprovalScreen()
        "question" -> QuestionScreen()
        "changes" -> ChangesScreen()
        "terminal" -> TerminalScreen()
        "usage" -> UsageScreen()
        "tablet" -> TabletScreen()
        "history" -> HistoryScreen()
        "commands" -> CommandsScreen()
        "work" -> WorkScreen()
        "offline" -> InboxScreen(offline = true)
        else -> InboxScreen(offline = false)
    }
}

// ---------------------------------------------------------------- shared parts

private val Mono = FontFamily.Monospace

@Composable
private fun ComputerTitle(subtitle: String? = null) {
    Column {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text("fw16", style = MaterialTheme.typography.titleLarge)
            Icon(Icons.Outlined.ExpandMore, null, Modifier.size(20.dp))
        }
        if (subtitle != null) {
            Text(subtitle, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@Composable
private fun TopLevelBar(subtitle: String? = null) {
    TopAppBar(
        title = { ComputerTitle(subtitle) },
        actions = {
            IconButton(onClick = {}) { Icon(Icons.Outlined.Search, "Search") }
            IconButton(onClick = {}) { Icon(Icons.Outlined.Speed, "Usage and accounts") }
            IconButton(onClick = {}) { Icon(Icons.Outlined.Settings, "Settings") }
        },
    )
}

@Composable
private fun BottomNav(selected: Int) {
    NavigationBar {
        NavigationBarItem(
            selected = selected == 0, onClick = {},
            icon = { BadgedBox(badge = { Badge { Text("3") } }) { Icon(Icons.Outlined.Inbox, null) } },
            label = { Text("Inbox") },
        )
        NavigationBarItem(
            selected = selected == 1, onClick = {},
            icon = { Icon(Icons.Outlined.SmartToy, null) }, label = { Text("Agents") },
        )
        NavigationBarItem(
            selected = selected == 2, onClick = {},
            icon = { Icon(Icons.Outlined.ViewKanban, null) }, label = { Text("Work") },
        )
    }
}

@Composable
private fun NewAgentFab() {
    ExtendedFloatingActionButton(
        onClick = {},
        icon = { Icon(Icons.Outlined.Add, null) },
        text = { Text("New agent") },
    )
}

@Composable
private fun Where(project: String, channel: String, modifier: Modifier = Modifier) {
    Row(modifier, verticalAlignment = Alignment.CenterVertically) {
        Icon(Icons.Outlined.FolderOpen, null, Modifier.size(14.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(4.dp))
        Text(
            "$project  ·  $channel",
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun CodeBlock(text: String, modifier: Modifier = Modifier) {
    Surface(
        modifier.fillMaxWidth(),
        shape = RoundedCornerShape(10.dp),
        color = MaterialTheme.colorScheme.surfaceContainerHighest,
    ) {
        Text(text, Modifier.padding(12.dp), fontFamily = Mono, fontSize = 13.sp, lineHeight = 18.sp)
    }
}

@Composable
private fun StatusDot(color: Color) {
    Box(Modifier.size(10.dp).clip(CircleShape).background(color))
}

// ---------------------------------------------------------------- inbox

@Composable
private fun InboxScreen(offline: Boolean) {
    Scaffold(
        topBar = { TopLevelBar(if (offline) null else "3 need you · 3 working") },
        bottomBar = { BottomNav(0) },
        floatingActionButton = { NewAgentFab() },
    ) { padding ->
        Column(
            Modifier.padding(padding).fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (offline) OfflineBanner()
            InboxApproval(stale = offline)
            InboxQuestion()
            InboxFailed()
            SectionLabel("Finished since you looked")
            InboxFinished()
            Spacer(Modifier.height(88.dp))
        }
    }
}

@Composable
private fun OfflineBanner() {
    Surface(color = MaterialTheme.colorScheme.secondaryContainer, shape = RoundedCornerShape(12.dp)) {
        Row(Modifier.padding(12.dp).fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f)) {
                Text("Reconnecting to fw16…", style = MaterialTheme.typography.titleSmall)
                Text(
                    "Last updated 2 min ago. Actions wait until it's back.",
                    style = MaterialTheme.typography.bodySmall,
                )
            }
            TextButton(onClick = {}) { Text("Details") }
        }
    }
}

@Composable
private fun SectionLabel(text: String) {
    Text(
        text, Modifier.padding(top = 8.dp),
        style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary,
    )
}

@Composable
private fun CardHeader(icon: ImageVector, tint: Color, kind: String, title: String, project: String, channel: String, age: String) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Icon(icon, null, Modifier.size(18.dp), tint = tint)
        Spacer(Modifier.width(6.dp))
        Text(kind, style = MaterialTheme.typography.labelLarge, color = tint)
        Spacer(Modifier.weight(1f))
        Text(age, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
    Spacer(Modifier.height(6.dp))
    Text(title, style = MaterialTheme.typography.titleMedium, maxLines = 2, overflow = TextOverflow.Ellipsis)
    Where(project, channel, Modifier.padding(top = 2.dp))
}

@Composable
private fun InboxApproval(stale: Boolean) {
    val attention = LocalStatusColors.current.attention
    ElevatedCardBox {
        CardHeader(Icons.Outlined.PanTool, attention, "Wants to run a command", "Fix the rail badge counting waiting agents twice", "cagents", "Sidebar rail", "2m")
        Spacer(Modifier.height(10.dp))
        CodeBlock("rm -rf target/snapshots &&\ncargo test -p cagents-ui-kit rail::")
        Text(
            "Clear stale snapshots and rerun the rail tests",
            Modifier.padding(top = 6.dp), style = MaterialTheme.typography.bodyMedium,
        )
        Spacer(Modifier.height(10.dp))
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            Button(onClick = {}, enabled = !stale) { Text("Allow once") }
            OutlinedButton(onClick = {}, enabled = !stale) { Text("Deny…") }
            Spacer(Modifier.weight(1f))
            IconButton(onClick = {}) { Icon(Icons.Outlined.MoreVert, "Always allow, open") }
        }
    }
}

@Composable
private fun InboxQuestion() {
    val attention = LocalStatusColors.current.attention
    ElevatedCardBox {
        CardHeader(Icons.Outlined.PanTool, attention, "Asks you", "Which crash report should I start with?", "ferry", "Crash on resume", "5m")
        Spacer(Modifier.height(8.dp))
        listOf(
            "Newest" to "From this morning's TestFlight build",
            "Most frequent" to "Seen 40 times this week",
            "Oldest open" to "Reported by a customer in October",
        ).forEach { (label, detail) -> OptionRow(label, detail, selected = false, compact = true) }
        TextButton(onClick = {}, contentPadding = PaddingValues(horizontal = 4.dp)) { Text("Type another answer") }
    }
}

@Composable
private fun InboxFailed() {
    ElevatedCardBox {
        CardHeader(
            Icons.Outlined.ErrorOutline, MaterialTheme.colorScheme.error, "Stopped with an error",
            "Run the full evaluation suite against the new tokenizer", "glacier-ml", "Eval harness", "18m",
        )
        Text(
            "The test runner crashed: signal 9 (out of memory).",
            Modifier.padding(top = 8.dp), style = MaterialTheme.typography.bodyMedium,
        )
        Row(Modifier.padding(top = 8.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            FilledTonalButton(onClick = {}) { Text("Open") }
            OutlinedButton(onClick = {}) { Text("Retry") }
            TextButton(onClick = {}) { Text("Dismiss") }
        }
    }
}

@Composable
private fun InboxFinished() {
    OutlinedCard(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp)) {
            CardHeader(
                Icons.Outlined.CheckCircle, LocalStatusColors.current.success, "Finished",
                "Fix the Markdown export dropping its last row", "journal", "Markdown export", "34m",
            )
            Text(
                "Fixed: the loop stopped one page early. cargo test export passes.",
                Modifier.padding(top = 8.dp), style = MaterialTheme.typography.bodyMedium,
                maxLines = 2, overflow = TextOverflow.Ellipsis,
            )
            Row(Modifier.padding(top = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                AssistChip(onClick = {}, label = { Text("1 file  +1 −1") }, leadingIcon = { Icon(Icons.Outlined.Description, null, Modifier.size(18.dp)) })
                Spacer(Modifier.width(8.dp))
                AssistChip(onClick = {}, label = { Text("Reply") })
            }
        }
    }
}

@Composable
private fun ElevatedCardBox(content: @Composable () -> Unit) {
    Card(
        Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerHigh),
    ) {
        Column(Modifier.padding(16.dp)) { content() }
    }
}

@Composable
private fun OptionRow(label: String, detail: String, selected: Boolean, compact: Boolean = false) {
    Row(
        Modifier
            .fillMaxWidth()
            .padding(vertical = if (compact) 2.dp else 4.dp)
            .clip(RoundedCornerShape(12.dp))
            .border(
                1.dp,
                if (selected) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.outlineVariant,
                RoundedCornerShape(12.dp),
            )
            .background(if (selected) MaterialTheme.colorScheme.secondaryContainer else Color.Transparent)
            .padding(horizontal = 12.dp, vertical = if (compact) 8.dp else 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(label, style = MaterialTheme.typography.titleSmall)
            Text(detail, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        if (selected) Icon(Icons.Outlined.Check, null, tint = MaterialTheme.colorScheme.primary)
    }
}

// ---------------------------------------------------------------- agents

private data class AgentRow(val title: String, val state: String, val age: String, val kind: Kind, val terminal: Boolean = false)
private enum class Kind { Attention, Working, Done, Failed }

@Composable
private fun AgentsScreen() {
    Scaffold(
        topBar = { TopLevelBar() },
        bottomBar = { BottomNav(1) },
        floatingActionButton = { NewAgentFab() },
    ) { padding ->
        Column(Modifier.padding(padding).fillMaxSize().verticalScroll(rememberScrollState())) {
            Row(
                Modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 16.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                FilterChip(true, {}, { Text("All") })
                FilterChip(false, {}, { Text("Needs you 3") })
                FilterChip(false, {}, { Text("Working 3") })
                FilterChip(false, {}, { Text("Finished") })
            }
            ProjectGroup(
                "billing-service", "main · 2 worktrees",
                listOf(
                    "Invoice rounding" to listOf(AgentRow("Fix the invoice rounding drift on large invoices", "Working · running tests · Sonnet", "1m", Kind.Working)),
                ),
            )
            ProjectGroup(
                "cagents", "rail-badges worktree",
                listOf(
                    "Sidebar rail" to listOf(AgentRow("Fix the rail badge counting waiting agents twice", "Wants to run a command", "2m", Kind.Attention)),
                ),
            )
            ProjectGroup(
                "edge-proxy", "main",
                listOf(
                    "TLS renewals" to listOf(AgentRow("Renew the staging TLS certificates", "Working · Renewing… · terminal", "1m", Kind.Working, terminal = true)),
                ),
            )
            ProjectGroup(
                "journal", "main",
                listOf(
                    "Markdown export" to listOf(AgentRow("Fix the Markdown export dropping its last row", "Finished · 1 file changed", "34m", Kind.Done)),
                    "Sync conflicts" to listOf(AgentRow("Clean up the offline-mode branch", "Wants to run git clean · terminal", "6m", Kind.Attention, terminal = true)),
                ),
            )
            ProjectGroup(
                "glacier-ml", "main",
                listOf(
                    "Eval harness" to listOf(AgentRow("Run the full evaluation suite against the new tokenizer", "Failed · out of memory", "18m", Kind.Failed)),
                ),
            )
            Spacer(Modifier.height(88.dp))
        }
    }
}

@Composable
private fun ProjectGroup(project: String, branch: String, channels: List<Pair<String, List<AgentRow>>>) {
    Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp, top = 16.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(Icons.Outlined.FolderOpen, null, Modifier.size(18.dp), tint = MaterialTheme.colorScheme.primary)
        Spacer(Modifier.width(8.dp))
        Text(project, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
        Spacer(Modifier.width(8.dp))
        Text(branch, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.weight(1f))
        IconButton(onClick = {}) { Icon(Icons.Outlined.Add, "New agent in $project", Modifier.size(20.dp)) }
    }
    channels.forEach { (channel, agents) ->
        Row(Modifier.padding(start = 20.dp, top = 2.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Outlined.Tag, null, Modifier.size(14.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.width(4.dp))
            Text(channel, style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        agents.forEach { AgentListItem(it) }
    }
}

@Composable
private fun AgentListItem(agent: AgentRow) {
    val status = LocalStatusColors.current
    ListItem(
        modifier = Modifier.padding(start = 8.dp),
        colors = ListItemDefaults.colors(containerColor = Color.Transparent),
        leadingContent = {
            when (agent.kind) {
                Kind.Working -> CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                Kind.Attention -> Icon(Icons.Outlined.PanTool, null, tint = status.attention)
                Kind.Done -> Icon(Icons.Outlined.CheckCircle, null, tint = status.success)
                Kind.Failed -> Icon(Icons.Outlined.ErrorOutline, null, tint = MaterialTheme.colorScheme.error)
            }
        },
        headlineContent = { Text(agent.title, maxLines = 1, overflow = TextOverflow.Ellipsis) },
        supportingContent = {
            Row(verticalAlignment = Alignment.CenterVertically) {
                if (agent.terminal) {
                    Icon(Icons.Outlined.Terminal, null, Modifier.size(14.dp))
                    Spacer(Modifier.width(4.dp))
                }
                Text(
                    agent.state, maxLines = 1, overflow = TextOverflow.Ellipsis,
                    color = if (agent.kind == Kind.Attention) status.attention else MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        },
        trailingContent = { Text(agent.age, style = MaterialTheme.typography.labelMedium) },
    )
}

// ---------------------------------------------------------------- new agent

@Composable
private fun NewAgentScreen() {
    Box(Modifier.fillMaxSize()) {
        InboxScreen(offline = false)
        Box(Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.32f)))
        Surface(
            Modifier.align(Alignment.BottomCenter).fillMaxWidth(),
            shape = RoundedCornerShape(topStart = 28.dp, topEnd = 28.dp),
            color = MaterialTheme.colorScheme.surfaceContainerLow,
        ) {
            Column(Modifier.navigationBarsPadding().imePadding().padding(horizontal = 20.dp, vertical = 12.dp)) {
                Box(
                    Modifier.align(Alignment.CenterHorizontally).size(32.dp, 4.dp).clip(CircleShape)
                        .background(MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.4f)),
                )
                Text("New agent", Modifier.padding(top = 16.dp), style = MaterialTheme.typography.titleLarge)
                OutlinedTextField(
                    value = "The tax export reads per-line amounts. Make it agree with the new invoice total and add a test.",
                    onValueChange = {},
                    modifier = Modifier.fillMaxWidth().padding(top = 12.dp),
                    minLines = 3,
                    label = { Text("What should it do?") },
                )
                Row(Modifier.padding(top = 4.dp)) {
                    IconButton(onClick = {}) { Icon(Icons.Outlined.AttachFile, "Attach") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Mic, "Dictate") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Code, "Commands and skills") }
                }
                SettingRow(Icons.Outlined.FolderOpen, "Project", "billing-service")
                SettingRow(Icons.Outlined.Tag, "Channel", "Invoice rounding")
                SettingRow(Icons.AutoMirrored.Outlined.CallSplit, "Where", "New worktree from main")
                SettingRow(Icons.Outlined.Psychology, "Agent", "Claude Code · Sonnet 4.5 · high effort")
                SettingRow(Icons.Outlined.AccountCircle, "Account", "Work · 38% of 5-hour limit used")
                SettingRow(Icons.Outlined.PanTool, "Permissions", "Ask before edits and commands")
                Row(
                    Modifier.fillMaxWidth().padding(top = 16.dp, bottom = 8.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
                ) {
                    TextButton(onClick = {}) { Text("Cancel") }
                    Button(onClick = {}) { Text("Start agent") }
                }
            }
        }
    }
}

@Composable
private fun SettingRow(icon: ImageVector, label: String, value: String) {
    Row(Modifier.fillMaxWidth().padding(vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(icon, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(16.dp))
        Column(Modifier.weight(1f)) {
            Text(label, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            Text(value, style = MaterialTheme.typography.bodyLarge)
        }
        Icon(Icons.Outlined.KeyboardArrowDown, null)
    }
}

// ---------------------------------------------------------------- conversation

@Composable
private fun ConversationBar(title: String, state: String, stateColor: Color, working: Boolean = false) {
    TopAppBar(
        navigationIcon = { IconButton(onClick = {}) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } },
        title = {
            Column {
                Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.titleMedium)
                Row(verticalAlignment = Alignment.CenterVertically) {
                    if (working) CircularProgressIndicator(Modifier.size(10.dp), strokeWidth = 1.5.dp) else StatusDot(stateColor)
                    Spacer(Modifier.width(6.dp))
                    Text(state, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        },
        actions = { IconButton(onClick = {}) { Icon(Icons.Outlined.MoreVert, "Model, permissions, compact, branch") } },
    )
}

@Composable
private fun ConversationTabs(selected: Int, changes: Int, terminal: Boolean = false) {
    PrimaryTabRow(selectedTabIndex = selected) {
        Tab(selected == 0, {}, text = { Text("Chat") })
        Tab(selected == 1, {}, text = { Text("Changes · $changes") })
        if (terminal) Tab(selected == 2, {}, text = { Text("Terminal") })
    }
}

@Composable
private fun PlanStrip() {
    Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
        Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 10.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Outlined.ChecklistRtl, null, Modifier.size(18.dp), tint = MaterialTheme.colorScheme.primary)
            Spacer(Modifier.width(10.dp))
            Column(Modifier.weight(1f)) {
                Text("Rounding once at the total", style = MaterialTheme.typography.titleSmall)
                LinearProgressIndicator(progress = { 1f / 3f }, Modifier.fillMaxWidth().padding(top = 6.dp))
            }
            Spacer(Modifier.width(10.dp))
            Text("1 of 3", style = MaterialTheme.typography.labelMedium)
            Icon(Icons.Outlined.ExpandMore, null)
        }
    }
}

@Composable
private fun UserBubble(text: String) {
    Box(Modifier.fillMaxWidth().padding(vertical = 6.dp), contentAlignment = Alignment.CenterEnd) {
        Surface(color = MaterialTheme.colorScheme.secondaryContainer, shape = RoundedCornerShape(18.dp, 18.dp, 4.dp, 18.dp)) {
            Text(text, Modifier.padding(horizontal = 14.dp, vertical = 10.dp).width(260.dp))
        }
    }
}

@Composable
private fun Prose(text: String) {
    Text(text, Modifier.padding(vertical = 6.dp), style = MaterialTheme.typography.bodyLarge)
}

@Composable
private fun ActivityGroup(summary: String, failed: Boolean = false) {
    Surface(
        Modifier.fillMaxWidth().padding(vertical = 4.dp),
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainerLow,
    ) {
        Row(Modifier.padding(horizontal = 12.dp, vertical = 10.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Outlined.Terminal, null, Modifier.size(18.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.width(10.dp))
            Text(summary, Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
            if (failed) {
                Text("1 failed", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.error)
                Spacer(Modifier.width(6.dp))
            }
            Icon(Icons.Outlined.ExpandMore, null, Modifier.size(20.dp))
        }
    }
}

@Composable
private fun Bullet(prefix: String, content: @Composable () -> Unit) {
    Row(Modifier.padding(vertical = 3.dp)) {
        Text(prefix, Modifier.width(22.dp), style = MaterialTheme.typography.bodyLarge)
        Box(Modifier.weight(1f)) { content() }
    }
}

@Composable
private fun WorkingTranscript() {
    Column(Modifier.padding(horizontal = 16.dp)) {
        UserBubble("Fix the invoice rounding drift on large invoices")
        Prose("Invoices drift by a cent when a line has more than two decimal places. I'll find where the rounding happens.")
        ActivityGroup("Ran the rounding tests, edited invoice.rs", failed = true)
        Prose("The drift came from rounding each line to cents before summing. With many lines of three-decimal amounts, the per-line rounding errors add up, and a 100-line invoice can be off by a cent or two.")
        Text("What I changed", Modifier.padding(top = 8.dp, bottom = 4.dp), style = MaterialTheme.typography.titleMedium)
        Bullet("•") {
            Text(
                buildAnnotatedString {
                    withStyle(SpanStyle(fontFamily = Mono, background = MaterialTheme.colorScheme.surfaceContainerHighest)) { append("src/invoice.rs") }
                    append(": the total now sums the exact amounts and rounds ")
                    withStyle(SpanStyle(fontWeight = FontWeight.Bold)) { append("once") }
                    append(", at the end, with banker's rounding as the tax export expects.")
                },
                style = MaterialTheme.typography.bodyLarge,
            )
        }
        Bullet("•") {
            Text(
                buildAnnotatedString {
                    withStyle(SpanStyle(fontFamily = Mono, background = MaterialTheme.colorScheme.surfaceContainerHighest)) { append("tests/rounding.rs") }
                    append(": many_lines builds 100 lines of 0.333 and checks the total is 33.30.")
                },
                style = MaterialTheme.typography.bodyLarge,
            )
        }
    }
}

@Composable
private fun WorkingScreen() {
    Scaffold(
        topBar = {
            Column {
                ConversationBar("Fix the invoice rounding drift", "Working 1m 12s · billing-service · Sonnet", Color.Unspecified, working = true)
                ConversationTabs(0, 1)
                PlanStrip()
            }
        },
        bottomBar = { SteeringComposer() },
    ) { padding ->
        Column(Modifier.padding(padding).verticalScroll(rememberScrollState())) { WorkingTranscript() }
    }
}

@Composable
private fun SteeringComposer() {
    Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
        Column(Modifier.navigationBarsPadding().imePadding().padding(horizontal = 12.dp, vertical = 8.dp)) {
            // Messages waiting for the turn to end, editable until they go.
            Surface(shape = RoundedCornerShape(12.dp), color = MaterialTheme.colorScheme.surfaceContainerHighest) {
                Row(Modifier.fillMaxWidth().padding(start = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.AutoMirrored.Outlined.Undo, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                    Spacer(Modifier.width(8.dp))
                    Column(Modifier.weight(1f)) {
                        Text("Queued for after this turn", style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        Text("Also check the credit notes path", maxLines = 1, overflow = TextOverflow.Ellipsis)
                    }
                    TextButton(onClick = {}) { Text("Send now") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Close, "Remove") }
                }
            }
            Row(Modifier.padding(top = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                IconButton(onClick = {}) { Icon(Icons.Outlined.Add, "Attach, commands, model") }
                OutlinedTextField(
                    value = "Use Decimal::round_dp_with_strategy so it's explicit",
                    onValueChange = {},
                    modifier = Modifier.weight(1f),
                    shape = RoundedCornerShape(24.dp),
                    maxLines = 3,
                )
                Spacer(Modifier.width(8.dp))
                FilledIconButton(onClick = {}, Modifier.size(48.dp)) { Icon(Icons.AutoMirrored.Outlined.Send, "Steer now") }
            }
            Row(Modifier.padding(start = 52.dp, top = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(
                    "Steers this turn",
                    style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                TextButton(onClick = {}, contentPadding = PaddingValues(horizontal = 6.dp)) { Text("Queue instead") }
                Spacer(Modifier.weight(1f))
                OutlinedButton(onClick = {}, contentPadding = PaddingValues(horizontal = 12.dp)) {
                    Icon(Icons.Outlined.Stop, null, Modifier.size(16.dp))
                    Spacer(Modifier.width(4.dp))
                    Text("Stop")
                }
            }
        }
    }
}

// ---------------------------------------------------------------- approval

@Composable
private fun ApprovalScreen() {
    val attention = LocalStatusColors.current.attention
    Scaffold(
        topBar = {
            Column {
                ConversationBar("Fix the rail badge counting waiting agents twice", "Needs you · cagents · Sonnet", attention)
                ConversationTabs(0, 2)
            }
        },
        bottomBar = { DecisionSheet() },
    ) { padding ->
        Column(Modifier.padding(padding).padding(horizontal = 16.dp).verticalScroll(rememberScrollState())) {
            UserBubble("Fix the rail badge counting waiting agents twice")
            ActivityGroup("Read 3 files, edited rail.rs and badge.rs")
            Prose("The rail badges are drawn twice when a channel has both unread and waiting agents. I've fixed the count; now I need to clear the stale build output before the snapshot tests will pass.")
        }
    }
}

@Composable
private fun DecisionSheet() {
    val attention = LocalStatusColors.current.attention
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        shape = RoundedCornerShape(topStart = 24.dp, topEnd = 24.dp),
        shadowElevation = 6.dp,
    ) {
        Column(Modifier.navigationBarsPadding().padding(16.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Outlined.PanTool, null, Modifier.size(18.dp), tint = attention)
                Spacer(Modifier.width(8.dp))
                Text("Run this command?", style = MaterialTheme.typography.titleMedium)
            }
            Text(
                "Clear stale snapshots and rerun the rail tests",
                Modifier.padding(top = 4.dp, bottom = 8.dp),
                style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            CodeBlock("rm -rf target/snapshots &&\ncargo test -p cagents-ui-kit rail::")
            Text(
                "Deletes target/snapshots in the rail-badges worktree.",
                Modifier.padding(top = 6.dp), style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.error,
            )
            Button(onClick = {}, Modifier.fillMaxWidth().padding(top = 12.dp)) { Text("Allow once") }
            Row(Modifier.fillMaxWidth().padding(top = 4.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedButton(onClick = {}, Modifier.weight(1f)) { Text("Always allow cargo test", maxLines = 1, overflow = TextOverflow.Ellipsis) }
                OutlinedButton(onClick = {}, Modifier.weight(1f)) { Text("Deny with a note") }
            }
            TextButton(onClick = {}, Modifier.align(Alignment.CenterHorizontally)) { Text("Reply without deciding") }
        }
    }
}

// ---------------------------------------------------------------- question

@Composable
private fun QuestionScreen() {
    val attention = LocalStatusColors.current.attention
    Scaffold(
        topBar = {
            Column {
                ConversationBar("Find why the app crashes when resuming", "Needs you · ferry · Sonnet", attention)
                ConversationTabs(0, 0)
            }
        },
        bottomBar = {
            Surface(
                color = MaterialTheme.colorScheme.surfaceContainerHigh,
                shape = RoundedCornerShape(topStart = 24.dp, topEnd = 24.dp),
            ) {
                Column(Modifier.navigationBarsPadding().imePadding().padding(16.dp)) {
                    Text("Report", style = MaterialTheme.typography.labelLarge, color = attention)
                    Text(
                        "Which crash report should I start with?",
                        Modifier.padding(top = 2.dp, bottom = 8.dp), style = MaterialTheme.typography.titleMedium,
                    )
                    OptionRow("Newest", "From this morning's TestFlight build", selected = false)
                    OptionRow("Most frequent", "Seen 40 times this week", selected = true)
                    OptionRow("Oldest open", "Reported by a customer in October", selected = false)
                    OutlinedTextField(
                        value = "", onValueChange = {}, modifier = Modifier.fillMaxWidth().padding(top = 4.dp),
                        placeholder = { Text("Or type your own answer") }, shape = RoundedCornerShape(12.dp),
                    )
                    Row(Modifier.fillMaxWidth().padding(top = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                        TextButton(onClick = {}) { Text("Skip") }
                        Spacer(Modifier.weight(1f))
                        Button(onClick = {}) { Text("Answer: Most frequent") }
                    }
                }
            }
        },
    ) { padding ->
        Column(Modifier.padding(padding).padding(horizontal = 16.dp).verticalScroll(rememberScrollState())) {
            UserBubble("Find why the app crashes when resuming from the background")
            ActivityGroup("Searched crash reports, read 3 stack traces")
            Prose("I found three crash reports for resume on iOS 18. They have different stacks, so I'd like to start with the one that matters most to you.")
        }
    }
}

// ---------------------------------------------------------------- changes

@Composable
private fun ChangesScreen() {
    Scaffold(
        topBar = {
            Column {
                ConversationBar("Fix the Markdown export dropping its last row", "Finished · journal · markdown-export worktree", LocalStatusColors.current.success)
                ConversationTabs(1, 2)
            }
        },
        bottomBar = {
            Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
                Column(Modifier.navigationBarsPadding().padding(12.dp)) {
                    OutlinedTextField(
                        value = "Fix the export dropping its last page", onValueChange = {},
                        modifier = Modifier.fillMaxWidth(), label = { Text("Commit message") }, singleLine = true,
                    )
                    Row(Modifier.fillMaxWidth().padding(top = 8.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Button(onClick = {}, Modifier.weight(1f)) { Text("Commit 2 files") }
                        OutlinedButton(onClick = {}, Modifier.weight(1f)) { Text("Commit & open PR") }
                    }
                }
            }
        },
    ) { padding ->
        Column(Modifier.padding(padding).verticalScroll(rememberScrollState())) {
            Row(Modifier.padding(16.dp, 12.dp), verticalAlignment = Alignment.CenterVertically) {
                Text("markdown-export → main", style = MaterialTheme.typography.labelLarge)
                Spacer(Modifier.weight(1f))
                Text("2 files  +14 −1", style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            FileHeader("src/export.rs", "+1 −1", expanded = true)
            DiffBlock(
                listOf(
                    " 41" to "    let pages = rows.len().div_ceil(PAGE);",
                    "-42" to "    for page in 0..pages - 1 {",
                    "+42" to "    for page in 0..pages {",
                    " 43" to "        write_page(&mut out, &rows, page)?;",
                    " 44" to "    }",
                ),
            )
            FileHeader("tests/export.rs", "+13", expanded = false)
            HorizontalDivider(Modifier.padding(vertical = 8.dp))
            ListItem(
                headlineContent = { Text("Pull request") },
                supportingContent = { Text("None yet for markdown-export") },
                leadingContent = { Icon(Icons.AutoMirrored.Outlined.CallSplit, null) },
            )
        }
    }
}

@Composable
private fun FileHeader(path: String, stat: String, expanded: Boolean) {
    Row(
        Modifier.fillMaxWidth().background(MaterialTheme.colorScheme.surfaceContainer).padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(Icons.Outlined.Description, null, Modifier.size(18.dp))
        Spacer(Modifier.width(8.dp))
        Text(path, Modifier.weight(1f), fontFamily = Mono, fontSize = 14.sp)
        Text(stat, style = MaterialTheme.typography.labelMedium)
        Icon(if (expanded) Icons.Outlined.KeyboardArrowUp else Icons.Outlined.KeyboardArrowDown, null)
    }
}

@Composable
private fun DiffBlock(lines: List<Pair<String, String>>) {
    val added = Color(0x3329A745)
    val removed = Color(0x33D73A49)
    Column(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState())) {
        lines.forEach { (gutter, code) ->
            val bg = when (gutter.first()) { '+' -> added; '-' -> removed; else -> Color.Transparent }
            Row(Modifier.background(bg).padding(horizontal = 8.dp, vertical = 2.dp)) {
                Text(gutter, Modifier.width(36.dp), fontFamily = Mono, fontSize = 12.sp, color = MaterialTheme.colorScheme.onSurfaceVariant)
                Text(code, fontFamily = Mono, fontSize = 13.sp, softWrap = false)
            }
        }
    }
}

// ---------------------------------------------------------------- terminal

@Composable
private fun TerminalScreen() {
    val attention = LocalStatusColors.current.attention
    Scaffold(
        topBar = {
            Column {
                ConversationBar("Clean up the offline-mode branch", "Needs you · journal · terminal agent", attention)
                ConversationTabs(2, 2, terminal = true)
            }
        },
        bottomBar = {
            Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
                Column(Modifier.navigationBarsPadding().imePadding().padding(8.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("Answer the prompt:", Modifier.padding(horizontal = 8.dp), style = MaterialTheme.typography.labelMedium)
                        Button(onClick = {}, contentPadding = PaddingValues(horizontal = 12.dp)) { Text("1 Yes") }
                        Spacer(Modifier.width(6.dp))
                        OutlinedButton(onClick = {}, contentPadding = PaddingValues(horizontal = 12.dp)) { Text("2 Always") }
                        Spacer(Modifier.width(6.dp))
                        OutlinedButton(onClick = {}, contentPadding = PaddingValues(horizontal = 12.dp)) { Text("3 No") }
                    }
                    Row(
                        Modifier.horizontalScroll(rememberScrollState()).padding(top = 8.dp),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        listOf("Esc", "Tab", "Ctrl", "↑", "↓", "←", "→", "⏎", "Paste").forEach { key ->
                            Surface(shape = RoundedCornerShape(8.dp), color = MaterialTheme.colorScheme.surfaceContainerHighest) {
                                Text(key, Modifier.padding(horizontal = 14.dp, vertical = 8.dp), fontFamily = Mono)
                            }
                        }
                    }
                    Row(Modifier.padding(top = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                        OutlinedTextField(
                            value = "", onValueChange = {}, modifier = Modifier.weight(1f),
                            placeholder = { Text("Type to the terminal") }, shape = RoundedCornerShape(24.dp), singleLine = true,
                        )
                        Spacer(Modifier.width(8.dp))
                        FilledIconButton(onClick = {}, Modifier.size(48.dp)) { Icon(Icons.AutoMirrored.Outlined.Send, "Send") }
                    }
                }
            }
        },
    ) { padding ->
        Box(Modifier.padding(padding).fillMaxSize().background(Color(0xFF1B1B1F))) {
            Text(
                """
                > Clean up the offline-mode branch

                ● Bash(git status --short)
                  ⎿  M src/sync.rs
                     ?? NOTES.md

                ● Two files changed. I'll commit the sync fix
                  and drop the scratch notes.

                ╭───────────────────────────────────────╮
                │ Bash command                          │
                │                                       │
                │   git clean -fd && git commit -am     │
                │   'Resolve sync conflicts offline'    │
                │   Remove untracked files and commit   │
                │                                       │
                │ Do you want to proceed?               │
                │ ❯ 1. Yes                              │
                │   2. Yes, and don't ask again for     │
                │      git commands in this project     │
                │   3. No, and tell Claude what to do   │
                ╰───────────────────────────────────────╯
                """.trimIndent(),
                Modifier.padding(12.dp).horizontalScroll(rememberScrollState()),
                color = Color(0xFFE4E1E6), fontFamily = Mono, fontSize = 11.sp, lineHeight = 15.sp, softWrap = false,
            )
        }
    }
}

// ---------------------------------------------------------------- usage

@Composable
private fun UsageScreen() {
    Scaffold(
        topBar = {
            TopAppBar(
                navigationIcon = { IconButton(onClick = {}) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } },
                title = { Text("Usage and accounts") },
            )
        },
    ) { padding ->
        Column(Modifier.padding(padding).padding(horizontal = 16.dp).verticalScroll(rememberScrollState())) {
            AccountCard("Claude · Work", "Default for new Claude agents", listOf("5-hour limit" to 0.38f, "Weekly limit" to 0.71f, "Weekly Opus" to 0.92f), "Resets in 2 h 14 min", default = true)
            AccountCard("Claude · Personal", "3 agents ran on it today", listOf("5-hour limit" to 0.05f, "Weekly limit" to 0.22f), "Resets Monday", default = false)
            AccountCard("Codex · Work", "Signed in on fw16", listOf("5-hour limit" to 0.64f, "Weekly limit" to 0.40f), "Resets in 41 min", default = false)
            Text(
                "Agents at their limit can move to another account from their menu.",
                Modifier.padding(vertical = 12.dp), style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun AccountCard(name: String, note: String, limits: List<Pair<String, Float>>, reset: String, default: Boolean) {
    OutlinedCard(Modifier.fillMaxWidth().padding(vertical = 6.dp)) {
        Column(Modifier.padding(16.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Outlined.AccountCircle, null)
                Spacer(Modifier.width(10.dp))
                Column(Modifier.weight(1f)) {
                    Text(name, style = MaterialTheme.typography.titleMedium)
                    Text(note, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                if (default) AssistChip(onClick = {}, label = { Text("Default") }) else TextButton(onClick = {}) { Text("Make default") }
            }
            limits.forEach { (label, used) ->
                Row(Modifier.fillMaxWidth().padding(top = 10.dp)) {
                    Text(label, Modifier.weight(1f), style = MaterialTheme.typography.labelLarge)
                    Text("${(used * 100).toInt()}%", style = MaterialTheme.typography.labelLarge)
                }
                LinearProgressIndicator(
                    progress = { used }, Modifier.fillMaxWidth().padding(top = 4.dp),
                    color = if (used > 0.9f) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.primary,
                )
            }
            Text(reset, Modifier.padding(top = 8.dp), style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

// ---------------------------------------------------------------- history and commands

@Composable
private fun HistoryScreen() {
    Scaffold(
        topBar = {
            Column(Modifier.statusBarsPadding().padding(horizontal = 16.dp, vertical = 8.dp)) {
                OutlinedTextField(
                    value = "rounding", onValueChange = {}, modifier = Modifier.fillMaxWidth(),
                    leadingIcon = { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") },
                    trailingIcon = { Icon(Icons.Outlined.Close, "Clear") },
                    shape = RoundedCornerShape(28.dp), singleLine = true,
                )
                Row(Modifier.padding(top = 8.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    FilterChip(true, {}, { Text("All projects") })
                    FilterChip(false, {}, { Text("Running") })
                    FilterChip(true, {}, { Text("Saved") })
                }
            }
        },
    ) { padding ->
        Column(Modifier.padding(padding)) {
            SectionHeader("Running")
            HistoryItem("Fix the invoice rounding drift on large invoices", "billing-service · Invoice rounding · now", "…rounds once, at the total…", running = true)
            SectionHeader("Saved conversations")
            HistoryItem("Port invoice rounding to the tax export", "billing-service · 3 days ago · Claude", "…per-line rounding in the tax export…", running = false)
            HistoryItem("Why do refunds round differently?", "billing-service · last week · Codex", "…refunds use half-up rounding…", running = false)
            HistoryItem("Currency rounding table", "ledger · Oct 28 · Claude", "…a rounding table per currency…", running = false)
        }
    }
}

@Composable
private fun SectionHeader(text: String) {
    Text(text, Modifier.padding(16.dp, 12.dp, 16.dp, 4.dp), style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
}

@Composable
private fun HistoryItem(title: String, where: String, match: String, running: Boolean) {
    ListItem(
        leadingContent = {
            if (running) CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp) else Icon(Icons.Outlined.History, null)
        },
        headlineContent = { Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis) },
        supportingContent = {
            Column {
                Text(where, style = MaterialTheme.typography.labelMedium)
                Text(match, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        },
        trailingContent = { if (!running) TextButton(onClick = {}) { Text("Resume") } },
    )
}

@Composable
private fun CommandsScreen() {
    Scaffold(
        topBar = {
            Column {
                ConversationBar("Fix the invoice rounding drift", "Idle · billing-service · Sonnet", MaterialTheme.colorScheme.outline)
                ConversationTabs(0, 1)
            }
        },
        bottomBar = {
            Surface(color = MaterialTheme.colorScheme.surfaceContainer) {
                Column(Modifier.navigationBarsPadding().imePadding()) {
                    Surface(
                        Modifier.fillMaxWidth().padding(8.dp),
                        shape = RoundedCornerShape(16.dp),
                        color = MaterialTheme.colorScheme.surfaceContainerHighest,
                    ) {
                        Column(Modifier.padding(vertical = 4.dp)) {
                            CommandItem("/review", "Review the changes on this branch", "command")
                            CommandItem("/compact", "Summarize the conversation to free context", "built in")
                            CommandItem("/release-notes", "Draft release notes from merged PRs", "skill")
                            CommandItem("/model", "Switch to another model", "built in")
                        }
                    }
                    Row(Modifier.padding(horizontal = 12.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                        IconButton(onClick = {}) { Icon(Icons.Outlined.Add, "Attach, commands, model") }
                        OutlinedTextField(value = "/re", onValueChange = {}, modifier = Modifier.weight(1f), shape = RoundedCornerShape(24.dp), singleLine = true)
                        Spacer(Modifier.width(8.dp))
                        IconButton(onClick = {}) { Icon(Icons.Outlined.Mic, "Dictate") }
                    }
                }
            }
        },
    ) { padding ->
        Column(Modifier.padding(padding).verticalScroll(rememberScrollState())) { WorkingTranscript() }
    }
}

@Composable
private fun CommandItem(name: String, detail: String, kind: String) {
    ListItem(
        colors = ListItemDefaults.colors(containerColor = Color.Transparent),
        headlineContent = { Text(name, fontFamily = Mono) },
        supportingContent = { Text(detail) },
        trailingContent = { Text(kind, style = MaterialTheme.typography.labelSmall) },
    )
}

// ---------------------------------------------------------------- work

@Composable
private fun WorkScreen() {
    Scaffold(
        topBar = { TopLevelBar() },
        bottomBar = { BottomNav(2) },
    ) { padding ->
        Column(Modifier.padding(padding).verticalScroll(rememberScrollState())) {
            Row(Modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 16.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                FilterChip(true, {}, { Text("All projects") })
                FilterChip(false, {}, { Text("Mine") })
            }
            SectionHeader("Ready to review")
            WorkItem("Round invoice totals once", "billing-service · PR #412 · checks passing", Icons.Outlined.CheckCircle, LocalStatusColors.current.success)
            WorkItem("Fix the export's last page", "journal · 2 files changed · not pushed", Icons.Outlined.EditNote, MaterialTheme.colorScheme.primary)
            SectionHeader("In progress")
            WorkItem("Rail badges count waiting agents once", "cagents · agent waiting for you", Icons.Outlined.PanTool, LocalStatusColors.current.attention)
            WorkItem("Renew staging TLS", "edge-proxy · terminal agent working", Icons.Outlined.Terminal, MaterialTheme.colorScheme.onSurfaceVariant)
            SectionHeader("Blocked")
            WorkItem("Tokenizer evaluation", "glacier-ml · failed: out of memory", Icons.Outlined.ErrorOutline, MaterialTheme.colorScheme.error)
        }
    }
}

@Composable
private fun WorkItem(title: String, detail: String, icon: ImageVector, tint: Color) {
    ListItem(
        leadingContent = { Icon(icon, null, tint = tint) },
        headlineContent = { Text(title) },
        supportingContent = { Text(detail) },
        trailingContent = { Icon(Icons.Outlined.MoreVert, null) },
    )
}

// ---------------------------------------------------------------- tablet

@Composable
private fun TabletScreen() {
    Row(Modifier.fillMaxSize().background(MaterialTheme.colorScheme.surface)) {
        NavigationRail(
            Modifier.fillMaxHeight(),
            header = {
                Icon(Icons.Outlined.Computer, null, Modifier.padding(top = 8.dp))
                Spacer(Modifier.height(8.dp))
                ExtendedFloatingActionButton(onClick = {}, icon = { Icon(Icons.Outlined.Add, null) }, text = { Text("New") })
            },
        ) {
            Spacer(Modifier.height(12.dp))
            NavigationRailItem(true, {}, icon = { BadgedBox(badge = { Badge { Text("3") } }) { Icon(Icons.Outlined.Inbox, null) } }, label = { Text("Inbox") })
            NavigationRailItem(false, {}, icon = { Icon(Icons.Outlined.SmartToy, null) }, label = { Text("Agents") })
            NavigationRailItem(false, {}, icon = { Icon(Icons.Outlined.ViewKanban, null) }, label = { Text("Work") })
            NavigationRailItem(false, {}, icon = { Icon(Icons.Outlined.Speed, null) }, label = { Text("Usage") })
        }
        Column(Modifier.width(380.dp).fillMaxHeight().statusBarsPadding().verticalScroll(rememberScrollState()).padding(horizontal = 12.dp)) {
            ComputerTitle("3 need you · 3 working")
            Spacer(Modifier.height(12.dp))
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                InboxApproval(stale = false)
                InboxQuestion()
                InboxFailed()
            }
        }
        VerticalDivider()
        Scaffold(
            Modifier.weight(1f),
            topBar = {
                Column {
                    ConversationBar("Fix the rail badge counting waiting agents twice", "Needs you · cagents · Sonnet", LocalStatusColors.current.attention)
                    ConversationTabs(0, 2)
                }
            },
            bottomBar = { DecisionSheet() },
        ) { padding ->
            Column(Modifier.padding(padding).padding(horizontal = 24.dp).verticalScroll(rememberScrollState())) {
                UserBubble("Fix the rail badge counting waiting agents twice")
                ActivityGroup("Read 3 files, edited rail.rs and badge.rs")
                Prose("The rail badges are drawn twice when a channel has both unread and waiting agents. I've fixed the count; now I need to clear the stale build output before the snapshot tests will pass.")
            }
        }
    }
}

