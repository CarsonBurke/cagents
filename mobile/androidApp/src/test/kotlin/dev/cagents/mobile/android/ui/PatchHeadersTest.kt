package dev.cagents.mobile.android.ui

import kotlin.test.Test
import kotlin.test.assertEquals

class PatchHeadersTest {
    @Test
    fun onlyLinesBeforeAHunkAreFileHeaders() {
        val lines = listOf(
            "diff --git a/q.sql b/q.sql",
            "index 1..2",
            "--- a/q.sql",
            "+++ b/q.sql",
            "@@ -1,2 +1,2 @@",
            "--- a comment removed",
            "+++i;",
            " select 1;",
            "diff --git a/r.lua b/r.lua",
            "--- a/r.lua",
            "+++ b/r.lua",
            "@@ -1 +1 @@",
            "-x",
        )
        assertEquals(
            listOf(true, true, true, true, true, false, false, false, true, true, true, true, false),
            patchHeaders(lines).toList(),
        )
    }

    @Test
    fun aBareHunkHasNoFileHeaders() {
        assertEquals(listOf(true, false, false), patchHeaders(listOf("@@ -1 +1 @@", "---x", "+++y")).toList())
    }
}
