/* Signed, disposable readiness peer. It opens an ephemeral socket solely to
 * verify that shutdown reaps the dedicated process group. */
#include <assert.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

extern char **environ;

int main(int argc, char **argv) {
    assert(argc >= 4);
    const int claude = strcmp(argv[2], "--preview-claude") == 0;
    assert(argc == (claude ? 6 : 4));
    FILE *trace = fopen("argv", "w");
    assert(trace);
    for (int i = 0; i < argc; ++i) fprintf(trace, "%s\n", argv[i]);
    fclose(trace);
    trace = fopen("env", "w");
    assert(trace);
    for (char **variable = environ; *variable; ++variable) fprintf(trace, "%s\n", *variable);
    fclose(trace);

    int listener = socket(AF_INET, SOCK_STREAM, 0);
    assert(listener >= 0);
    struct sockaddr_in address = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    assert(bind(listener, (struct sockaddr *)&address, sizeof(address)) == 0);
    assert(listen(listener, 1) == 0);
    socklen_t length = sizeof(address);
    assert(getsockname(listener, (struct sockaddr *)&address, &length) == 0);
    unsigned port = ntohs(address.sin_port);

    char token[4096];
    const char *uid = "10000000-0000-4000-8000-000000000001";
    if (claude) {
        char line[8192];
        assert(fgets(line, sizeof(line), stdin));
        trace = fopen("received-tools", "w");
        assert(trace);
        fputs(strstr(line, "fixture-tool-marker") ? "yes" : "no", trace);
        fclose(trace);
        char directory[4096];
        snprintf(directory, sizeof(directory), "%s/agents", argv[3]);
        assert(mkdir(directory, 0700) == 0);
        snprintf(directory, sizeof(directory), "%s/agents/%s", argv[3], uid);
        assert(mkdir(directory, 0700) == 0);
        snprintf(directory, sizeof(directory), "%s/agents/%s/service", argv[3], uid);
        assert(mkdir(directory, 0700) == 0);
        snprintf(token, sizeof(token), "%s/agents/%s/service/token", argv[3], uid);
    } else {
        assert(mkdir("agent", 0700) == 0);
        snprintf(token, sizeof(token), "%s/agent/token", argv[3]);
    }
    umask(0077);
    FILE *credential = fopen(token, "w");
    assert(credential);
    fputs("fixture-token", credential);
    fclose(credential);

    if (!claude) {
        pid_t child = fork();
        assert(child >= 0);
        if (child == 0) {
            for (;;) pause();
        }
        trace = fopen("descendant", "w");
        assert(trace);
        fprintf(trace, "%d", child);
        fclose(trace);
    }
    if (claude) {
        printf("{\"addr\":\"127.0.0.1:%u\",\"workspace_uid\":\"%s\",\"token_file\":\"%s\"}\n", port, uid, token);
    } else {
        printf("127.0.0.1:%u\n", port);
    }
    fflush(stdout);
    while (getchar() != EOF) {}
    return 0;
}
