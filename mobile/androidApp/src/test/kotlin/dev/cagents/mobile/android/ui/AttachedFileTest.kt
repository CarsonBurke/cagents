package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.ItemBody
import kotlin.test.Test
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class AttachedFileTest {
    @Test
    fun aFileIsToldFromAPictureByItsName() {
        for (name in listOf("server.log", "design-notes.pdf", "notes.png.zip")) assertTrue(ItemBody.Image(name).isOtherFile(), name)
        for (name in listOf("", "Image 1", "whiteboard.PNG", "photo.jpeg", "The page as it was at 1.")) assertFalse(ItemBody.Image(name).isOtherFile(), name)
        assertFalse(ItemBody.Image("chart.v2", available = true).isOtherFile(), "the computer serves it as a picture")
    }
}
