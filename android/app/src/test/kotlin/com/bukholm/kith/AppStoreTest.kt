package com.bukholm.kith

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AppStoreTest {
    private val id = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio"
    private val host = "$id.alt"

    private fun app(json: String) = AppStore.decode("""{"version": 3, "apps": [$json]}""")

    @Test
    fun appsRoundTrip() {
        val apps = listOf(
            SavedApp(
                host = host,
                link = "kith://add?ticket=t",
                name = "Notes",
                added = 1,
                named = true,
                showBar = false,
                lastOpened = 2,
                lastSeen = 3,
                manifest = AppManifest(name = "Notes app", startUrl = "https://$host/start"),
                backends = listOf(SavedBackend("b.$host", "kith://add?ticket=b", "Home", 4)),
            ),
            SavedApp(host = "x.alt", link = "kith://add?app=x&src=https%3A%2F%2Fexample.com%2F", name = "App x", added = 5),
        )
        assertEquals(apps, AppStore.decode(AppStore.encode(apps)))
        assertEquals(3, JSONObject(AppStore.encode(apps)).getInt("version"))
    }

    @Test
    fun badEntriesLoseOnlyThemselves() {
        val apps = AppStore.decode(
            """{"apps": [
                {"host": "$host"},
                {"host": "$host", "link": "kith://add?ticket=t", "name": "Notes", "added": 1,
                 "manifest": {"startUrl": 7, "name": "M"},
                 "backends": [{"host": "b.$host"}, {"host": "c.$host", "link": "l", "added": 2}]}
            ]}""",
        )
        assertEquals(1, apps.size)
        assertEquals(listOf("c.$host"), apps[0].backends.map { it.host })
        assertEquals("M", apps[0].manifest?.name)
        assertEquals(emptyList<SavedApp>(), AppStore.decode("not json"))
    }

    @Test
    fun version1NamesAreTheUsersUnlessDefault() {
        val base = """"host": "$host", "link": "kith://add?ticket=t", "added": 1"""
        assertTrue(app("""{$base, "name": "Mine"}""")[0].named)
        assertFalse(app("""{$base, "name": "${defaultName(id)}"}""")[0].named)
    }

    @Test
    fun cachedManifestsAreCheckedAgain() {
        val saved = app(
            """{"host": "$host", "link": "l", "name": "n", "added": 1,
                "manifest": {"startUrl": "https://evil.example/", "icon": {"src": "https://$host/i.png", "file": "../../x"}}}""",
        )[0]
        assertEquals(null, saved.manifest?.startUrl)
        assertEquals("https://$host/i.png", saved.manifest?.icon?.src)
        assertEquals(null, saved.manifest?.icon?.file)
    }

    @Test
    fun signedAndLocal() {
        val iroh = SavedApp(host, "kith://add?ticket=t", "n", 1)
        val signed = iroh.copy(link = "kith://add?app=$id&src=https%3A%2F%2Fexample.com%2F")
        val local = iroh.copy(link = "kith://add?app=$id")
        assertEquals(listOf(false, true, true), listOf(iroh, signed, local).map { it.signed })
        assertEquals(listOf(false, false, true), listOf(iroh, signed, local).map { it.local })
        assertEquals("ph7s-e93c", iroh.fingerprint)
        assertEquals("Server 5a77-6cac", SavedBackend("5a776caca08f.$host", "l", null, 1).label)
    }
}
