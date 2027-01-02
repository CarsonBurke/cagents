package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.LastStart
import dev.cagents.mobile.client.ModelPick
import dev.cagents.mobile.client.StartChoices
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.ModelChoice
import dev.cagents.mobile.protocol.StartProvider
import dev.cagents.mobile.protocol.Surface
import dev.cagents.mobile.protocol.WorkOptions
import kotlin.test.Test
import kotlin.test.assertEquals

/** The one list of models, for a new chat and for one under way. */
class ModelPickerTest {
    private val options = WorkOptions(
        providers = listOf(
            StartProvider(
                "claude", "Claude Code", listOf(Surface.Chat),
                models = listOf(ModelChoice("opus", "Opus", listOf("low", "high")), ModelChoice("haiku", "Haiku")),
            ),
            StartProvider("codex", "Codex", listOf(Surface.Chat), models = listOf(ModelChoice("gpt-5", "GPT-5", listOf("medium", "high")))),
        ),
        defaultProvider = "claude",
    )
    private var choices = StartChoices()

    private fun sections(options: WorkOptions = this.options, listed: Boolean = true) =
        startModels(choices.modelGroups(options, LastStart()), listed, "Desk") { choices = it }

    private fun List<ModelSection>.selected() = flatMap { it.options }.filter { it.selected }.map { it.key }

    @Test
    fun choosingAModelChoosesTheAgentThatRunsIt() {
        assertEquals(listOf("Claude Code", "Codex"), sections().map { it.title })
        sections().flatMap { it.options }.first { it.title == "GPT-5" }.onPick()
        assertEquals("codex", choices.resolve(options).provider?.id)
        assertEquals(ModelPick("gpt-5", null), choices.model)
        assertEquals(listOf("codex/gpt-5"), sections().selected())
        startEfforts(choices.resolve(options), choices) { choices = it }.first { it.label == "High" }.onPick()
        assertEquals(StartChoices("codex", model = ModelPick("gpt-5", "high")), choices)
    }

    @Test
    fun aComputerThatListsNoModelsHasEachAgentsDefault() {
        val old = options.copy(providers = options.providers.map { it.copy(models = emptyList()) })
        val agents = sections(old, listed = false)
        assertEquals(listOf("Claude Code" to listOf("Default model"), "Codex" to listOf("Default model")), agents.map { each -> each.title to each.options.map { it.title } })
        agents[1].options.single().onPick()
        assertEquals("codex", choices.resolve(old).provider?.id)
        assertEquals(listOf("codex"), sections(old, listed = false).selected())
    }

    @Test
    fun aSearchFindsAModelByItsNameOrItsAgents() {
        assertEquals(listOf("Opus"), searchModels(sections(), " opus ").flatMap { it.options }.map { it.title })
        assertEquals(listOf("Codex"), searchModels(sections(), "codex").map { it.title })
        assertEquals(emptyList(), searchModels(sections(), "gemini"))
        assertEquals(2, searchModels(sections(), " ").size)
    }

    @Test
    fun aChatGoesOnWithItsAgentsModelsAndKeepsTheEffortWhereItCan() {
        val catalog = Catalog(models = listOf(ModelChoice("opus", "Opus", listOf("low", "high")), ModelChoice("sonnet", "Sonnet", listOf("high")), ModelChoice("haiku", "Haiku")))
        val state = ConversationState(model = "opus", reasoning = "high")
        val asked = mutableListOf<Pair<String, String?>>()
        val models = chatModels(catalog, state) { model, effort -> asked += model to effort }
        assertEquals(listOf("opus"), models.selected())
        // The one it is on asks for nothing.
        models.single().options.forEach { it.onPick() }
        chatEfforts(catalog, state) { model, effort -> asked += model to effort }.forEach { it.onPick() }
        assertEquals(listOf("sonnet" to "high", "haiku" to null, "opus" to "low"), asked)
        assertEquals(emptyList(), chatModels(Catalog(), state) { _, _ -> })
    }

    @Test
    fun aChatListsEachRepeatedDatedModelOnceAndKeepsTheDatedOneWhenInUse() {
        val alias = ModelChoice("anthropic/claude-opus-4-5", "Claude Opus 4.5", listOf("low", "high"))
        val dated = ModelChoice("anthropic/claude-opus-4-5-20251101", "Claude Opus 4.5", listOf("low", "high"), repeats = alias.id)
        val sonnet = ModelChoice("anthropic/claude-sonnet-4-0", "Claude Sonnet 4", listOf("high"))
        val catalog = Catalog(models = listOf(alias, dated, sonnet))

        val onSonnet = chatModels(catalog, ConversationState(model = sonnet.id)) { _, _ -> }
        assertEquals(listOf(alias.id, sonnet.id), onSonnet.single().options.map { it.key })

        val onDated = chatModels(catalog, ConversationState(model = dated.id, reasoning = "high")) { _, _ -> }
        assertEquals(listOf(dated.id, sonnet.id), onDated.single().options.map { it.key })
        assertEquals(listOf(dated.id), onDated.selected())
        assertEquals(listOf("Low", "High"), chatEfforts(catalog, ConversationState(model = dated.id, reasoning = "high")) { _, _ -> }.map { it.label })
    }
}
