package dev.cagents.mobile.android

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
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

    /** Other apps can start the launcher activity with any extras, so the one that opens conversations must stay private. */
    @Test
    fun onlyTheAppCanOpenAConversation() {
        val manifest = DocumentBuilderFactory.newInstance().apply { isNamespaceAware = true }
            .newDocumentBuilder().parse(File("src/main/AndroidManifest.xml"))
        val android = "http://schemas.android.com/apk/res/android"
        val activities = manifest.getElementsByTagName("activity").let { list ->
            (0 until list.length).map { list.item(it) as Element }.associateBy { it.getAttributeNS(android, "name") }
        }
        assertEquals("false", activities.getValue(".OpenConversationActivity").getAttributeNS(android, "exported"))
        // The launcher is exported, so it mustn't act on a session it's handed.
        val launcher = File("src/main/kotlin/dev/cagents/mobile/android/MainActivity.kt").readText()
        assertFalse("EXTRA_SESSION" in launcher || "requestConversation" in launcher || "conversationLinks" in launcher)
    }
}
