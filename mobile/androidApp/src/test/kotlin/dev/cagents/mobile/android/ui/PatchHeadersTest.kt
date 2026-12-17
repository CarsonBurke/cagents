package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.DiffPart
import kotlin.test.Test
import kotlin.test.assertEquals

class PatchHeadersTest {
    @Test
    fun aHunkRunsForTheLinesItCounts() {
        val lines = listOf(
            "diff --git a/q.sql b/q.sql",
            "index 1..2",
            "--- a/q.sql",
            "+++ b/q.sql",
            "@@ -1,2 +1,2 @@",
            "--- a comment removed",
            "+++i;",
            " select 1;",
            "--- a/r.lua",
            "+++ b/r.lua",
            "@@ -1 +1 @@",
            "-x",
            "+y",
            "\\ No newline at end of file",
        )
        assertEquals(
            listOf(true, true, true, true, true, false, false, false, true, true, true, false, false, false),
            patchHeaders(lines).toList(),
        )
    }

    @Test
    fun eachPatchOnAPageIsReadOnItsOwnAndAContinuationStartsInAHunk() {
        val (lines, headers) = patchLines(
            listOf(
                DiffPart("a", 0, "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n"),
                DiffPart("b", 0, "--- a/x\n+++ b/x\n@@ -2 +2 @@\n-c\n+d\n"),
                DiffPart("c", 900, "--- removed\n+++ added\n@@ -9 +9 @@\n-e\n+f\n"),
            ),
        )
        assertEquals(15, lines.size)
        assertEquals(
            listOf(true, true, true, false, false) + listOf(true, true, true, false, false) + listOf(false, false, true, false, false),
            headers.toList(),
        )
    }

    @Test
    fun aPureAddEndsAfterItsAddedLinesAndAnEmptyLineIsContext() {
        val lines = listOf("@@ -0,0 +1,2 @@", "+a", "+b", "--- a/next", "@@ -1,2 +1,2 @@", "", "-x", "+y")
        assertEquals(listOf(true, false, false, true, true, false, false, false), patchHeaders(lines).toList())
    }

    @Test
    fun aMalformedOrOversizedHunkRunsToTheNextHunk() {
        val lines = listOf("@@ nonsense @@", "--- x", "@@ -1,99999999999 +1 @@", "+++ y", "@@ -1 +1 @@", "-a", "+b", "--- a/z")
        assertEquals(listOf(true, false, true, false, true, false, false, true), patchHeaders(lines).toList())
    }
}
