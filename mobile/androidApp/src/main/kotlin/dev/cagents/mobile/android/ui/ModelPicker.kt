package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.ModelGroup
import dev.cagents.mobile.client.ResolvedStart
import dev.cagents.mobile.client.StartChoices
import dev.cagents.mobile.client.agentLabel
import dev.cagents.mobile.client.defaultReasoningLabel
import dev.cagents.mobile.client.reasoningFor
import dev.cagents.mobile.client.reasoningLabel
import dev.cagents.mobile.client.unnamed
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ConversationState

// The one list of models, as the desktop's: under the agent that runs each,
// with the chosen one's reasoning effort beneath it.

/** One model to choose, or, where a computer doesn't list any, an agent on its default. */
internal class ModelOption(
    val key: String,
    val title: String,
    val detail: String? = null,
    val selected: Boolean = false,
    /** The provider to mark it with, where no heading says whose it is. */
    val provider: String? = null,
    val onPick: () -> Unit,
)

/** A provider's models, under its name where the list has more than one's. */
internal class ModelSection(val provider: String?, val title: String?, val options: List<ModelOption>)

/** One reasoning effort of the model chosen. */
internal class EffortOption(val label: String, val selected: Boolean, val onPick: () -> Unit)

/**
 * The models a new chat can start on. A computer from before it listed them
 * ([listed] is false) has a row for each agent instead.
 */
internal fun startModels(groups: List<ModelGroup>, listed: Boolean, computer: String, onChoose: (StartChoices) -> Unit): List<ModelSection> =
    if (!listed) {
        listOf(
            ModelSection(null, null, groups.map { group ->
                ModelOption(group.provider.id, group.shown.agentLabel, selected = group.selected, provider = group.provider.id) { onChoose(group.choices) }
            }),
        )
    } else {
        groups.map { group ->
            ModelSection(group.provider.id, group.provider.label, group.rows.map { row ->
                ModelOption(
                    "${group.provider.id}/${row.id.orEmpty()}",
                    if (row.unnamed) "Its default model" else row.label,
                    when {
                        !row.unnamed -> null
                        group.shown.offer.models.isEmpty() -> "Its models are listed once it has run on $computer"
                        else -> "Whichever its settings choose"
                    },
                    selected = row == group.selectedRow,
                ) { onChoose(group.choose(row)) }
            })
        }
    }

/** The reasoning efforts of the model [shown], its own first. */
internal fun startEfforts(shown: ResolvedStart, choices: StartChoices, onChoose: (StartChoices) -> Unit): List<EffortOption> {
    val row = shown.modelRow
    if (row.reasoning.isEmpty() && shown.reasoning == null) return emptyList()
    val own = choices.copy(provider = shown.provider?.id)
    return listOf(EffortOption(row.defaultReasoningLabel, shown.reasoning == null) { onChoose(own.withReasoning(null, shown)) }) +
        row.reasoning.map { level -> EffortOption(reasoningLabel(level), shown.reasoning == level) { onChoose(own.withReasoning(level, shown)) } }
}

/** The models a chat under way can go on with, which are its own agent's. [onChoose] takes the model and effort to ask for. */
internal fun chatModels(catalog: Catalog, state: ConversationState, onChoose: (model: String, effort: String?) -> Unit): List<ModelSection> =
    if (catalog.models.isEmpty()) {
        emptyList()
    } else {
        listOf(
            ModelSection(null, null, catalog.models.map { model ->
                val current = model.id == state.model
                ModelOption(model.id, model.label, selected = current) {
                    // Without a level the provider returns to its default; keep the current one where the new model has it.
                    if (!current) onChoose(model.id, reasoningFor(model, state.reasoning))
                }
            }),
        )
    }

/** The reasoning efforts of the model a chat is on. */
internal fun chatEfforts(catalog: Catalog, state: ConversationState, onChoose: (model: String, effort: String?) -> Unit): List<EffortOption> {
    val model = catalog.models.firstOrNull { it.id == state.model } ?: return emptyList()
    return model.reasoning.map { level ->
        EffortOption(reasoningLabel(level), level == state.reasoning) { if (level != state.reasoning) onChoose(model.id, level) }
    }
}

/** Those of [sections] that [words] name, by the model or by whose it is. */
internal fun searchModels(sections: List<ModelSection>, words: String): List<ModelSection> {
    val sought = words.trim()
    if (sought.isEmpty()) return sections
    return sections.mapNotNull { section ->
        if (section.title?.contains(sought, ignoreCase = true) == true) return@mapNotNull section
        section.options.filter { option -> listOf(option.title, option.key).any { it.contains(sought, ignoreCase = true) } }
            .takeIf { it.isNotEmpty() }
            ?.let { ModelSection(section.provider, section.title, it) }
    }
}

/** What the list shows, in its order. */
private sealed interface ModelItem {
    val key: String

    class Heading(val section: ModelSection) : ModelItem {
        override val key get() = "heading/${section.provider}"
    }

    class Choice(val option: ModelOption) : ModelItem {
        override val key get() = "model/${option.key}"
    }

    class Efforts(val efforts: List<EffortOption>) : ModelItem {
        override val key get() = "efforts"
    }
}

/**
 * The [sections], under a search once there are many, open at the one chosen
 * with its [efforts] beneath it. Choosing a model is done with the list
 * ([onDone]); an effort can be tried against the others. [below] goes after them.
 */
@Composable
internal fun ModelList(
    sections: List<ModelSection>,
    efforts: List<EffortOption>,
    enabled: Boolean,
    onDone: () -> Unit,
    modifier: Modifier = Modifier,
    below: @Composable () -> Unit = {},
) {
    var query by rememberSaveable { mutableStateOf("") }
    val items = searchModels(sections, query).flatMap { section ->
        listOfNotNull(section.title?.let { ModelItem.Heading(section) }) + section.options.flatMap { option ->
            listOfNotNull(ModelItem.Choice(option), ModelItem.Efforts(efforts).takeIf { option.selected && efforts.isNotEmpty() })
        }
    }
    Column(modifier) {
        if (sections.sumOf { it.options.size } >= SEARCH_FROM) {
            PickerSearchField(query, "Search models") { query = it }
            if (items.isEmpty()) SheetHint("No model matches that.")
        }
        // What is above the one chosen stays in view, to say whose it is and that there is more.
        val at = items.indexOfFirst { it is ModelItem.Choice && it.option.selected }
        val list = rememberLazyListState(initialFirstVisibleItemIndex = (at - 1).coerceAtLeast(0))
        LazyColumn(Modifier.weight(1f, fill = false).selectableGroup(), state = list) {
            items(items.size, key = { items[it].key }, contentType = { items[it]::class }) { index ->
                when (val item = items[index]) {
                    is ModelItem.Heading -> AgentHeading(item.section)
                    is ModelItem.Choice -> {
                        val option = item.option
                        SheetChoice(
                            option.title, option.detail, option.selected, enabled,
                            mark = option.provider?.takeIf(::hasProviderMark)?.let { { ProviderMark(it, 20.dp) } },
                        ) {
                            option.onPick()
                            onDone()
                        }
                    }
                    is ModelItem.Efforts -> Efforts(item.efforts, enabled)
                }
            }
            item(key = "below") { below() }
        }
    }
}

@Composable
private fun AgentHeading(section: ModelSection) {
    Row(
        Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 4.dp).semantics(mergeDescendants = true) { heading() },
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        if (hasProviderMark(section.provider)) ProviderMark(section.provider, 18.dp)
        Text(section.title.orEmpty(), style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
private fun Efforts(efforts: List<EffortOption>, enabled: Boolean) {
    // Beneath the model's name, past its radio button.
    Column(Modifier.fillMaxWidth().padding(start = 56.dp, end = 16.dp, bottom = 8.dp)) {
        Text("Reasoning effort", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        FlowRow(Modifier.selectableGroup(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            efforts.forEach { effort ->
                FilterChip(selected = effort.selected, onClick = effort.onPick, label = { Text(effort.label) }, enabled = enabled)
            }
        }
    }
}
