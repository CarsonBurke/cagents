/*
 * Offline interactive Antigravity CLI (`agy`) for terminal panes.
 *
 * native-evidence --acp compiles this as the fixture's bin/agy. agy is a
 * native executable that cagents recognizes by its name, so its terminal form
 * has to be one too: a script would run as its interpreter. Every launch that
 * is not an interactive terminal session (`agy acp`, `--version`, `--print`
 * and the rest) goes on to the offline ACP agent, bin/agy-acp, unchanged.
 *
 * As agy does, it holds an exclusive lock on
 * ~/.gemini/antigravity-cli/presence/ID.lock for the conversation it is in,
 * beside conversations/ID.db, and never contacts a model:
 *
 *   agy                    starts with no conversation; the first message
 *                          starts one
 *   agy --conversation ID  (or --resume/-r ID) continues ID at once
 *   /clear                 moves to a new conversation at once
 *   /release               lets go of its conversation but keeps running, as
 *                          an agent on its way out briefly does
 *   /exit, Ctrl+D          exits
 *
 * Like an agent that delegates, each message also starts subagent
 * conversations (FAKE_AGY_SUBAGENTS of them, 3 unless set) whose databases,
 * with their -wal and -shm files, stay open read-write for the rest of the
 * run, as agy keeps them. A subagent never takes a presence lock, so the lock
 * alone tells which conversation the terminal is in.
 *
 * Each message and an invented reply join the conversation as the ACP agent
 * saves it (acp/agy/sessions/ID.jsonl), so a native chat opened on it shows
 * them, and as agy logs its steps
 * (~/.gemini/antigravity-cli/brain/ID/.system_generated/logs/transcript.jsonl),
 * which `cagents transcript` reads.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static char fixture[PATH_MAX];

/* The shared fixture-home guard (tests/fixtures/lib/fixture-home.sh), in C:
 * refuses, before any write, a path outside a marked fixture root. */
static void require_fixture_home(const char *variable, const char *value)
{
    char resolved[PATH_MAX], ancestor[PATH_MAX], marker[PATH_MAX];
    const char *path = value ? realpath(value, resolved) : NULL;
    if (path) {
        snprintf(ancestor, sizeof ancestor, "%s", path);
        for (;;) {
            int count = snprintf(marker, sizeof marker, "%s/.cagents-fixture-root", ancestor);
            struct stat metadata;
            if (count > 0 && (size_t)count < sizeof marker && !lstat(marker, &metadata)
                && S_ISREG(metadata.st_mode))
                return;
            char *slash = strrchr(ancestor, '/');
            if (!slash || (slash == ancestor && ancestor[1] == 0))
                break;
            if (slash == ancestor)
                ancestor[1] = 0;
            else
                *slash = 0;
        }
    } else {
        path = value ? value : "<unset>";
    }
    char display[PATH_MAX];
    snprintf(display, sizeof display, "%s", path);
    for (char *c = display; *c; c++)
        if (*c == '\n' || *c == '\r')
            *c = '?';
    fprintf(stderr, "fixture-home: refusing %s=%s: not inside a marked fixture home\n", variable, display);
    exit(1);
}
static char data[PATH_MAX];
static char conversation[64];
static int presence = -1;

static void mkdirs(const char *path)
{
    char partial[PATH_MAX];
    snprintf(partial, sizeof partial, "%s", path);
    for (char *slash = partial + 1; *slash; slash++) {
        if (*slash == '/') {
            *slash = 0;
            mkdir(partial, 0700);
            *slash = '/';
        }
    }
    mkdir(partial, 0700);
}

static void new_id(char *id)
{
    FILE *random = fopen("/proc/sys/kernel/random/uuid", "r");
    if (!random || !fgets(id, 64, random)) {
        perror("agy fixture: uuid");
        exit(1);
    }
    fclose(random);
    id[strcspn(id, "\n")] = 0;
}

static void save(const char *kind, const char *text);

/* agy's conversation IDs are lowercase UUIDs; anything else would reach the
 * file paths below. */
static int valid_id(const char *id)
{
    if (strlen(id) != 36)
        return 0;
    for (int i = 0; i < 36; i++) {
        char c = id[i];
        if (i == 8 || i == 13 || i == 18 || i == 23 ? c != '-'
                                                     : !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')))
            return 0;
    }
    return 1;
}

/* Opens, and keeps open for the rest of the run, the database files of a new
 * subagent conversation, which takes no presence lock. */
static void start_subagent(void)
{
    char id[64], path[PATH_MAX];
    new_id(id);
    static const char *suffixes[] = {"", "-wal", "-shm"};
    for (int i = 0; i < 3; i++) {
        snprintf(path, sizeof path, "%s/conversations/%s.db%s", data, id, suffixes[i]);
        if (open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0600) < 0) {
            perror("agy fixture: subagent conversation");
            exit(1);
        }
    }
}

/* Moves to conversation `id`, holding its lock and keeping its database. */
static void enter(const char *id)
{
    char path[PATH_MAX];
    if (!valid_id(id)) {
        fprintf(stderr, "agy fixture: %s is not a conversation ID\n", id);
        exit(2);
    }
    if (presence >= 0)
        close(presence);
    snprintf(conversation, sizeof conversation, "%s", id);
    snprintf(path, sizeof path, "%s/conversations", data);
    mkdirs(path);
    snprintf(path, sizeof path, "%s/conversations/%s.db", data, id);
    close(open(path, O_WRONLY | O_CREAT | O_CLOEXEC, 0600));
    snprintf(path, sizeof path, "%s/presence", data);
    mkdirs(path);
    snprintf(path, sizeof path, "%s/presence/%s.lock", data, id);
    presence = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    if (presence < 0 || flock(presence, LOCK_EX | LOCK_NB) != 0) {
        fprintf(stderr, "agy fixture: conversation %s is open elsewhere\n", id);
        exit(1);
    }
    /* Saved from the start, as agy saves it, so a native chat can open it. */
    save(NULL, NULL);
}

static void json_text(FILE *out, const char *text)
{
    for (const unsigned char *c = (const unsigned char *)text; *c; c++) {
        if (*c == '"' || *c == '\\')
            fprintf(out, "\\%c", *c);
        else if (*c < 0x20)
            fprintf(out, "\\u%04x", *c);
        else
            fputc(*c, out);
    }
}

static void save(const char *kind, const char *text)
{
    char path[PATH_MAX];
    snprintf(path, sizeof path, "%s/acp/agy/sessions", fixture);
    mkdirs(path);
    snprintf(path, sizeof path, "%s/acp/agy/sessions/%s.jsonl", fixture, conversation);
    FILE *saved = fopen(path, "a");
    if (!saved)
        return;
    if (!kind) {
        fclose(saved);
        return;
    }
    fprintf(saved, "{\"sessionUpdate\": \"%s\", \"content\": {\"type\": \"text\", \"text\": \"", kind);
    json_text(saved, text);
    fprintf(saved, "\"}}\n");
    fclose(saved);
}

/* Appends a finished step to the conversation's log, numbered after the
 * steps it already holds, as agy does. A person's message is wrapped as agy
 * wraps it. */
static void log_step(int person, const char *text)
{
    char path[PATH_MAX];
    snprintf(path, sizeof path, "%s/brain/%s/.system_generated/logs", data, conversation);
    mkdirs(path);
    strncat(path, "/transcript.jsonl", sizeof path - strlen(path) - 1);
    int steps = 0;
    FILE *log = fopen(path, "r");
    if (log) {
        for (int c; (c = fgetc(log)) != EOF;)
            steps += c == '\n';
        fclose(log);
    }
    if (!(log = fopen(path, "a")))
        return;
    fprintf(log, "{\"step_index\": %d, \"source\": \"%s\", \"type\": \"%s\", \"status\": \"DONE\", \"content\": \"%s",
            steps, person ? "USER_EXPLICIT" : "MODEL", person ? "USER_INPUT" : "PLANNER_RESPONSE",
            person ? "<USER_REQUEST>" : "");
    json_text(log, text);
    fprintf(log, "%s\"}\n", person ? "</USER_REQUEST>" : "");
    fclose(log);
}

/* Run exactly the hook the bundled plugin installs in this fixture. */
static void mailbox_hook(const char *command, const char *event, const char *reason)
{
    require_fixture_home("agy mailbox hook", command);
    int input[2];
    if (pipe(input) != 0)
        exit(1);
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        close(input[1]);
        if (dup2(input[0], STDIN_FILENO) < 0)
            _exit(1);
        close(input[0]);
        execl(command, command, event, (char *)NULL);
        _exit(1);
    }
    if (child < 0)
        exit(1);
    close(input[0]);
    FILE *body = fdopen(input[1], "w");
    if (!body)
        exit(1);
    fprintf(body, "{\"conversationId\":\"%s\",\"terminationReason\":\"%s\"}\n",
            conversation, reason);
    fclose(body);
    int status;
    while (waitpid(child, &status, 0) < 0) {
        if (errno != EINTR)
            exit(1);
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0)
        exit(1);
}

static int interactive(int argc, char **argv)
{
    if (!isatty(STDIN_FILENO))
        return 0;
    for (int i = 1; i < argc; i++) {
        const char *a = argv[i];
        if (!strcmp(a, "--conversation") || !strcmp(a, "--resume") || !strcmp(a, "-r")
            || !strcmp(a, "--mode") || !strcmp(a, "--settings") || !strcmp(a, "--model")
            || !strcmp(a, "--effort")) {
            i++;
            continue;
        }
        if (strcmp(a, "--dangerously-skip-permissions") && strcmp(a, "--sandbox"))
            return 0;
    }
    return 1;
}

int main(int argc, char **argv)
{
    char self[PATH_MAX];
    ssize_t length = readlink("/proc/self/exe", self, sizeof self - 1);
    if (length <= 0)
        return 1;
    self[length] = 0;
    *strrchr(self, '/') = 0; /* bin */
    snprintf(fixture, sizeof fixture, "%s", self);
    *strrchr(fixture, '/') = 0;
    /* Checked before anything else: agy-acp, too, writes inside the fixture. */
    const char *home = getenv("HOME");
    require_fixture_home("HOME", home);
    require_fixture_home("agy fixture root", fixture);
    if (!interactive(argc, argv)) {
        char acp[PATH_MAX];
        snprintf(acp, sizeof acp, "%s/agy-acp", self);
        char **forwarded = calloc(argc + 2, sizeof *forwarded);
        forwarded[0] = "sh";
        forwarded[1] = acp;
        for (int i = 1; i < argc; i++)
            forwarded[i + 1] = argv[i];
        execv("/bin/sh", forwarded);
        perror("agy fixture: agy-acp");
        return 127;
    }
    snprintf(data, sizeof data, "%s/.gemini/antigravity-cli", home);
    const char *requested = getenv("FAKE_AGY_SUBAGENTS");
    int subagents = requested && *requested ? atoi(requested) : 3;
    /* agy's runtime lifts its open-file limit to the hard one, so hundreds of
     * subagent conversations stay open as they do there. */
    struct rlimit files;
    if (!getrlimit(RLIMIT_NOFILE, &files)) {
        files.rlim_cur = files.rlim_max;
        setrlimit(RLIMIT_NOFILE, &files);
    }
    for (int i = 1; i + 1 < argc; i++)
        if (!strcmp(argv[i], "--conversation") || !strcmp(argv[i], "--resume")
            || !strcmp(argv[i], "-r"))
            enter(argv[i + 1]);
    char hook[PATH_MAX];
    snprintf(hook, sizeof hook, "%s/.gemini/config/plugins/cagents/deliver", home);
    printf("Antigravity CLI (fixture)\n");
    char *line = NULL;
    size_t capacity = 0;
    for (;;) {
        printf("> ");
        fflush(stdout);
        ssize_t read = getline(&line, &capacity, stdin);
        if (read < 0)
            break;
        line[strcspn(line, "\r\n")] = 0;
        if (!*line)
            continue;
        if (!strcmp(line, "/exit"))
            break;
        char id[64];
        if (!strcmp(line, "/clear")) {
            new_id(id);
            enter(id);
            printf("Started a new conversation.\n");
            continue;
        }
        if (!strcmp(line, "/release")) {
            if (presence >= 0)
                close(presence);
            presence = -1;
            printf("Released the conversation.\n");
            continue;
        }
        if (presence < 0) {
            new_id(id);
            enter(id);
        }
        if (!strcmp(line, "/mailbox-work") && access(hook, X_OK) == 0) {
            mailbox_hook(hook, "PreInvocation", "");
            puts("Fixture turn is working.");
            continue;
        }
        if (!strcmp(line, "/mailbox-stop") && access(hook, X_OK) == 0) {
            mailbox_hook(hook, "Stop", "NO_TOOL_CALL");
            puts("Fixture turn finished.");
            continue;
        }
        save("user_message_chunk", line);
        log_step(1, line);
        for (int i = 0; i < subagents; i++)
            start_subagent();
        char reply[256];
        snprintf(reply, sizeof reply, "Fixture reply in conversation %.8s.", conversation);
        save("agent_message_chunk", reply);
        log_step(0, reply);
        printf("  %s\n", reply);
    }
    free(line);
    return 0;
}
