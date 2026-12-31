package dev.cagents.mobile.android.ui

import android.Manifest
import android.content.ClipData
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.provider.Settings as AndroidSettings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.wrapContentWidth
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowRight
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Computer
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.Key
import androidx.compose.material.icons.outlined.QrCodeScanner
import androidx.compose.material.icons.outlined.Share
import androidx.compose.material.icons.outlined.VerifiedUser
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.layout
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.offset
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.android.BuildConfig
import dev.cagents.mobile.android.data.ConnectionSettings
import dev.cagents.mobile.android.lock.AppLock
import dev.cagents.mobile.android.lock.PromptOutcome
import dev.cagents.mobile.android.lock.hasScreenLock
import dev.cagents.mobile.android.lock.openScreenLockSettings
import dev.cagents.mobile.android.lock.rememberUnlockPrompt
import dev.cagents.mobile.android.lock.unlockRequest
import dev.cagents.mobile.android.push.PushRegistrar
import dev.cagents.mobile.android.push.PushStatus
import dev.cagents.mobile.android.ssh.PhoneKeyUnusable
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.pairAgainToStartWork
import dev.cagents.mobile.protocol.Feature
import kotlinx.coroutines.launch

/**
 * The phone's own settings and its computers, each of which opens what the
 * phone keeps for it. Until one is set up, it leads with pairing.
 */
@Composable
fun SettingsScreen(
    app: AppViewModel,
    lock: AppLock,
    snackbar: SnackbarHostState,
    onPair: () -> Unit,
    onSetUpByHand: () -> Unit,
    onComputer: (String) -> Unit,
    onLicenses: () -> Unit,
) {
    val standings by app.standings.collectAsStateWithLifecycle()
    val firstRun = standings.isEmpty()
    SettingsPage(if (firstRun) "Connect to your computer" else "Settings", snackbar, onBack = null) {
        if (firstRun) {
            Text(
                "Follow and steer your computer's agents from here. The phone connects over SSH and runs cagents there; nothing goes through a server.",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        // Nothing connects without the key, so its problem comes first.
        PhoneKeyProblem(app)
        if (firstRun) {
            Button(onClick = onPair, modifier = Modifier.fillMaxWidth().height(56.dp)) {
                Icon(Icons.Outlined.QrCodeScanner, null, Modifier.size(20.dp))
                Spacer(Modifier.width(8.dp))
                Text("Scan pairing code")
            }
            Text(
                "On your computer, click the phone icon in the status bar, then Pair a phone.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            TextButton(onClick = onSetUpByHand) { Text("Set up by hand instead") }
        } else {
            SectionTitle(if (standings.size == 1) "Computer" else "Computers")
            Column {
                standings.forEach { one ->
                    ListItem(
                        headlineContent = { Text(one.name) },
                        supportingContent = { Text(standingText(one)) },
                        leadingContent = { Icon(Icons.Outlined.Computer, null) },
                        trailingContent = { Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, null) },
                        modifier = Modifier.edgeToEdge().clickable(role = Role.Button) { onComputer(one.id) },
                    )
                }
                PairAnother(onPair)
            }
            HorizontalDivider(Modifier.padding(vertical = 8.dp))
            AppLockSection(lock, snackbar)
        }
        HorizontalDivider(Modifier.padding(vertical = 8.dp))
        ListItem(
            headlineContent = { Text(LICENSES_TITLE) },
            leadingContent = { Icon(Icons.Outlined.Description, null) },
            trailingContent = { Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, null) },
            modifier = Modifier.edgeToEdge().clickable(role = Role.Button, onClick = onLicenses),
        )
        Text(
            "cagents for Android ${BuildConfig.VERSION_NAME}",
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** What the phone keeps for one computer: its name here, its notifications, its connection, and the way to remove it. */
@Composable
fun ComputerScreen(
    app: AppViewModel,
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    onBack: () -> Unit,
    /** Shows what the computer's accounts have left. */
    onUsage: () -> Unit,
    onConnection: () -> Unit,
    onPairAgain: () -> Unit,
) {
    val name by vm.name.collectAsStateWithLifecycle()
    val saved by vm.settings.collectAsStateWithLifecycle()
    val standing by vm.standing.collectAsStateWithLifecycle()
    val remote by vm.remote.collectAsStateWithLifecycle()
    var renaming by rememberSaveable { mutableStateOf(false) }
    var removing by rememberSaveable { mutableStateOf(false) }
    SettingsPage(name, snackbar, onBack) {
        PhoneKeyProblem(app)
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(standingText(standing), style = MaterialTheme.typography.bodyLarge)
            val problem = when (val connection = standing.link.connection) {
                is ConnectionState.NeedsAction -> connection.failure.message
                is ConnectionState.Retrying -> connection.message
                is ConnectionState.Connecting -> connection.lastFailure
                else -> null
            }
            problem?.let { Text(it, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant) }
            remote.welcome?.serverVersion?.let {
                Text("cagents $it on the computer", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        // Paired before the person was asked about starting work: where they'd look to find out why they can't.
        if (remote.withholds(Feature.StartWork)) Text(pairAgainToStartWork(name), style = MaterialTheme.typography.bodyMedium)
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (standing.away) OutlinedButton(onClick = vm::retryNow, modifier = Modifier.heightIn(min = 48.dp)) { Text("Try again") }
            OutlinedButton(onClick = { renaming = true }, modifier = Modifier.heightIn(min = 48.dp)) { Text("Rename") }
            OutlinedButton(onClick = onUsage, modifier = Modifier.heightIn(min = 48.dp)) { Text("See usage") }
        }

        val offered by vm.push.offered.collectAsStateWithLifecycle()
        if (offered) {
            HorizontalDivider(Modifier.padding(vertical = 8.dp))
            NotificationsSection(vm.push)
        }

        HorizontalDivider(Modifier.padding(vertical = 8.dp))
        Column {
            SectionTitle("Connection")
            ListItem(
                headlineContent = { Text(if (saved.paired) "Pair again" else "Pair by scanning a code") },
                supportingContent = if (saved.paired) {
                    { Text("Scan a new code from $name") }
                } else {
                    null
                },
                leadingContent = { Icon(Icons.Outlined.QrCodeScanner, null) },
                modifier = Modifier.edgeToEdge().clickable(role = Role.Button, onClick = onPairAgain),
            )
            ListItem(
                headlineContent = { Text("Address and key") },
                supportingContent = { Text("${saved.user}@${saved.hosts.joinToString(", ")}", maxLines = 1, overflow = TextOverflow.Ellipsis) },
                leadingContent = { Icon(Icons.Outlined.Key, null) },
                trailingContent = { Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, null) },
                modifier = Modifier.edgeToEdge().clickable(role = Role.Button, onClick = onConnection),
            )
        }

        HorizontalDivider(Modifier.padding(vertical = 8.dp))
        TextButton(onClick = { removing = true }, modifier = Modifier.heightIn(min = 48.dp)) {
            Text("Remove from this phone", color = MaterialTheme.colorScheme.error)
        }
    }
    if (renaming) {
        RenameDialog(saved.label, onRename = { app.rename(vm.id, it) }, onDismiss = { renaming = false })
    }
    if (removing) {
        // Counted afresh each time it is asked.
        val unsent by produceState<Int?>(null, vm) { value = app.unsent(vm.id) }
        AlertDialog(
            onDismissRequest = { removing = false },
            title = { Text("Remove $name?") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    UnsentGoes(unsent)
                    Text("This phone forgets $name and stops its notifications. Nothing changes on $name, and its agents go on.")
                    Text("$name still lets this phone in until you remove it there too: click the phone icon in the status bar.")
                }
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        removing = false
                        app.remove(vm.id)
                    },
                    // Not before it says what goes with it.
                    enabled = unsent != null,
                ) { Text("Remove", color = MaterialTheme.colorScheme.error.copy(alpha = if (unsent == null) 0.38f else 1f)) }
            },
            dismissButton = { TextButton(onClick = { removing = false }) { Text("Cancel") } },
        )
    }
}

/** That [unsent] messages, once counted, go with the computer they were written for. */
@Composable
internal fun UnsentGoes(unsent: Int?) {
    if (unsent == null || unsent == 0) return
    Text(
        if (unsent == 1) "1 message you wrote and didn’t send is deleted." else "$unsent messages you wrote and didn’t send are deleted.",
        color = MaterialTheme.colorScheme.error,
    )
}

/** What to call the computer [now], on this phone alone. */
@Composable
private fun RenameDialog(now: String, onRename: (String) -> Unit, onDismiss: () -> Unit) {
    var name by rememberSaveable { mutableStateOf(now) }
    val rename = {
        if (name.isNotBlank()) {
            onRename(name)
            onDismiss()
        }
    }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Name on this phone") },
        text = {
            OutlinedTextField(
                value = name,
                onValueChange = { name = it.filterNot(Char::isISOControl).take(60) },
                singleLine = true,
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done),
                keyboardActions = KeyboardActions(onDone = { rename() }),
            )
        },
        confirmButton = { TextButton(onClick = rename, enabled = name.isNotBlank()) { Text("Rename") } },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
    )
}

/** The host keys [saved] is trusted with, by address. */
@Composable
private fun TrustedKeys(saved: ConnectionSettings, pinned: Map<String, String>) {
    SectionTitle("${saved.label}'s key")
    val keys = pinned.values.distinct()
    if (keys.size == 1) {
        Fingerprint(keys.single())
    } else {
        // Trusted on first use one address at a time, so they may not all be the same computer.
        Text("Its addresses are trusted with different host keys. Each should be the computer's own:", style = MaterialTheme.typography.bodyMedium)
        for ((host, key) in pinned) {
            Text("$host, port ${saved.port}", style = MaterialTheme.typography.labelMedium)
            Fingerprint(key)
        }
    }
}

/** How [vm]'s computer is reached, as typed by hand, or, when null, another one's. */
@Composable
fun ConnectionScreen(app: AppViewModel, vm: MainViewModel?, snackbar: SnackbarHostState, onBack: () -> Unit, /** Saved and connecting. */ onSaved: () -> Unit) {
    val saved = vm?.settings?.collectAsStateWithLifecycle()?.value ?: remember { ConnectionSettings() }
    val phoneKey by app.phoneKey.collectAsStateWithLifecycle()
    val keySection = remember { BringIntoViewRequester() }
    LaunchedEffect(app) { app.newPhoneKeys.collect { keySection.bringIntoView() } }
    val focus = LocalFocusManager.current
    var edited by rememberSaveable(stateSaver = ConnectionForm.Saver) { mutableStateOf(ConnectionForm.of(saved)) }
    // It stays beneath pairing, so what it shows follows what pairing saved.
    val form = edited.following(saved)
    val draft = form.draft
    SettingsPage(if (vm == null) "Set up by hand" else "Connection", snackbar, onBack) {
        PhoneKeyProblem(app)
        OutlinedTextField(
            value = form.host,
            onValueChange = { edited = form.copy(host = it) },
            label = { Text("Address") },
            placeholder = { Text("192.168.1.20 or workstation.local") },
            supportingText = if (draft.hosts.size > 1 || saved.hosts.size > 1) {
                { Text("Tried in order. Separate addresses with commas.") }
            } else {
                null
            },
            singleLine = true,
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, imeAction = ImeAction.Next),
            modifier = Modifier.fillMaxWidth().escapeLeavesField(focus),
        )
        Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            OutlinedTextField(
                value = form.user,
                onValueChange = { edited = form.copy(user = it) },
                label = { Text("User") },
                singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Ascii, imeAction = ImeAction.Next),
                modifier = Modifier.weight(2f).escapeLeavesField(focus),
            )
            OutlinedTextField(
                value = form.port,
                onValueChange = { value -> edited = form.copy(port = value.filter(Char::isDigit).take(5)) },
                label = { Text("Port") },
                singleLine = true,
                isError = form.port.toIntOrNull()?.let { it !in 1..65535 } ?: true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number, imeAction = ImeAction.Done),
                modifier = Modifier.weight(1f).escapeLeavesField(focus),
            )
        }
        if (form.advanced) {
            OutlinedTextField(
                value = form.command,
                onValueChange = { edited = form.copy(command = it) },
                label = { Text("Remote command") },
                supportingText = { Text("Ignored when authorized_keys sets command= for this key, as recommended.") },
                singleLine = true,
                textStyle = MaterialTheme.typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
                modifier = Modifier.fillMaxWidth().escapeLeavesField(focus),
            )
        } else {
            TextButton(onClick = { edited = form.copy(advanced = true) }) { Text("Advanced") }
        }

        val save = {
            app.save(draft, vm?.id)
            onSaved()
        }
        // Another account there is another computer to the phone, and what it keeps for this one goes.
        var replacing by rememberSaveable { mutableStateOf(false) }
        if (replacing && vm != null) {
            val unsent by produceState<Int?>(null, vm) { value = app.unsent(vm.id) }
            AlertDialog(
                onDismissRequest = { replacing = false },
                title = { Text("Start afresh with ${saved.label}?") },
                text = {
                    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        UnsentGoes(unsent)
                        Text("With another user or command, this phone takes it for another computer and forgets what it kept for this one. Turn on its notifications again if you want them.")
                    }
                },
                confirmButton = {
                    TextButton(
                        onClick = {
                            replacing = false
                            save()
                        },
                        enabled = unsent != null,
                    ) { Text("Save and reconnect") }
                },
                dismissButton = { TextButton(onClick = { replacing = false }) { Text("Cancel") } },
            )
        }
        Button(
            onClick = { if (vm != null && app.replaces(draft, vm.id)) replacing = true else save() },
            enabled = draft.isComplete && (form.changed || vm == null),
            modifier = Modifier.fillMaxWidth().height(48.dp),
        ) { Text(if (vm == null) "Connect" else "Save and reconnect") }

        val pinned = vm?.pinnedFingerprints?.collectAsStateWithLifecycle()?.value.orEmpty()
        if (vm != null && pinned.isNotEmpty()) {
            HorizontalDivider(Modifier.padding(vertical = 8.dp))
            TrustedKeys(saved, pinned)
            // Forgetting one from a pairing code would trust whichever key answers next, instead of the one the code named.
            if (!saved.paired) TextButton(onClick = { vm.forgetHostKey() }) { Text("Forget this computer's key") }
        }

        HorizontalDivider(Modifier.padding(vertical = 8.dp))
        Column(Modifier.bringIntoViewRequester(keySection), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            PhoneKeySection(phoneKey, draft.user, snackbar)
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun SettingsFrame(title: String, snackbar: SnackbarHostState, onBack: (() -> Unit)?, content: @Composable (Modifier) -> Unit) {
    Scaffold(
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            TopAppBar(
                title = { Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                navigationIcon = { onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } } },
            )
        },
    ) { padding ->
        content(Modifier.fillMaxSize().padding(padding).imePadding())
    }
}

/** A page of Settings, which stays readable on a tablet rather than stretching across it. */
@Composable
private fun SettingsPage(title: String, snackbar: SnackbarHostState, onBack: (() -> Unit)?, content: @Composable ColumnScope.() -> Unit) {
    SettingsFrame(title, snackbar, onBack) { page ->
        Column(
            page
                .verticalScroll(rememberScrollState())
                .settingsWidth()
                .padding(horizontal = PageMargin, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            content()
            Spacer(Modifier.height(16.dp))
        }
    }
}

internal fun Modifier.settingsWidth() = wrapContentWidth(Alignment.CenterHorizontally).widthIn(max = 640.dp)

private val PageMargin = 16.dp

/** Lets a list row, which brings margins of its own, reach over the page's: its content then lines up with the headings. */
private fun Modifier.edgeToEdge() = layout { measurable, constraints ->
    val margin = PageMargin.roundToPx()
    val row = measurable.measure(constraints.offset(horizontal = 2 * margin))
    layout(row.width - 2 * margin, row.height) { row.place(-margin, 0) }
}

/** Why the phone's key didn't load, where it didn't. */
@Composable
private fun PhoneKeyProblem(app: AppViewModel) {
    val phoneKey by app.phoneKey.collectAsStateWithLifecycle()
    val busy by app.phoneKeyBusy.collectAsStateWithLifecycle()
    // A key that failed may load now; the person has come to see.
    LaunchedEffect(app) { app.recheckPhoneKey() }
    phoneKey?.exceptionOrNull()?.let { PhoneKeyProblem(it, busy, onTryAgain = app::reloadPhoneKey, onMakeNew = app::makeNewPhoneKey) }
}

@Composable
private fun PhoneKeySection(phoneKey: Result<PhoneKeyInfo>?, user: String, snackbar: SnackbarHostState) {
    val clipboard = LocalClipboard.current
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    SectionTitle("This phone's key")
    val key = phoneKey?.getOrNull()
    when {
        phoneKey == null -> Text("Loading this phone's key…", style = MaterialTheme.typography.bodyMedium)
        // Shown at the top of Settings, by PhoneKeyProblem.
        key == null -> Text("See the problem above.", style = MaterialTheme.typography.bodyMedium)
        else -> {
            // The line authorized_keys needs, restricted to the bridge as docs/mobile-api.md prescribes.
            val home = if (user.isEmpty() || user == "root") "~" else "/home/$user"
            val line = "command=\"$home/.local/bin/cagents daemon bridge --mobile --start-work\",restrict ${key.openSsh}"
            Text(
                "Add this line to ~/.ssh/authorized_keys on the computer. It lets this key run only the cagents bridge. " +
                    "--start-work also lets this phone start agents in your projects; remove it for a phone that only reads, answers and sends messages, " +
                    "or for a cagents too old to know it, which then refuses the connection. " +
                    "Change the path if cagents is installed elsewhere; it must be absolute.",
                style = MaterialTheme.typography.bodyMedium,
            )
            Surface(color = MaterialTheme.colorScheme.surfaceContainerHighest, shape = RoundedCornerShape(8.dp)) {
                SelectionContainer {
                    Text(
                        line,
                        fontFamily = FontFamily.Monospace,
                        style = MaterialTheme.typography.bodySmall,
                        modifier = Modifier.padding(12.dp),
                    )
                }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(onClick = {
                    scope.launch {
                        clipboard.setClipEntry(ClipEntry(ClipData.newPlainText("authorized_keys line", line)))
                        snackbar.showSnackbar("Copied")
                    }
                }) {
                    Icon(Icons.Outlined.ContentCopy, null, Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("Copy line")
                }
                OutlinedButton(onClick = {
                    val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, line)
                    context.startActivity(Intent.createChooser(send, "Share the phone's key"))
                }) {
                    Icon(Icons.Outlined.Share, null, Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("Share")
                }
            }
            TextButton(onClick = {
                scope.launch {
                    clipboard.setClipEntry(ClipEntry(ClipData.newPlainText("public key", key.openSsh)))
                    snackbar.showSnackbar("Copied the public key")
                }
            }) { Text("Copy the public key alone") }
            if (key.hardwareBacked) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.Outlined.VerifiedUser, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                    Spacer(Modifier.width(8.dp))
                    Text(
                        "The private key stays in this phone's secure hardware.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
    }
}

/**
 * Why the phone's key didn't load, and the way out. A key that is damaged or
 * gone leads with making a new one; any other failure may pass, so it leads
 * with trying again, and offers a new key only as a last resort.
 */
@Composable
private fun PhoneKeyProblem(problem: Throwable, busy: Boolean, onTryAgain: () -> Unit, onMakeNew: () -> Unit) {
    val unusable = problem is PhoneKeyUnusable
    var confirming by rememberSaveable { mutableStateOf(false) }
    var details by rememberSaveable { mutableStateOf(false) }
    val onCard = MaterialTheme.colorScheme.onErrorContainer
    Surface(
        color = MaterialTheme.colorScheme.errorContainer,
        contentColor = onCard,
        shape = RoundedCornerShape(12.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Outlined.Key, null, Modifier.size(20.dp))
                Spacer(Modifier.width(8.dp))
                Text(
                    if (unusable) "This phone's key can't be used" else "Couldn't load this phone's key",
                    style = MaterialTheme.typography.titleMedium,
                )
            }
            Text(
                if (unusable) {
                    "The key this phone signs in with is damaged or gone, so no computer will accept it. " +
                        "Make a new key, then pair again with your computer, or add the new key there."
                } else {
                    "This phone's secure storage didn't answer. Try again in a moment. " +
                        "If it keeps failing, you can make a new key, which computers will need to be given."
                },
                style = MaterialTheme.typography.bodyMedium,
            )
            if (!unusable && details) {
                SelectionContainer {
                    Text(problem.toString(), style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                if (unusable) {
                    Button(onClick = { confirming = true }, enabled = !busy) { Text("Make a new key") }
                    TextButton(onClick = onTryAgain, enabled = !busy) { Text("Try again", color = onCard) }
                } else {
                    Button(onClick = onTryAgain, enabled = !busy) { Text("Try again") }
                    TextButton(onClick = { confirming = true }, enabled = !busy) { Text("Make a new key", color = onCard) }
                    TextButton(onClick = { details = !details }) { Text(if (details) "Hide details" else "Details", color = onCard) }
                }
            }
        }
    }
    if (confirming) {
        AlertDialog(
            onDismissRequest = { confirming = false },
            title = { Text("Make a new key?") },
            text = {
                Text(
                    if (unusable) {
                        "The old key is deleted. Computers that accepted it won't accept this phone " +
                            "until you pair again, or add the new key there."
                    } else {
                        "The current key may only be unavailable for now, and a new key deletes it for good. " +
                            "Computers that accepted it won't accept this phone until you pair again, or add the new key there."
                    },
                )
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirming = false
                        onMakeNew()
                    },
                    // Not while the key is reloading, which may find it working after all.
                    enabled = !busy,
                ) { Text("Make a new key", color = MaterialTheme.colorScheme.error.copy(alpha = if (busy) 0.38f else 1f)) }
            },
            dismissButton = { TextButton(onClick = { confirming = false }) { Text("Cancel") } },
        )
    }
}

/**
 * Whether the app asks for the person when it opens. Turning it off asks
 * first, so someone handed the unlocked app can't switch it off for later.
 */
@Composable
private fun AppLockSection(lock: AppLock, snackbar: SnackbarHostState) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val enabled by lock.enabled.collectAsStateWithLifecycle()
    var secure by remember { mutableStateOf(context.hasScreenLock()) }
    // Back from the system's settings, perhaps with a screen lock now.
    LifecycleResumeEffect(Unit) {
        secure = context.hasScreenLock()
        onPauseOrDispose {}
    }
    val prompt = rememberUnlockPrompt { outcome ->
        lock.promptEnded(confirmed = outcome == PromptOutcome.Confirmed)
        when (outcome) {
            PromptOutcome.Confirmed -> lock.setEnabled(false)
            PromptOutcome.Dismissed -> Unit
            PromptOutcome.NoCredential -> secure = false
            is PromptOutcome.Failed -> scope.launch { snackbar.showSnackbar(outcome.message) }
        }
    }
    val change = { on: Boolean ->
        if (on) {
            lock.setEnabled(true)
        } else {
            lock.promptStarted()
            prompt(unlockRequest("Turn off app lock", "Confirm it's you"))
        }
    }

    SectionTitle("Security")
    Row(
        Modifier
            .fillMaxWidth()
            // Without a screen lock there is nothing to turn on: a switch would claim it locks.
            .then(if (secure) Modifier.toggleable(value = enabled, role = Role.Switch, onValueChange = change) else Modifier)
            .padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text("App lock", style = MaterialTheme.typography.titleMedium)
            Text(
                when {
                    !secure -> "Needs a screen lock, which this phone doesn't have. Anyone using it can open cagents and steer your agents."
                    !enabled -> "Off. Anyone using this phone while it's unlocked can open cagents and steer your agents."
                    else -> "Asks for your fingerprint, face or screen lock when cagents opens, and after a minute away."
                },
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        if (secure) {
            Spacer(Modifier.width(16.dp))
            // The row toggles; the switch only shows it.
            Switch(checked = enabled, onCheckedChange = null)
        }
    }
    if (!secure) {
        OutlinedButton(onClick = { context.openScreenLockSettings() }) { Text("Set a screen lock") }
    }
}

/**
 * Whether the computer may wake the phone when an agent needs the person.
 * Turning it on asks for the system's permission first, where there is one.
 */
@Composable
private fun NotificationsSection(push: PushRegistrar) {
    val context = LocalContext.current
    val status by push.status.collectAsStateWithLifecycle()
    // Turned on whatever the answer: a refusal shows as blocked, with the way to allow it.
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { push.setEnabled(true) }
    val enabled = status != PushStatus.Off
    val change = { on: Boolean ->
        val permitted = Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU ||
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED
        if (on && !permitted) ask.launch(Manifest.permission.POST_NOTIFICATIONS) else push.setEnabled(on)
    }

    SectionTitle("Notifications")
    Row(
        Modifier
            .fillMaxWidth()
            .toggleable(value = enabled, role = Role.Switch, onValueChange = change)
            .padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text("When an agent needs you or a run fails", style = MaterialTheme.typography.titleMedium)
            Text(
                when (status) {
                    PushStatus.Off -> "Off"
                    PushStatus.TurningOn -> "Turning on…"
                    PushStatus.WaitingForComputer -> "Finishes when cagents next connects to your computer"
                    PushStatus.On -> "On"
                    PushStatus.Unavailable -> "Needs Google Play services or a UnifiedPush distributor"
                    PushStatus.Blocked -> "Notifications are blocked in system settings"
                    PushStatus.Refused -> "Your computer didn't accept this phone. Pair it again to turn this on."
                    PushStatus.Failed -> "Your computer couldn't turn this on. It tries again when cagents next connects."
                    PushStatus.Unsuitable -> "Your computer can't send to this phone's push service."
                    PushStatus.NeedsUpdate -> "Update cagents on your computer to turn this on."
                },
                style = MaterialTheme.typography.bodyMedium,
                color = when (status) {
                    PushStatus.Unavailable, PushStatus.Blocked, PushStatus.Refused, PushStatus.Failed,
                    PushStatus.Unsuitable, PushStatus.NeedsUpdate,
                    -> MaterialTheme.colorScheme.error
                    else -> MaterialTheme.colorScheme.onSurfaceVariant
                },
            )
        }
        Spacer(Modifier.width(16.dp))
        // The row toggles; the switch only shows it.
        Switch(checked = enabled, onCheckedChange = null)
    }
    Text(
        "Your computer wakes this phone through this phone's push service. What it sends is encrypted and says nothing about your agents.",
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
    if (status == PushStatus.Blocked) {
        OutlinedButton(onClick = {
            context.startActivity(
                Intent(AndroidSettings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(AndroidSettings.EXTRA_APP_PACKAGE, context.packageName),
            )
        }) { Text("Allow notifications") }
    }
}

@Composable
private fun SectionTitle(text: String) {
    Text(text, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
}

/** The way to add a computer, beneath the ones there are. */
@Composable
private fun PairAnother(onPair: () -> Unit) {
    ListItem(
        headlineContent = { Text("Pair another computer", color = MaterialTheme.colorScheme.primary) },
        leadingContent = { Icon(Icons.Outlined.Add, null, tint = MaterialTheme.colorScheme.primary) },
        colors = ListItemDefaults.colors(containerColor = Color.Transparent),
        modifier = Modifier.edgeToEdge().clickable(role = Role.Button, onClick = onPair),
    )
}

/** How a computer stands: that it can't be reached, or what waits and works there. */
@Composable
private fun standingText(one: Standing): AnnotatedString {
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
