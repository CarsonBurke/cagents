/* Has a daemon believe it is HOURS later than it is, so that the worktrees a
 * fixture just made count as old ones: the time they were made can't be set.
 *
 * Preloaded into a fixture's processes, this moves the wall clock of
 * `cagentsd` alone. Git and the command go on dating what they write by the
 * real time, and so do the other clocks and the kernel's timers. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <string.h>
#include <time.h>

static time_t later;
static int (*real)(clockid_t, struct timespec *);

__attribute__((constructor)) static void begin(void)
{
    if (strcmp(program_invocation_short_name, "cagentsd") == 0)
        later = (time_t)HOURS * 60 * 60;
}

int clock_gettime(clockid_t clock, struct timespec *now)
{
    if (!real)
        real = (__typeof__(real))dlsym(RTLD_NEXT, "clock_gettime");
    int result = real(clock, now);
    if (result == 0 && clock == CLOCK_REALTIME)
        now->tv_sec += later;
    return result;
}
