package io.github.colonelpanic8.freefall.data

import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import io.github.colonelpanic8.freefall.auth.SecretStore
import io.github.colonelpanic8.freefall.mcp.DEFAULT_MCP_PORT
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

class FreefallSettingsTest {
    private val context = FakeContext()

    @Test
    fun `custom instructions survive a restart with outer whitespace trimmed`() {
        val settings = FreefallSettings(context)
        assertEquals("", settings.current.customInstructions)

        settings.setCustomInstructions("  \nReply in Spanish.\n\n  1. Open Clock\n")

        assertEquals("Reply in Spanish.\n\n  1. Open Clock", settings.state.value.customInstructions)
        assertEquals("Reply in Spanish.\n\n  1. Open Clock", FreefallSettings(context).current.customInstructions)
    }

    @Test
    fun `blank custom instructions remove the stored value`() {
        val settings = FreefallSettings(context)
        settings.setCustomInstructions("Ask before sending messages.")
        settings.setCustomInstructions(" \n\t ")

        assertEquals("", settings.current.customInstructions)
        assertEquals("", FreefallSettings(context).current.customInstructions)
        assertFalse(context.stored("freefall.settings").contains("custom_instructions"))
    }

    @Test
    fun `mcp server settings persist and enabling LAN generates a bearer token`() {
        val secrets = FakeSecretStore(context)
        val settings = FreefallSettings(context, secrets)
        assertTrue(settings.current.mcpServerEnabled)
        assertEquals(DEFAULT_MCP_PORT, settings.current.mcpServerPort)
        assertFalse(settings.current.mcpAllowLan)
        assertFalse(settings.current.hasMcpToken)

        settings.setMcpServerPort(19876)
        settings.setMcpServerEnabled(false)
        settings.setMcpAllowLan(true)

        val generated = settings.mcpToken()
        assertNotNull(generated)
        assertTrue(generated!!.length >= 32)
        assertTrue(settings.current.hasMcpToken)

        val reloaded = FreefallSettings(context, secrets)
        assertFalse(reloaded.current.mcpServerEnabled)
        assertEquals(19876, reloaded.current.mcpServerPort)
        assertTrue(reloaded.current.mcpAllowLan)
        assertEquals(generated, reloaded.mcpToken())
    }

    private class FakeSecretStore(
        context: Context,
    ) : SecretStore(context) {
        private val map = mutableMapOf<String, String>()

        override fun read(name: String): String? = map[name]

        override fun write(
            name: String,
            value: String,
        ) {
            map[name] = value
        }

        override fun clear(name: String) {
            map.remove(name)
        }
    }

    private class FakeContext : ContextWrapper(null) {
        private val files = mutableMapOf<String, FakePreferences>()

        fun stored(name: String): SharedPreferences = files.getOrPut(name, ::FakePreferences)

        override fun getApplicationContext(): Context = this

        override fun getSharedPreferences(
            name: String,
            mode: Int,
        ): SharedPreferences = stored(name)
    }

    private class FakePreferences : SharedPreferences {
        private val values = mutableMapOf<String, Any?>()

        override fun getAll(): Map<String, *> = values.toMap()

        override fun contains(key: String) = key in values

        override fun getString(
            key: String,
            defValue: String?,
        ) = values[key] as String? ?: defValue

        @Suppress("UNCHECKED_CAST")
        override fun getStringSet(
            key: String,
            defValues: Set<String>?,
        ) = values[key] as Set<String>? ?: defValues

        override fun getInt(
            key: String,
            defValue: Int,
        ) = values[key] as Int? ?: defValue

        override fun getLong(
            key: String,
            defValue: Long,
        ) = values[key] as Long? ?: defValue

        override fun getFloat(
            key: String,
            defValue: Float,
        ) = values[key] as Float? ?: defValue

        override fun getBoolean(
            key: String,
            defValue: Boolean,
        ) = values[key] as Boolean? ?: defValue

        override fun registerOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) = Unit

        override fun unregisterOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) = Unit

        override fun edit(): SharedPreferences.Editor = Editor()

        private inner class Editor : SharedPreferences.Editor {
            private val changes = mutableListOf<() -> Unit>()

            private fun change(block: () -> Unit) = apply { changes += block }

            override fun putString(
                key: String,
                value: String?,
            ) = change { values[key] = value }

            override fun putStringSet(
                key: String,
                values: Set<String>?,
            ) = change { this@FakePreferences.values[key] = values }

            override fun putInt(
                key: String,
                value: Int,
            ) = change { values[key] = value }

            override fun putLong(
                key: String,
                value: Long,
            ) = change { values[key] = value }

            override fun putFloat(
                key: String,
                value: Float,
            ) = change { values[key] = value }

            override fun putBoolean(
                key: String,
                value: Boolean,
            ) = change { values[key] = value }

            override fun remove(key: String) = change { values.remove(key) }

            override fun clear() = change { values.clear() }

            override fun commit(): Boolean {
                changes.forEach { it() }
                changes.clear()
                return true
            }

            override fun apply() {
                commit()
            }
        }
    }
}
