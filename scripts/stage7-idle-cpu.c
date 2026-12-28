// macOS gate-machine sampler for two already running, isolated bench builds.
#include <errno.h>
#include <inttypes.h>
#include <libproc.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <time.h>

static pid_t parse_pid(const char *argument) {
    char *end;
    errno = 0;
    long value = strtol(argument, &end, 10);
    if (errno || end == argument || *end || value <= 1 || value > INT_MAX) {
        fprintf(stderr, "Invalid bench PID: %s\n", argument);
        exit(2);
    }
    return (pid_t)value;
}

static struct rusage_info_v2 sample(const char *root, pid_t pid) {
    char executable[PROC_PIDPATHINFO_MAXSIZE], canonical[PATH_MAX];
    size_t length = strlen(root);
    if (proc_pidpath(pid, executable, sizeof(executable)) <= 0 ||
        !realpath(executable, canonical) || strncmp(canonical, root, length) != 0 ||
        canonical[length] != '/') {
        fprintf(stderr, "Bench PID %d must run a binary under the bench root\n", pid);
        exit(2);
    }
    struct rusage_info_v2 usage;
    if (proc_pid_rusage(pid, RUSAGE_INFO_V2, (rusage_info_t *)&usage) != 0) {
        perror("proc_pid_rusage");
        exit(2);
    }
    return usage;
}

static uint64_t cpu_delta(struct rusage_info_v2 before, struct rusage_info_v2 after) {
    if (before.ri_proc_start_abstime != after.ri_proc_start_abstime ||
        before.ri_user_time > after.ri_user_time || before.ri_system_time > after.ri_system_time) {
        fprintf(stderr, "A bench process changed during the idle window\n");
        exit(2);
    }
    return (after.ri_user_time - before.ri_user_time) +
           (after.ri_system_time - before.ri_system_time);
}

int main(int argc, char **argv) {
    if (argc != 4) {
        fprintf(stderr, "usage: %s BENCH_ROOT AGENT_PID GPUI_PID\n", argv[0]);
        return 2;
    }
    char root[PATH_MAX];
    if (!realpath(argv[1], root) || root[1] == '\0') {
        fprintf(stderr, "Expected a dedicated bench root\n");
        return 2;
    }
    pid_t agent = parse_pid(argv[2]);
    pid_t app = parse_pid(argv[3]);
    if (agent == app) {
        fprintf(stderr, "Expected distinct agent and GPUI processes\n");
        return 2;
    }
    struct rusage_info_v2 a0 = sample(root, agent);
    struct rusage_info_v2 g0 = sample(root, app);
    struct timespec remaining = { .tv_sec = 120, .tv_nsec = 0 };
    while (nanosleep(&remaining, &remaining) == -1) {
        if (errno != EINTR) {
            perror("nanosleep");
            return 2;
        }
    }
    struct rusage_info_v2 a1 = sample(root, agent);
    struct rusage_info_v2 g1 = sample(root, app);
    uint64_t a = cpu_delta(a0, a1);
    uint64_t g = cpu_delta(g0, g1);
    fprintf(stderr, "120 s idle: agent=%" PRIu64 " ns, GPUI=%" PRIu64 " ns\n", a, g);
    printf("%" PRIu64 "\n", a + g);
    return 0;
}
