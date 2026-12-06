package dev.cagents.mobile.android

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue
import org.w3c.dom.Element

class ConversationLinksTest {
    @Test
    fun aRequestWaitsUntilItsConversationShows() {
        val links = ConversationLinks()
        links.request("a")
        assertEquals("a", links.requested.value)
        links.opened("a")
        assertNull(links.requested.value)
    }

    @Test
    fun showingAnOlderRequestKeepsANewerOne() {
        val links = ConversationLinks()
        links.request("a")
        links.request("b")
        links.opened("a")
        assertEquals("b", links.requested.value)
    }

    @Test
    fun aBlankSessionAsksForNothing() {
        val links = ConversationLinks()
        links.request(" ")
        assertNull(links.requested.value)
    }

    private val android = "http://schemas.android.com/apk/res/android"

    private val components: List<Element> by lazy {
        val manifest = DocumentBuilderFactory.newInstance().apply { isNamespaceAware = true }
            .newDocumentBuilder().parse(File("src/main/AndroidManifest.xml"))
        listOf("activity", "activity-alias", "service", "receiver", "provider").flatMap { tag ->
            manifest.getElementsByTagName(tag).let { list -> (0 until list.length).map { list.item(it) as Element } }
        }
    }

    private fun Element.children(tag: String): List<Element> =
        getElementsByTagName(tag).let { list -> (0 until list.length).map { list.item(it) as Element } }

    private fun Element.attr(name: String): String = getAttributeNS(android, name)

    /** What each of [component]'s intent filters matches: its actions, categories and data, sorted. */
    private fun filters(component: Element): Set<List<String>> = component.children("intent-filter").mapTo(HashSet()) { filter ->
        filter.children("action").map { "action " + it.attr("name") }.sorted() +
            filter.children("category").map { "category " + it.attr("name") }.sorted() +
            filter.children("data").map { "data ${it.attr("scheme")}://${it.attr("host")}" }.sorted()
    }

    /**
     * Another app can start only what is exported, which a component with an
     * intent filter is unless it says otherwise. Only the launcher is, and
     * only to launch the app or offer a pairing code: nothing another app
     * can send it names a conversation.
     */
    @Test
    fun anotherAppCanOnlyLaunchTheAppOrOfferAPairingCode() {
        val exported = components.filter { it.attr("exported").ifEmpty { if (filters(it).isEmpty()) "false" else "true" } == "true" }
        assertEquals(listOf(".MainActivity"), exported.map { it.attr("name") })
        assertEquals(
            setOf(
                listOf("action android.intent.action.MAIN", "category android.intent.category.LAUNCHER"),
                listOf(
                    "action android.intent.action.VIEW",
                    "category android.intent.category.BROWSABLE",
                    "category android.intent.category.DEFAULT",
                    "data cagents-mobile://pair",
                ),
            ),
            filters(exported.single()),
        )
    }

    /** The app's notifications open a conversation through an activity no other app can start or match. */
    @Test
    fun onlyTheAppCanOpenAConversation() {
        val opener = components.single { it.attr("name") == ".${OpenConversationActivity::class.simpleName}" }
        assertEquals("false", opener.attr("exported"))
        assertTrue(filters(opener).isEmpty())
    }
}
