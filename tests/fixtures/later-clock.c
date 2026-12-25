/* A later wall clock for one program of a fixture, FIXTURE_LATER_SECONDS ahead.
 *
 * A worktree's age counts from its folder's creation, which nothing can set
 * back, so what happens to one a day old is tried by moving the daemon's day
 * on. Preloaded into a daemon, this moves what it reads as the time of day.
 * The monotonic clocks, and so every wait, go on as they were, and files are
 * still dated by the kernel, in real time.
 *
 * The daemon's own helpers inherit it, as their times are compared with the
 * daemon's. Git, gh, shells and providers keep the real time and drop the
 * variable. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <time.h>

static time_t ahead;

__attribute__((constructor)) static void begin(void)
{
    const char *seconds = getenv("FIXTURE_LATER_SECONDS");
    if (strncmp(program_invocation_short_name, "cagents", 7) != 0)
        unsetenv("LD_PRELOAD");
    else if (seconds)
        ahead = strtol(seconds, NULL, 10);
}

int clock_gettime(clockid_t clock, struct timespec *now)
{
    static int (*real)(clockid_t, struct timespec *);
    /* The C library's own reads the time without entering the kernel, and
     * the daemon asks often. */
    int (*next)(clockid_t, struct timespec *) = __atomic_load_n(&real, __ATOMIC_RELAXED);
    if (!next) {
        next = (__typeof__(next))dlsym(RTLD_NEXT, "clock_gettime");
        __atomic_store_n(&real, next, __ATOMIC_RELAXED);
    }
    int result = next(clock, now);
    if (result == 0 && (clock == CLOCK_REALTIME || clock == CLOCK_REALTIME_COARSE))
        now->tv_sec += ahead;
    return result;
}

int gettimeofday(struct timeval *restrict now, void *restrict zone)
{
    /* Obsolete, and nothing sets it. */
    if (zone)
        memset(zone, 0, sizeof(struct timezone));
    struct timespec precise;
    if (clock_gettime(CLOCK_REALTIME, &precise) != 0)
        return -1;
    now->tv_sec = precise.tv_sec;
    now->tv_usec = precise.tv_nsec / 1000;
    return 0;
}

time_t time(time_t *result)
{
    struct timespec now;
    /* Coarse, as the C library's is: it never runs ahead of a file's time. */
    if (clock_gettime(CLOCK_REALTIME_COARSE, &now) != 0)
        return -1;
    if (result)
        *result = now.tv_sec;
    return now.tv_sec;
}
