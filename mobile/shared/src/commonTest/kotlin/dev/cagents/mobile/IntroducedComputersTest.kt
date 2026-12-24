package dev.cagents.mobile

import dev.cagents.mobile.protocol.IntroducedComputer
import dev.cagents.mobile.protocol.ServerLine
import dev.cagents.mobile.protocol.decodeServerLine
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs

class IntroducedComputersTest {
    private val key = "SHA256:uNiVztksCsDhcc0u9e8BujQXVUpKZIDTMczCvj3tD2s"

    private fun read(computers: String): List<IntroducedComputer> {
        val line = """{"type":"welcome","api":1,"server_version":"0.4.0","computers":$computers}"""
        return assertIs<ServerLine.WelcomeLine>(decodeServerLine(line)).welcome.computers
    }

    private fun one(
        name: String = "laptop",
        user: String = "sam",
        port: String = "22",
        hostKey: String = key,
        hosts: String = """["laptop.example"]""",
    ) = """{"name":"$name","user":"$user","port":$port,"host_key":"$hostKey","hosts":$hosts}"""

    @Test
    fun aWelcomeTellsOfTheOtherComputers() {
        assertEquals(
            listOf(IntroducedComputer("laptop", "sam", 2222, key, listOf("laptop.example", "192.168.1.20", "fd7a:115c:a1e0::1"))),
            read("[${one(port = "2222", hosts = """["laptop.example","192.168.1.20","fd7a:115c:a1e0::1"]""")}]"),
        )
    }

    @Test
    fun aWelcomeWithoutAnyIsReadAsBefore() {
        val line = """{"type":"welcome","api":1,"server_version":"0.3.0"}"""
        assertEquals(emptyList(), assertIs<ServerLine.WelcomeLine>(decodeServerLine(line)).welcome.computers)
        for (none in listOf("[]", "null", "{}", "7")) assertEquals(emptyList(), read(none), none)
    }

    @Test
    fun aBadOneIsLeftOutAlone() {
        val bad = listOf(
            "null",
            "7",
            "{}",
            one(user = ""),
            one(user = "sam\\u0000"),
            one(port = "0"),
            one(port = "65536"),
            one(port = "\"ssh\""),
            one(hostKey = "SHA256:short"),
            one(hostKey = "$key="),
            one(hosts = "[]"),
            one(hosts = "[null]"),
            one(hosts = List(17) { "\"h$it.example\"" }.toString()),
        ) + listOf("", "-oProxyCommand=x", "a b", "a/b", "user@host", "a..b", "a".repeat(64), "fe80::1%wlan0", "1::2::3", "1:2:3", ":::", "::")
            .map { one(hosts = """["laptop.example","$it"]""") }
        for (entry in bad) {
            assertEquals(listOf("before", "after"), read("[${one(name = "before")},$entry,${one(name = "after")}]").map { it.name }, entry)
        }
    }

    @Test
    fun anAddressIsANameOrAnIpAddress() {
        for (host in listOf("laptop", "my_pc.local", "laptop.tail1234.ts.net.", "10.0.0.7", "::1", "fe80::a:1", "1:2:3:4:5:6:7:8", "::ffff:10.0.0.7")) {
            assertEquals(listOf(host), read("[${one(hosts = """["$host"]""")}]").single().hosts)
        }
    }

    @Test
    fun noMoreThanTheLimitAreRead() {
        assertEquals(32, read(List(40) { one(name = "c$it") }.toString()).size)
    }
}
