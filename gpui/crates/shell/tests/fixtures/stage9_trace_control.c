// Invoke the actual libc entry points through the same dylib as the shell tests.
#include <copyfile.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/clonefile.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "vfork") == 0) {
        pid_t pid = vfork();
        if (pid == 0) {
            execl("/bin/sleep", "sleep", "2", (char *)NULL);
            _exit(127);
        }
        if (pid < 0) return 1;
        puts("ready");
        fflush(stdout);
        int status;
        return waitpid(pid, &status, 0) == pid && status == 0 ? 0 : 1;
    }

    int dir = open(".", O_RDONLY);
    int src = open("source", O_CREAT | O_RDWR, 0600);
    int dst = open("descriptor-target", O_CREAT | O_RDWR, 0600);
    int rename_src = open("rename-source", O_CREAT | O_RDWR, 0600);
    int renameat_src = open("renameat-source", O_CREAT | O_RDWR, 0600);
    void (*begin)(void) = dlsym(RTLD_DEFAULT, "stage8_begin_client_trace");
    if (dir < 0 || src < 0 || dst < 0 || rename_src < 0 || renameat_src < 0 || !begin)
        return 1;
    begin();
    if (renamex_np("rename-source", "rename-target", RENAME_EXCL) ||
        renameatx_np(dir, "renameat-source", dir, "renameat-target", RENAME_EXCL) ||
        copyfile("source", "copy-target", NULL, COPYFILE_DATA) ||
        fcopyfile(src, dst, NULL, COPYFILE_DATA) ||
        mkdirat(dir, "directory-target", 0700) ||
        linkat(dir, "source", dir, "hardlink-target", 0) ||
        symlinkat("source", dir, "symlink-target") ||
        ftruncate(dst, 1))
        return 2;
    // The tracer reports attempts even when the scratch volume lacks cloning.
    clonefile("source", "clone-target", 0);
    clonefileat(dir, "source", dir, "cloneat-target", 0);
    fclonefileat(src, dir, "descriptor-clone-target", 0);
    return 0;
}
