package dev.cagents.mobile.client

/**
 * Moments, in Unix milliseconds, in the words the desktop has for them, as
 * the phone's own clock and zone show them at [now].
 */
class LocalClock(
    val now: Long,
    /** Whether the phone writes 18:00 rather than 6:00 PM. */
    private val hours24: Boolean = true,
    /** How far the phone's zone is ahead of UTC at a moment, in milliseconds. */
    private val offsetAt: (Long) -> Int,
) {
    /** Whether [at] has come. */
    fun passed(at: Long): Boolean = at <= now

    /** [at] on its own, as after "until": its time today, a day within the week and its time, else its date. */
    fun moment(at: Long): String {
        val day = dayOf(at)
        return when {
            day == dayOf(now) -> time(at)
            at - now in -WEEKDAY_MS..WEEKDAY_MS -> "${weekday(day)} ${time(at)}"
            else -> Date.of(day).let { "${MONTHS[it.month - 1]} ${it.day}" }
        }
    }

    /** [at] inside a sentence: "today at 18:00", "tomorrow at 08:30", "on Fri at 16:00" or "on Mon Dec 7 at 16:00". */
    fun inSentence(at: Long): String {
        val day = dayOf(at)
        val today = dayOf(now)
        val named = when (day - today) {
            0L -> "today"
            1L -> "tomorrow"
            -1L -> "yesterday"
            // Past the coming week, a bare weekday could name either side of it.
            in 2L..6L -> "on ${weekday(day)}"
            else -> {
                val date = Date.of(day)
                val year = if (date.year == Date.of(today).year) "" else ", ${date.year}"
                "on ${weekday(day)} ${MONTHS[date.month - 1]} ${date.day}$year"
            }
        }
        return "$named at ${time(at)}"
    }

    /** How long until [at]: "3d 4h", "2h 05m", "14m" or "<1m". */
    fun remaining(at: Long): String {
        val minutes = (at - now).coerceAtLeast(0) / MINUTE_MS
        val days = minutes / (24 * 60)
        val hours = minutes / 60 % 24
        return when {
            days > 0 && hours > 0 -> "${days}d ${hours}h"
            days > 0 -> "${days}d"
            hours > 0 -> "${hours}h ${padded(minutes % 60)}m"
            minutes > 0 -> "${minutes}m"
            else -> "<1m"
        }
    }

    private fun local(at: Long): Long = at + offsetAt(at)

    /** The phone's day [at] falls on, counted from 1 January 1970. */
    private fun dayOf(at: Long): Long = local(at).floorDiv(DAY_MS)

    private fun time(at: Long): String {
        val minutes = local(at).mod(DAY_MS) / MINUTE_MS
        val hour = minutes / 60
        val minute = padded(minutes % 60)
        if (hours24) return "${padded(hour)}:$minute"
        return "${if (hour % 12 == 0L) 12 else hour % 12}:$minute ${if (hour < 12) "AM" else "PM"}"
    }

    private fun weekday(day: Long): String = WEEKDAYS[(day + THURSDAY).mod(7)]

    private fun padded(number: Long): String = number.toString().padStart(2, '0')

    private class Date(val year: Long, val month: Int, val day: Int) {
        companion object {
            /** The Gregorian date [days] after 1 January 1970, counting years from March so a leap day ends one. */
            fun of(days: Long): Date {
                val shifted = days + 719_468
                val era = shifted.floorDiv(146_097L)
                val dayOfEra = shifted.mod(146_097L)
                val yearOfEra = (dayOfEra - dayOfEra / 1_460 + dayOfEra / 36_524 - dayOfEra / 146_096) / 365
                val dayOfYear = dayOfEra - (365 * yearOfEra + yearOfEra / 4 - yearOfEra / 100)
                val fromMarch = (5 * dayOfYear + 2) / 153
                val month = if (fromMarch < 10) fromMarch + 3 else fromMarch - 9
                return Date(
                    year = era * 400 + yearOfEra + if (month <= 2) 1 else 0,
                    month = month.toInt(),
                    day = (dayOfYear - (153 * fromMarch + 2) / 5 + 1).toInt(),
                )
            }
        }
    }

    private companion object {
        const val MINUTE_MS = 60_000L
        const val DAY_MS = 24 * 60 * MINUTE_MS

        /** Closer than this, a weekday names only one day. */
        const val WEEKDAY_MS = 6 * DAY_MS - 1

        /** 1 January 1970, from Sunday. */
        const val THURSDAY = 4L
        val WEEKDAYS = listOf("Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat")
        val MONTHS = listOf("Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec")
    }
}
