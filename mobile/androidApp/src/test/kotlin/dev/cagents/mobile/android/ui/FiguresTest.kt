package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Picture
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class FiguresTest {
    private val before = Picture("1", "/tmp/before.png", 1080, 2400)
    private val after = Picture("2", "/tmp/after.png", 1080, 2400)
    private val wide = Picture("3", "wide.png", 2560, 1440)

    private fun shown(text: String) = withFigures(markdownBlocks(text, finished = true), listOf(before, after, wide))

    @Test
    fun aTablesPicturesStandUnderTheirColumnsNames() {
        val pair = MarkdownBlock.Figures(listOf(Figure("Before", before), Figure("After", after)), row = true)
        assertEquals(
            listOf(pair, MarkdownBlock.Paragraph("The settings page")),
            shown("| Before | After |\n| --- | --- |\n| ![a](/tmp/before.png) | ![b](/tmp/after.png) |\n| The settings page | |"),
        )
        assertEquals(
            listOf<MarkdownBlock>(pair),
            shown("| ![a](/tmp/before.png) | ![b](/tmp/after.png) |\n| --- | --- |\n| Before | After |"),
        )
    }

    @Test
    fun picturesNextToEachOtherBelongTogether() {
        val pair = MarkdownBlock.Figures(listOf(Figure("Before", before), Figure("After", after)))
        assertEquals(listOf<MarkdownBlock>(pair), shown("![Before](/tmp/before.png) ![After](/tmp/after.png)"))
        assertEquals(listOf<MarkdownBlock>(pair), shown("![Before](/tmp/before.png)\n\n![After](/tmp/after.png)"))
        assertEquals(
            listOf(
                MarkdownBlock.Paragraph("It was"),
                MarkdownBlock.Figures(listOf(Figure("Before", before))),
                MarkdownBlock.Paragraph("and is"),
                MarkdownBlock.Figures(listOf(Figure("After", after))),
            ),
            shown("It was ![Before](/tmp/before.png) and is ![After](/tmp/after.png)"),
        )
    }

    @Test
    fun aPictureInAListStandsUnderItsItem() {
        assertEquals(
            listOf(
                MarkdownBlock.ListItem(0, ListMarker.Bullet, "The page"),
                MarkdownBlock.Figures(listOf(Figure("", wide)), depth = 1),
            ),
            shown("- The page ![](wide.png)"),
        )
    }

    @Test
    fun anImageOnTheWebStaysALinkAndCodeStaysAsWritten() {
        assertEquals(
            listOf<MarkdownBlock>(MarkdownBlock.Paragraph("See [Chart](https://a.example/c.png)")),
            shown("See ![Chart](https://a.example/c.png)"),
        )
        val code = "Write `![a](/tmp/before.png)`"
        assertEquals(listOf<MarkdownBlock>(MarkdownBlock.Paragraph(code)), shown(code))
        assertFalse(namesPicture(code))
        assertFalse(namesPicture("![Chart](https://a.example/c.png)"))
        assertTrue(namesPicture("![Before](/tmp/before.png)"))
    }

    @Test
    fun aPictureThatIsALinkLeavesNoneOfItsMarks() {
        assertEquals(
            listOf<MarkdownBlock>(MarkdownBlock.Figures(listOf(Figure("Before", before)))),
            shown("[![Before](/tmp/before.png)](https://a.example)"),
        )
    }

    @Test
    fun aSwipeGoesThroughEveryPictureOfTheAnswer() {
        val blocks = shown("![Before](/tmp/before.png)\n\nWords\n\n> ![After](/tmp/after.png)")
        assertEquals(listOf(before, after), figuresIn(blocks).map { it.picture })
    }

    @Test
    fun aPictureIsAsWideAsTheChatUnlessItIsSmallOrTall() {
        assertEquals(Drawn(320f, 180f), drawn(wide, 320f))
        assertEquals(Drawn(64f, 32f), drawn(Picture("s", width = 64, height = 32), 380f))
        assertEquals(Drawn(280f, 560f), drawn(Picture("p", width = 1000, height = 2000), 380f))
        assertEquals(Drawn(380f, 560f, cropped = true), drawn(Picture("t", width = 1000, height = 9000), 380f))
        // Its size unknown, it still holds a place.
        assertEquals(Drawn(320f, 240f), drawn(Picture("u"), 320f))
    }

    @Test
    fun onlyPicturesThatStayLargeEnoughStandSideBySide() {
        val phones = listOf(Figure("Before", before), Figure("After", after))
        assertTrue(besideEachOther(phones, 380f))
        assertFalse(besideEachOther(phones, 260f))
        assertFalse(besideEachOther(listOf(Figure("Before", wide), Figure("After", wide)), 380f))
        assertTrue(besideEachOther(listOf(Figure("Before", wide), Figure("After", wide)), 900f))
        assertFalse(besideEachOther(phones + phones, 380f))
        assertFalse(besideEachOther(listOf(phones[0], Figure("After", after.copy(unavailable = "Gone"))), 380f))
    }

    @Test
    fun aPictureIsReducedNoFurtherThanItShows() {
        assertEquals(1, sampleFor(1080, 2400, 1080))
        assertEquals(2, sampleFor(2560, 1440, 1080))
        assertEquals(2, sampleFor(6000, 4000, Int.MAX_VALUE))
        assertEquals(4, sampleFor(400, 20_000, Int.MAX_VALUE))
    }

    @Test
    fun zoomingKeepsWhatIsUnderTheFingersAndTheEdgesOutside() {
        assertEquals(Zoom(2f, -100f, 0f), Zoom().moved(100f, 0f, 0f, 0f, 2f, 1000, 2000))
        assertEquals(Zoom(2f, 500f, -1000f), Zoom(2f).moved(0f, 0f, 9000f, -9000f, 1f, 1000, 2000))
        assertEquals(1f, Zoom(2f, 500f, 0f).moved(0f, 0f, 0f, 0f, 0.1f, 1000, 2000).scale)
    }
}
