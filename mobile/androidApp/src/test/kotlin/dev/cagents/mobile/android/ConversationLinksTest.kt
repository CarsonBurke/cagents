package dev.cagents.mobile.android

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import kotlin.test.Test
import dev.cagents.mobile.android.data.ConnectionSettings
import kotlin.test.assertEquals
import kotlin.test.assertNotEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue
import org.w3c.dom.Element

class ConversationLinksTest {
    private var known = setOf("workstation")
    private fun links() = ConversationLinks { it in known }
    private fun asked(session: String, computer: String = "workstation") = ConversationLinks.Requested(computer, session)

    @Test
    fun aRequestWaitsUntilItsConversationShows() {
        val links = links()
        links.request("workstation", "a")
        assertEquals(asked("a"), links.requested.value)
        links.opened(asked("a"))
        assertNull(links.requested.value)
    }

    @Test
    fun showingAnOlderRequestKeepsANewerOne() {
        val links = links()
        links.request("workstation", "a")
        links.request("workstation", "b")
        links.opened(asked("a"))
        assertEquals(asked("b"), links.requested.value)
    }

    @Test
    fun aNotificationThatNamesNoAgentAsksForWhatWaits() {
        val links = links()
        links.requestAttention("workstation")
        assertEquals(ConversationLinks.Requested("workstation", null), links.requested.value)
        links.opened(ConversationLinks.Requested("workstation", null))
        links.requestAttention("removed")
        assertNull(links.requested.value)
    }

    @Test
    fun aBlankSessionAsksForNothing() {
        val links = links()
        links.request("workstation", " ")
        assertNull(links.requested.value)
    }

    /** A notification left from a computer since removed opens nothing: its sessions aren't any other's. */
    @Test
    fun aLinkOpensOnlyOnItsOwnComputer() {
        val links = links()
        links.request("laptop", "a")
        assertNull(links.requested.value)
        known = setOf("workstation", "laptop")
        links.request("laptop", "a")
        assertEquals(asked("a", "laptop"), links.requested.value)
        // The same session ID on the other computer is another conversation.
        links.opened(asked("a"))
        assertEquals(asked("a", "laptop"), links.requested.value)
    }

    @Test
    fun eachSessionsLinkHasItsOwnRequestCode() {
        val codes = listOf("workstation" to "a", "workstation" to "b", "laptop" to "a")
            .map { (computer, session) -> ConversationLinks.requestCode(computer, session) }
        assertEquals(codes.size, codes.toSet().size)
        assertTrue(0 !in codes)
    }

    @Test
    fun aComputerIdIsStableAndTellsComputersApart() {
        val computer = ConnectionSettings(hosts = listOf("workstation.local"), user = "person")
        assertEquals(computer.computerId, computer.copy(name = "workstation").computerId)
        assertNotEquals(computer.computerId, computer.copy(user = "other").computerId)
        assertEquals(32, computer.computerId.length)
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
            filter.children("data").map { "data ${it.attr("scheme")}://${it.attr("host")}${it.attr("mimeType")}" }.sorted()
    }

    /**
     * Another app can start only what is exported, which a component with an
     * intent filter is unless it says otherwise. The launcher is, only to
     * launch the app or offer a pairing code, and where other apps share, only
     * to offer what they do: nothing another app can send names a conversation.
     */
    @Test
    fun anotherAppCanOnlyLaunchTheAppOrOfferAPairingCodeOrShare() {
        val exported = components.filter { it.attr("exported").ifEmpty { if (filters(it).isEmpty()) "false" else "true" } == "true" }
        assertEquals(listOf(".MainActivity", ".${ShareActivity::class.simpleName}"), exported.map { it.attr("name") })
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
            filters(exported.first()),
        )
        assertEquals(
            setOf(
                listOf(
                    "action android.intent.action.SEND",
                    "action android.intent.action.SEND_MULTIPLE",
                    "category android.intent.category.DEFAULT",
                    "data ://*/*",
                ),
            ),
            filters(exported.last()),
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
