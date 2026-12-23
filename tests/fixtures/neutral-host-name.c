/* Names every computer `workstation` to the programs of a native evidence
 * session, whose pictures get published: the app shows this machine's name, in
 * its details panel among other places, and has nothing to set it with.
 *
 * An agent converting from a terminal to a chat refuses to while LD_PRELOAD
 * is set, as a setting it can't carry over. So the app, its command and its
 * daemon drop the variable as they start, and what they start has neither the
 * variable nor the name. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdlib.h>
#include <string.h>

static const char name[] = "workstation";

int gethostname(char *buffer, size_t length)
{
    if (length < sizeof name) {
        errno = ENAMETOOLONG;
        return -1;
    }
    memcpy(buffer, name, sizeof name);
    return 0;
}

__attribute__((constructor)) static void end_here(void)
{
    if (strncmp(program_invocation_short_name, "cagents", 7) == 0)
        unsetenv("LD_PRELOAD");
}
