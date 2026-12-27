#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "launchd-plist") == 0) {
        execl("/bin/cat", "cat", CANDIDATE_PLIST, (char *)NULL);
        return 66;
    }
    if (argc > 1 && strcmp(argv[1], "selfcheck") == 0 && FAIL_SELFCHECK) {
        return 65;
    }
    if (argc > 1 && strcmp(argv[1], "serve") == 0) {
        FILE *marker = fopen(STARTED_FILE, "a");
        if (!marker)
            return 66;
        fprintf(marker, "%ld\n", (long)getpid());
        if (fclose(marker) != 0)
            return 66;
        if (FAIL_DURING_START)
            return 73;
        for (;;)
            pause();
    }
    if (setenv("HOME", FIXTURE_HOME, 1) != 0 ||
        setenv("TMPDIR", FIXTURE_HOME, 1) != 0)
        return 66;
    execv(CURRENT_AGENT, argv);
    return 66;
}
