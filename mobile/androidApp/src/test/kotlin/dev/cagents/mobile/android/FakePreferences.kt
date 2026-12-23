package dev.cagents.mobile.android

import android.content.SharedPreferences

/** Preferences kept in memory. */
class FakePreferences : SharedPreferences {
    private val values = HashMap<String, Any>()

    override fun getAll(): Map<String, *> = synchronized(values) { values.toMap() }
    override fun contains(key: String): Boolean = synchronized(values) { key in values }

    private inline fun <reified T> read(key: String, otherwise: T): T = synchronized(values) { values[key] as? T ?: otherwise }

    override fun getString(key: String, defValue: String?): String? = read(key, defValue)
    override fun getStringSet(key: String, defValues: Set<String>?): Set<String>? = read(key, defValues)
    override fun getInt(key: String, defValue: Int): Int = read(key, defValue)
    override fun getLong(key: String, defValue: Long): Long = read(key, defValue)
    override fun getFloat(key: String, defValue: Float): Float = read(key, defValue)
    override fun getBoolean(key: String, defValue: Boolean): Boolean = read(key, defValue)

    override fun registerOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) = Unit
    override fun unregisterOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) = Unit

    override fun edit(): SharedPreferences.Editor = Editing()

    private inner class Editing : SharedPreferences.Editor {
        private var clears = false
        private val changes = LinkedHashMap<String, Any?>()

        private fun put(key: String, value: Any?): SharedPreferences.Editor = apply { changes[key] = value }

        override fun putString(key: String, value: String?) = put(key, value)
        override fun putStringSet(key: String, values: Set<String>?) = put(key, values?.toSet())
        override fun putInt(key: String, value: Int) = put(key, value)
        override fun putLong(key: String, value: Long) = put(key, value)
        override fun putFloat(key: String, value: Float) = put(key, value)
        override fun putBoolean(key: String, value: Boolean) = put(key, value)
        override fun remove(key: String) = put(key, null)
        override fun clear(): SharedPreferences.Editor = apply { clears = true }

        override fun commit(): Boolean {
            synchronized(values) {
                if (clears) values.clear()
                for ((key, value) in changes) if (value == null) values.remove(key) else values[key] = value
            }
            return true
        }

        override fun apply() {
            commit()
        }
    }
}
