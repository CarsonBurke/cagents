package dev.cagents.mobile.android.ui

import java.io.File
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertTrue

class LicensesTest {
    private val notices = File("src/main/assets/licenses")
    private fun read(file: String) = if (file == "index.json") File("licenses.json").readText() else notices.resolve(file).readText()
    private val libraries = (readLicenses(null, ::read) as LicensesPage.Index).libraries
    private fun notice(name: String) = readLicenses(name, ::read) as LicensesPage.Notice

    @Test
    fun everyRuntimeModuleHasOneOwnerAndEveryNoticeHasAReader() {
        assertEquals(libraries.size, libraries.distinctBy { it.name }.size)
        val modules = libraries.flatMap { it.modules }
        assertEquals(modules.size, modules.distinct().size)
        assertEquals(notices.listFiles()!!.map { it.nameWithoutExtension }.toSet(), libraries.flatMap { it.texts }.toSet())
        val whitespace = Regex("\\s+")
        for (library in libraries) {
            assertTrue(library.name.isNotBlank() && library.license.isNotBlank() && library.texts.isNotEmpty())
            if (library.includedIn == null) {
                assertTrue(library.modules.isNotEmpty())
                assertTrue(library.modules.all { module -> module.split(':').let { it.size == 3 && it.none(String::isBlank) } })
            } else {
                assertTrue(library.modules.isEmpty())
                assertTrue(library.components.isNotEmpty())
                assertTrue(libraries.single { it.name == library.includedIn }.modules.isNotEmpty())
            }
            val page = notice(library.name)
            assertEquals(library, page.library)
            val original = library.texts.joinToString(" ") { read("$it.txt") }
            assertTrue(original.isNotBlank())
            assertEquals(original.trim().split(whitespace), page.text.split(whitespace), library.name)
        }
    }

    @Test
    fun nativeCodeAndFontsKeepTermsDistinctFromTheirHost() {
        val math = notice("RaTeX")
        assertTrue(math.library.modules.single().startsWith("io.github.erweixin:ratex-android:"))
        assertTrue("Copyright (c) erweixin" in math.text)
        val fonts = notice("KaTeX fonts")
        assertEquals("RaTeX", fonts.library.includedIn)
        assertTrue("Khan Academy" in fonts.text && "SIL OPEN FONT LICENSE Version 1.1" in fonts.text)
        assertTrue("KaTeX_Typewriter" in fonts.text && "TERMINATION" in fonts.text && "DISCLAIMER" in fonts.text)
        assertTrue("PREAMBLE\n\nThe goals" in fonts.text)
        assertTrue("\n\n* Redistributions in binary form" in notice("Protocol Buffers").text)
        assertTrue(notice("CameraX").library.modules.any { it.startsWith("androidx.camera:camera-core:") })
        val yuv = notice("libyuv")
        assertEquals("CameraX", yuv.library.includedIn)
        assertTrue("LibYuv Project Authors" in yuv.text)
        assertTrue("Unicode, Inc." in notice("Unicode normalization").text)
    }

    @Test
    fun opensOnlyTheRequestedTextsIncludingThePackagedNoticeAndTheFullLicense() {
        val opened = mutableListOf<String>()
        val page = readLicenses("Jakarta Dependency Injection") { file ->
            opened.add(file)
            read(file)
        } as LicensesPage.Notice
        assertEquals(listOf("index.json", "jakarta-inject.txt", "apache-2.0.txt"), opened)
        assertTrue("Eclipse Jakarta Dependency Injection" in page.text && "END OF TERMS AND CONDITIONS" in page.text)
        assertTrue("The Legion of the Bouncy Castle" in notice("Bouncy Castle").text)
        assertTrue("QOS.ch" in notice("SLF4J").text)
        assertTrue("JCraft" in notice("SSHJ").text)
        assertTrue("Barcode4J" in notice("ZXing").text)
        assertEquals("Kotlin standard library", notice("ThreeTenBP").library.includedIn)
        assertTrue("Eric Ford" in notice("Boost Math").text)
        // A restored name never becomes a path into the APK.
        assertFailsWith<NoSuchElementException> { readLicenses("../other") { file -> assertEquals("index.json", file); read(file) } }
    }

    @Test
    fun findsLibrariesByNameModuleBundledComponentAndLicense() {
        fun search(words: String) = libraries.filter { it.matches(words) }.map { it.name }
        assertEquals(listOf("KaTeX fonts"), search("katex"))
        assertTrue("Jetpack Compose" in search("ui-tooling"))
        assertTrue("RaTeX native libraries" in search("REGEX-AUTOMATA"))
        assertTrue("Protocol Buffers" in search("bsd 3-clause"))
        assertEquals(listOf("SSHJ"), search("sshj"))
        assertTrue(search("nothing called this").isEmpty())
        assertEquals(libraries.map { it.name }.sortedBy { it.lowercase() }, search(""))
    }
}
