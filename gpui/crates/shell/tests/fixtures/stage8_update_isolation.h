// Compile into the Keychain interposer for this rehearsal alone. Keep the
// serving executable and its kernel-mapped identity intact through activation.
#include <errno.h>
#include <pwd.h>

#define SERVICE "com.cree8.gitterm.v6.agent"
#define PLISTS FIXTURE_HOME "/Library/LaunchAgents/"

// The private fixture item's ACL must recognize each signed image. macOS
// otherwise waits for interactive approval when the ad-hoc signature changes.
static OSStatus fixture_update_access(CFMutableDictionaryRef query) {
    const char *paths[] = {
        FIXTURE_HOME "/.local/bin/gitterm-v6-agent",
        FIXTURE_HOME "/candidate-agent",
        FIXTURE_HOME "/next-agent",
    };
    CFMutableArrayRef trusted = CFArrayCreateMutable(NULL, 0, &kCFTypeArrayCallBacks);
    OSStatus result = errSecSuccess;
    for (size_t index = 0; index < sizeof(paths) / sizeof(paths[0]); ++index) {
        if (index == 2 && access(paths[index], F_OK) != 0 && errno == ENOENT)
            continue;
        SecTrustedApplicationRef application;
        result = SecTrustedApplicationCreateFromPath(paths[index], &application);
        if (result != errSecSuccess)
            break;
        CFArrayAppendValue(trusted, application);
        CFRelease(application);
    }
    SecAccessRef acl;
    if (result == errSecSuccess) {
        result = SecAccessCreate(CFSTR("Disposable GitTerm update rehearsal"), trusted, &acl);
        if (result == errSecSuccess) {
            CFDictionarySetValue(query, kSecAttrAccess, acl);
            CFRelease(acl);
        }
    }
    CFRelease(trusted);
    return result;
}

static int fixture_passwd(uid_t uid, struct passwd *pwd, char *buffer,
                          size_t size, struct passwd **found) {
    int status = getpwuid_r(uid, pwd, buffer, size, found);
    if (status == 0 && *found && uid == getuid())
        pwd->pw_dir = FIXTURE_HOME;
    return status;
}
INTERPOSE(fixture_passwd, getpwuid_r);

static int fixture_update_spawn(pid_t *pid, const char *path,
                                const posix_spawn_file_actions_t *actions,
                                const posix_spawnattr_t *attributes,
                                char *const argv[], char *const envp[]) {
    if (strcmp(path, FIXTURE_HOME "/.local/bin/gitterm-v6-agent.next") == 0 &&
        argv[1] && strcmp(argv[1], "launchd-plist") == 0) {
        char *args[] = {"/bin/cat", FIXTURE_HOME "/candidate.plist", NULL};
        return posix_spawnp(pid, args[0], actions, attributes, args, envp);
    }
    if (strcmp(path, "/bin/launchctl") != 0)
        return -1;

    char domain[32];
    snprintf(domain, sizeof(domain), "gui/%u", getuid());
    if (!argv[1] || !argv[2])
        return EPERM;
    if (strcmp(argv[1], "bootstrap") == 0 && strcmp(argv[2], domain) == 0 &&
        argv[3] && !argv[4] &&
        (strcmp(argv[3], PLISTS SERVICE ".plist") == 0 ||
         strcmp(argv[3], PLISTS SERVICE ".update-guard.plist") == 0)) {
        return posix_spawnp(pid, path, actions, attributes, argv, envp);
    }
    if (argv[3] || (strcmp(argv[1], "print") != 0 &&
                    strcmp(argv[1], "bootout") != 0 &&
                    strcmp(argv[1], "kickstart") != 0))
        return EPERM;

    const size_t domain_len = strlen(domain);
    if (strncmp(argv[2], domain, domain_len) != 0 || argv[2][domain_len] != '/')
        return EPERM;
    const char *service = argv[2] + domain_len + 1;
    const char *label;
    if (strcmp(service, SERVICE) == 0)
        label = FIXTURE_LABEL;
    else if (strcmp(service, SERVICE ".update-guard") == 0)
        label = FIXTURE_LABEL ".update-guard";
    else
        return EPERM;
    char target[256];
    int length = snprintf(target, sizeof(target), "%s/%s", domain, label);
    if (length < 0 || (size_t)length >= sizeof(target))
        return EINVAL;
    char *args[] = {argv[0], argv[1], target, NULL};
    return posix_spawnp(pid, path, actions, attributes, args, envp);
}
