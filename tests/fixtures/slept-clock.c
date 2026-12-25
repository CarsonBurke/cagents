/* Has the app of a native evidence session believe the computer slept, which a
 * session shared with others can't do for real.
 *
 * A sleep shows as time on CLOCK_BOOTTIME that CLOCK_MONOTONIC did not count.
 * Preloaded into the app, this adds the whole seconds the file `slept-seconds`
 * in the fixture holds to the first and leaves every other clock alone, so
 * writing a larger number is one more sleep. The app alone hears it: a daemon
 * dates processes by that clock. Timers are the kernel's and don't move. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static char path[PATH_MAX];
static int (*real)(clockid_t, struct timespec *);

__attribute__((constructor)) static void begin(void)
{
    const char *fixture = getenv("CAGENTS_EVIDENCE_FIXTURE");
    if (fixture && strcmp(program_invocation_short_name, "cagents-ui") == 0 &&
        strlen(fixture) + sizeof "/slept-seconds" <= sizeof path)
        snprintf(path, sizeof path, "%s/slept-seconds", fixture);
}

static time_t slept(void)
{
    char text[16] = "";
    int saved = errno, fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        if (read(fd, text, sizeof text - 1) < 0)
            text[0] = 0;
        close(fd);
    }
    errno = saved;
    long seconds = strtol(text, NULL, 10);
    return seconds > 0 ? seconds : 0;
}

int clock_gettime(clockid_t clock, struct timespec *now)
{
    if (!real)
        real = (__typeof__(real))dlsym(RTLD_NEXT, "clock_gettime");
    int result = real(clock, now);
    if (result == 0 && clock == CLOCK_BOOTTIME && path[0])
        now->tv_sec += slept();
    return result;
}
