/* A disk that is full, or that answers nobody, for one program of a fixture.
 *
 * Preloaded into a daemon, it reads $HOME/.cagents-fixture-storage at every
 * write below the fixture's directory (the parent of $HOME):
 *
 *   full     a write, and making a file or directory, fails with ENOSPC, as on
 *            a file system that never writes in place
 *   stalled  it waits, and so does a sync, until the file says otherwise
 *
 * Without the file, or with any other word in it, everything works. Reads and
 * removals always do, as they mostly would. The helpers it starts inherit it,
 * the agents they run don't. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

static char marker[PATH_MAX], root[PATH_MAX];
static size_t root_length;

#define REAL(name) ((__typeof__(&name))dlsym(RTLD_NEXT, #name))

__attribute__((constructor)) static void begin(void)
{
    const char *home = getenv("HOME");
    if (home && strlen(home) < sizeof root - 40) {
        snprintf(marker, sizeof marker, "%s/.cagents-fixture-storage", home);
        strcpy(root, home);
        char *end = strrchr(root, '/');
        if (end && end != root) {
            end[1] = 0;
            root_length = strlen(root);
        }
    }
    if (strncmp(program_invocation_short_name, "cagents", 7) != 0)
        unsetenv("LD_PRELOAD");
}

static char state(void)
{
    char word = 0;
    int saved = errno, fd = REAL(open)(marker, O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        if (read(fd, &word, 1) != 1)
            word = 0;
        close(fd);
    }
    errno = saved;
    return word;
}

/* 0 once the operation may go on, else -1 with errno set. */
static int gate(int sync)
{
    for (;;) {
        char now = state();
        if (now == 's') {
            nanosleep(&(struct timespec){0, 100000000}, NULL);
        } else if (now == 'f' && !sync) {
            errno = ENOSPC;
            return -1;
        } else {
            return 0;
        }
    }
}

static int on_disk(int fd)
{
    char link[64], path[PATH_MAX];
    struct stat about;
    int saved = errno, ours = 0;
    if (root_length && fstat(fd, &about) == 0 && S_ISREG(about.st_mode)) {
        snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
        ssize_t length = readlink(link, path, sizeof path - 1);
        ours = length > (ssize_t)root_length && memcmp(path, root, root_length) == 0;
    }
    errno = saved;
    return ours;
}

static int makes(int at, const char *path)
{
    if (!root_length)
        return 0;
    struct stat about;
    int saved = errno, ours = 0;
    if (path[0] == '/') {
        ours = strncmp(path, root, root_length) == 0;
    } else if (at != AT_FDCWD) {
        char link[64], whole[PATH_MAX];
        snprintf(link, sizeof link, "/proc/self/fd/%d", at);
        ssize_t length = readlink(link, whole, sizeof whole - 1);
        ours = length > (ssize_t)root_length && memcmp(whole, root, root_length) == 0;
    }
    ours = ours && fstatat(at, path, &about, AT_SYMLINK_NOFOLLOW) != 0;
    errno = saved;
    return ours;
}

#define GATED(type, name, params, args, fd, sync)      \
    type name params                                   \
    {                                                  \
        if (on_disk(fd) && gate(sync) != 0)            \
            return -1;                                 \
        return REAL(name) args;                        \
    }

GATED(ssize_t, write, (int fd, const void *b, size_t n), (fd, b, n), fd, 0)
GATED(ssize_t, pwrite, (int fd, const void *b, size_t n, off_t o), (fd, b, n, o), fd, 0)
GATED(ssize_t, pwrite64, (int fd, const void *b, size_t n, off64_t o), (fd, b, n, o), fd, 0)
GATED(ssize_t, writev, (int fd, const struct iovec *v, int n), (fd, v, n), fd, 0)
GATED(int, fsync, (int fd), (fd), fd, 1)
GATED(int, fdatasync, (int fd), (fd), fd, 1)

int posix_fallocate(int fd, off_t offset, off_t length)
{
    if (on_disk(fd) && gate(0) != 0)
        return errno;
    return REAL(posix_fallocate)(fd, offset, length);
}

#define OPENS(name, params, args, at)                                    \
    int name params                                                      \
    {                                                                    \
        mode_t mode = 0;                                                 \
        if (flags & (O_CREAT | O_TMPFILE)) {                             \
            va_list more;                                                \
            va_start(more, flags);                                       \
            mode = va_arg(more, mode_t);                                 \
            va_end(more);                                                \
            if ((flags & O_CREAT) && makes(at, path) && gate(0) != 0)    \
                return -1;                                               \
        }                                                                \
        return REAL(name) args;                                          \
    }

OPENS(open, (const char *path, int flags, ...), (path, flags, mode), AT_FDCWD)
OPENS(open64, (const char *path, int flags, ...), (path, flags, mode), AT_FDCWD)
OPENS(openat, (int at, const char *path, int flags, ...), (at, path, flags, mode), at)
OPENS(openat64, (int at, const char *path, int flags, ...), (at, path, flags, mode), at)

int mkdirat(int at, const char *path, mode_t mode)
{
    if (makes(at, path) && gate(0) != 0)
        return -1;
    return REAL(mkdirat)(at, path, mode);
}

int mkdir(const char *path, mode_t mode)
{
    if (makes(AT_FDCWD, path) && gate(0) != 0)
        return -1;
    return REAL(mkdir)(path, mode);
}
