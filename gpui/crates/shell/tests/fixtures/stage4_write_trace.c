// Loaded only into the headless GPUI audit child, never into the agent.
// Record write-intent opens as well as namespace changes. An end-of-phase
// directory diff would miss an unchanged rewrite, failed open or temp file.
#include <copyfile.h>
#include <dlfcn.h>
#include <dirent.h>
#include <CoreServices/CoreServices.h>
#include <errno.h>
#include <execinfo.h>
#include <fcntl.h>
#include <limits.h>
#include <netinet/in.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/clonefile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

#define INTERPOSE(replacement, original)                                      \
    __attribute__((used, section("__DATA,__interpose")))                       \
    static const struct { const void *new, *old; } hook_##replacement = {     \
        (const void *)replacement, (const void *)original                     \
    }

static const char *const root_vars[] = {
    "GITTERM_V6_CONFIG_DIR", "GITTERM_V6_AGENT_CONFIG_DIR", "GITTERM_GPUI_CONFIG_DIR", "HOME",
    "GITTERM_STAGE7_AUDIT_CHECKOUT"
};

static int cold_live(void);
static atomic_bool stage7_down;
static atomic_bool stage8_client;
static _Thread_local bool stage8_activation;

__attribute__((visibility("default"))) void stage8_begin_client_trace(void) {
    atomic_store(&stage8_client, 1);
}

__attribute__((visibility("default"))) void stage8_end_client_trace(void) {
    atomic_store(&stage8_client, 0);
}

// The Stage 7 child enables the traps after stopping its disposable agent.
// The fixture's own startup and teardown must still be able to spawn.
__attribute__((visibility("default"))) void stage7_begin_agent_down_trace(void) {
    atomic_store(&stage7_down, 1);
}

static int trap_effects(void) {
    return cold_live() || atomic_load(&stage7_down);
}

__attribute__((constructor))
static void ready(void) {
    const char marker[] = "stage4-fs-ready\n";
    (void)write(STDERR_FILENO, marker, sizeof(marker) - 1);
    // Trace this process only. Where System Integrity Protection is off
    // (GitHub's runners) system tools such as git would load this and abort.
    unsetenv("DYLD_INSERT_LIBRARIES");
}

static void trace(const char *operation, int dir, const char *path) {
    int saved = errno;
    char absolute[PATH_MAX], parent[PATH_MAX];
    if (!path) return;
    if (path[0] != '/') {
        if (dir == AT_FDCWD ? !getcwd(parent, sizeof(parent)) : fcntl(dir, F_GETPATH, parent) < 0)
            goto done;
        int count = snprintf(absolute, sizeof(absolute), "%s/%s", parent, path);
        if (count < 0 || (size_t)count >= sizeof(absolute))
            goto done;
        path = absolute;
    }
    if (atomic_load(&stage8_client)) {
        char record[PATH_MAX + 64];
        int length = snprintf(record, sizeof(record), "stage8-file\t%s\t%s\n", operation, path);
        if (length < 0 || (size_t)length >= sizeof(record)
            || write(STDERR_FILENO, record, (size_t)length) != length)
            _exit(125);
    }
    for (size_t root_index = 0; root_index < sizeof(root_vars) / sizeof(root_vars[0]); root_index++) {
        if (strcmp(root_vars[root_index], "HOME") == 0 && !trap_effects())
            continue;
        const char *root = getenv(root_vars[root_index]);
        if (!root)
            continue;
        size_t length = strlen(root);
        if (strncmp(path, root, length) != 0 || (path[length] != '/' && path[length] != '\0'))
            continue;
        void *frames[24];
        int count = backtrace(frames, sizeof(frames) / sizeof(frames[0]));
        char record[8192];
        int used = snprintf(record, sizeof(record), "stage4-fs\t%s\t%s\t", operation, path);
        for (int i = 2; i < count && used < (int)sizeof(record) - 256; i++) {
            Dl_info symbol;
            if (dladdr(frames[i], &symbol)) {
                const char *image = strrchr(symbol.dli_fname, '/');
                size_t offset = (char *)frames[i] - (char *)symbol.dli_fbase;
                used += snprintf(record + used, sizeof(record) - (size_t)used,
                                 "%.80s+%zx %.95s; ", image ? image + 1 : symbol.dli_fname,
                                 offset, symbol.dli_sname ? symbol.dli_sname : "?");
            }
        }
        record[used++] = '\n';
        if (write(STDERR_FILENO, record, (size_t)used) != used)
            _exit(125);
        break;
    }
done:
    errno = saved;
}

static int write_open(int flags) {
    return flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC);
}

static void audit_open_intent(int dir, const char *path, int flags) {
    if (write_open(flags)) trace("open", dir, path);
    else if (atomic_load(&stage7_down)) trace("read", dir, path);
}

#define OPEN(replace, original)                                               \
    static int replace(const char *path, int flags, ...) {                     \
        audit_open_intent(AT_FDCWD, path, flags);                              \
        if (!(flags & O_CREAT)) return original(path, flags);                  \
        va_list args;                                                         \
        va_start(args, flags);                                                \
        int mode = va_arg(args, int);                                         \
        va_end(args);                                                         \
        return original(path, flags, mode);                                   \
    }                                                                         \
    INTERPOSE(replace, original)

#define OPENAT(replace, original)                                             \
    static int replace(int dir, const char *path, int flags, ...) {            \
        audit_open_intent(dir, path, flags);                                  \
        if (!(flags & O_CREAT)) return original(dir, path, flags);             \
        va_list args;                                                         \
        va_start(args, flags);                                                \
        int mode = va_arg(args, int);                                         \
        va_end(args);                                                         \
        return original(dir, path, flags, mode);                              \
    }                                                                         \
    INTERPOSE(replace, original)

OPEN(audit_open, open);
OPENAT(audit_openat, openat);
extern int open_nocancel(const char *, int, ...) __asm("_open$NOCANCEL");
extern int openat_nocancel(int, const char *, int, ...) __asm("_openat$NOCANCEL");
OPEN(audit_open_nocancel, open_nocancel);
OPENAT(audit_openat_nocancel, openat_nocancel);

static FILE *audit_fopen(const char *path, const char *mode) {
    if (strpbrk(mode, "wa+")) trace("open", AT_FDCWD, path);
    else if (atomic_load(&stage7_down)) trace("read", AT_FDCWD, path);
    return fopen(path, mode);
}
INTERPOSE(audit_fopen, fopen);

static DIR *audit_opendir(const char *path) {
    if (atomic_load(&stage7_down)) trace("read", AT_FDCWD, path);
    return opendir(path);
}
INTERPOSE(audit_opendir, opendir);

static int audit_rename(const char *src, const char *dst) {
    trace("rename-from", AT_FDCWD, src);
    trace("rename-to", AT_FDCWD, dst);
    return rename(src, dst);
}
INTERPOSE(audit_rename, rename);

static int audit_renameat(int from, const char *src, int to, const char *dst) {
    trace("rename-from", from, src);
    trace("rename-to", to, dst);
    return renameat(from, src, to, dst);
}
INTERPOSE(audit_renameat, renameat);

static int audit_renamex_np(const char *src, const char *dst, unsigned flags) {
    trace("renamex_np-from", AT_FDCWD, src);
    trace("renamex_np-to", AT_FDCWD, dst);
    return renamex_np(src, dst, flags);
}
INTERPOSE(audit_renamex_np, renamex_np);

static int audit_renameatx_np(int from, const char *src, int to, const char *dst,
                             unsigned flags) {
    trace("renameatx_np-from", from, src);
    trace("renameatx_np-to", to, dst);
    return renameatx_np(from, src, to, dst, flags);
}
INTERPOSE(audit_renameatx_np, renameatx_np);

static int audit_clonefile(const char *src, const char *dst, uint32_t flags) {
    trace("clonefile-to", AT_FDCWD, dst);
    return clonefile(src, dst, flags);
}
INTERPOSE(audit_clonefile, clonefile);

static int audit_clonefileat(int from, const char *src, int to, const char *dst,
                             uint32_t flags) {
    trace("clonefileat-to", to, dst);
    return clonefileat(from, src, to, dst, flags);
}
INTERPOSE(audit_clonefileat, clonefileat);

static int audit_fclonefileat(int from, int to, const char *dst, uint32_t flags) {
    trace("fclonefileat-to", to, dst);
    return fclonefileat(from, to, dst, flags);
}
INTERPOSE(audit_fclonefileat, fclonefileat);

static int audit_copyfile(const char *src, const char *dst, copyfile_state_t state,
                          copyfile_flags_t flags) {
    if (!(flags & COPYFILE_CHECK)) {
        trace("copyfile-to", AT_FDCWD, dst);
        if (flags & COPYFILE_MOVE) trace("copyfile-from", AT_FDCWD, src);
    }
    return copyfile(src, dst, state, flags);
}
INTERPOSE(audit_copyfile, copyfile);

static void trace_fd(const char *operation, int fd) {
    int saved = errno;
    char path[PATH_MAX];
    if (fcntl(fd, F_GETPATH, path) == 0) trace(operation, AT_FDCWD, path);
    errno = saved;
}

static int audit_fcopyfile(int from, int to, copyfile_state_t state, copyfile_flags_t flags) {
    if (!(flags & COPYFILE_CHECK)) trace_fd("fcopyfile-to", to);
    return fcopyfile(from, to, state, flags);
}
INTERPOSE(audit_fcopyfile, fcopyfile);

static int audit_unlink(const char *path) {
    // A successful outbox removal after a replay is a deletion, not a write.
    // Failed removals of absent paths carry no evidence of a mutation.
    int result = unlink(path);
    if (result == 0) trace("unlink", AT_FDCWD, path);
    return result;
}
INTERPOSE(audit_unlink, unlink);

static int audit_unlinkat(int dir, const char *path, int flags) {
    int result = unlinkat(dir, path, flags);
    if (result == 0) trace("unlink", dir, path);
    return result;
}
INTERPOSE(audit_unlinkat, unlinkat);

static int audit_truncate(const char *path, off_t length) {
    trace("truncate", AT_FDCWD, path);
    return truncate(path, length);
}
INTERPOSE(audit_truncate, truncate);

static int audit_ftruncate(int fd, off_t length) {
    trace_fd("ftruncate", fd);
    return ftruncate(fd, length);
}
INTERPOSE(audit_ftruncate, ftruncate);

static int audit_mkdir(const char *path, mode_t mode) {
    int result = mkdir(path, mode);
    if (result == 0) trace("mkdir", AT_FDCWD, path);
    return result;
}
INTERPOSE(audit_mkdir, mkdir);

static int audit_mkdirat(int dir, const char *path, mode_t mode) {
    int result = mkdirat(dir, path, mode);
    if (result == 0) trace("mkdirat", dir, path);
    return result;
}
INTERPOSE(audit_mkdirat, mkdirat);

static int audit_link(const char *src, const char *dst) {
    trace("link-to", AT_FDCWD, dst);
    return link(src, dst);
}
INTERPOSE(audit_link, link);

static int audit_linkat(int from, const char *src, int to, const char *dst, int flags) {
    trace("linkat-from", from, src);
    trace("linkat-to", to, dst);
    return linkat(from, src, to, dst, flags);
}
INTERPOSE(audit_linkat, linkat);

static int audit_symlink(const char *target, const char *dst) {
    trace("symlink-to", AT_FDCWD, dst);
    return symlink(target, dst);
}
INTERPOSE(audit_symlink, symlink);

static int audit_symlinkat(const char *target, int dir, const char *dst) {
    trace("symlinkat-to", dir, dst);
    return symlinkat(target, dir, dst);
}
INTERPOSE(audit_symlinkat, symlinkat);

// vfork returns twice on a shared stack. A C interposer returning through its
// own stack frame can corrupt the suspended parent. The shipped sampler and
// Endpoint Security observe the resulting child outside the calling process.

// Trap these attempts in the cold Live child before any socket allocation
// or process launch can escape the fixture.
static int cold_live(void) {
    const char *scenario = getenv("GITTERM_STAGE4_AUDIT_CHILD");
    return scenario && strncmp(scenario, "cold-live", sizeof("cold-live") - 1) == 0;
}

static void effect(const char *kind, const char *detail) {
    char record[PATH_MAX + 64];
    int length = snprintf(record, sizeof(record), "stage4-effect\t%s\t%s\n", kind, detail);
    if (length < 0 || (size_t)length >= sizeof(record)
        || write(STDERR_FILENO, record, (size_t)length) != length)
        _exit(125);
}

static Boolean audit_fsevents_start(FSEventStreamRef stream) {
    if (atomic_load(&stage7_down)) {
        effect("watch", "FSEventStreamStart");
        return false;
    }
    return FSEventStreamStart(stream);
}
INTERPOSE(audit_fsevents_start, FSEventStreamStart);

static int audit_connect(int fd, const struct sockaddr *address, socklen_t length) {
    // The other-Mac fixture uses a distinct, unreachable endpoint. Only the
    // local agent may dial it, including during host failover.
    if (atomic_load(&stage7_down) && address->sa_family == AF_INET &&
        length >= sizeof(struct sockaddr_in) &&
        ((const struct sockaddr_in *)address)->sin_port == htons(1)) {
        effect("connect", "fixture other Mac");
        errno = EPERM;
        return -1;
    }
    return connect(fd, address, length);
}
INTERPOSE(audit_connect, connect);

static int audit_bind(int fd, const struct sockaddr *addr, socklen_t len) {
    if (atomic_load(&stage8_client)) {
        effect("bind", "stage8 socket");
        errno = EPERM;
        return -1;
    }
    if (trap_effects() && (addr->sa_family == AF_INET || addr->sa_family == AF_INET6)) {
        effect("bind", "Internet socket");
        errno = EPERM;
        return -1;
    }
    return bind(fd, addr, len);
}
INTERPOSE(audit_bind, bind);

static int audit_listen(int fd, int backlog) {
    if (trap_effects() || atomic_load(&stage8_client)) {
        effect("listen", "socket");
        errno = EPERM;
        return -1;
    }
    return listen(fd, backlog);
}
INTERPOSE(audit_listen, listen);

#define SPAWN(replace, original)                                               \
    static int replace(pid_t *pid, const char *path,                            \
                       const posix_spawn_file_actions_t *actions,              \
                       const posix_spawnattr_t *attrs,                         \
                       char *const argv[], char *const env[]) {                \
        const char *fake = getenv("GITTERM_STAGE8_FAKE_ACTIVATION");             \
        if (atomic_load(&stage8_client) && fake && strcmp(fake, path) == 0) {   \
            bool nested = stage8_activation;                                   \
            stage8_activation = true;                                          \
            int result = original(pid, path, actions, attrs, argv, env);        \
            stage8_activation = nested;                                        \
            if (!nested && result == 0) effect("activation", path);             \
            return result;                                                     \
        }                                                                      \
        if (trap_effects() || atomic_load(&stage8_client)) {                    \
            effect("spawn", path);                                             \
            return EPERM;                                                      \
        }                                                                      \
        return original(pid, path, actions, attrs, argv, env);                  \
    }                                                                          \
    INTERPOSE(replace, original)

SPAWN(audit_spawn, posix_spawn);
SPAWN(audit_spawnp, posix_spawnp);

static int audit_execve(const char *path, char *const argv[], char *const env[]) {
    if (trap_effects() || atomic_load(&stage8_client)) {
        effect("spawn", path);
        errno = EPERM;
        return -1;
    }
    return execve(path, argv, env);
}
INTERPOSE(audit_execve, execve);

static pid_t audit_fork(void) {
    if (atomic_load(&stage8_client)) {
        effect("spawn", "fork");
        errno = EPERM;
        return -1;
    }
    return fork();
}
INTERPOSE(audit_fork, fork);
