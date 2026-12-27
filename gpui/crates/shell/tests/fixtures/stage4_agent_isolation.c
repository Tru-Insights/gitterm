// A private Keychain for the disposable agent. Keep its gRPC owner and device
// admission code intact and avoid the login Keychain even on an error.
#include <CoreFoundation/CoreFoundation.h>
#include <Security/Security.h>
#include <pthread.h>
#include <limits.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <stdlib.h>
#include <unistd.h>

#define INTERPOSE(replacement, original)                                      \
    __attribute__((used, section("__DATA,__interpose")))                       \
    static const struct { const void *new, *old; } hook_##replacement = {     \
        (const void *)replacement, (const void *)original                     \
    }

#ifdef STAGE8_UPDATE_FIXTURE
#include "stage8_update_isolation.h"
#endif

// Only the agent needs this library. Where System Integrity Protection is off
// (GitHub's runners) system tools such as lsof would load it too and abort.
__attribute__((constructor)) static void keep_from_children(void) {
    unsetenv("DYLD_INSERT_LIBRARIES");
    const char *probe = getenv("GITTERM_FIXTURE_KEYCHAIN_UI_PROBE");
    if (probe) {
        FILE *marker = fopen(probe, "wx");
        if (!marker || fputs("Keychain isolation loaded\n", marker) < 0 ||
            fclose(marker) != 0)
            _exit(78);
    }
}

static OSStatus disable_keychain_ui(void) {
    Boolean allowed = true;
    OSStatus result = SecKeychainSetUserInteractionAllowed(false);
    if (result == errSecSuccess)
        result = SecKeychainGetUserInteractionAllowed(&allowed);
    return result == errSecSuccess && allowed ? errSecInteractionNotAllowed : result;
}

#ifdef STAGE8_KEYCHAIN_PREFLIGHT
int main(void) {
    OSStatus result = disable_keychain_ui();
    if (result != errSecSuccess)
        fprintf(stderr, "Mac Keychain interaction preflight failed: %d\n", (int)result);
    return result == errSecSuccess ? 0 : 78;
}
#endif

static pthread_once_t once = PTHREAD_ONCE_INIT;
static SecKeychainRef keychain;
static OSStatus status = errSecParam;

static void open_fixture_keychain(void) {
    const char *path = getenv("GITTERM_STAGE4_FIXTURE_KEYCHAIN");
    const char password[] = "disposable-stage4-fixture";
    if (!path || path[0] != '/')
        return;
    // Security.framework calls Foundation here. Run after dyld initializers
    // finish and fail closed before opening any Keychain.
    status = disable_keychain_ui();
    if (status != errSecSuccess)
        return;
    if (access(path, F_OK) == 0) {
        status = SecKeychainOpen(path, &keychain);
        if (status == errSecSuccess)
            status = SecKeychainUnlock(keychain, sizeof(password) - 1, password, true);
    } else {
        status = SecKeychainCreate(path, sizeof(password) - 1, password, false, NULL, &keychain);
    }
}

static CFMutableDictionaryRef scoped_query(CFDictionaryRef query, bool add) {
    pthread_once(&once, open_fixture_keychain);
    if (status != errSecSuccess)
        return NULL;
    const void *service = CFDictionaryGetValue(query, kSecAttrService);
    if (!service || !CFEqual(service, CFSTR("GitTerm V6 agent installation")))
        return NULL;
    CFMutableDictionaryRef scoped = CFDictionaryCreateMutableCopy(NULL, 0, query);
    if (add) {
        CFDictionarySetValue(scoped, kSecUseKeychain, keychain);
    } else {
        const void *items[] = {keychain};
        CFArrayRef search = CFArrayCreate(NULL, items, 1, &kCFTypeArrayCallBacks);
        CFDictionarySetValue(scoped, kSecMatchSearchList, search);
        CFRelease(search);
    }
    CFDictionarySetValue(scoped, kSecUseAuthenticationUI, kSecUseAuthenticationUIFail);
    return scoped;
}

static OSStatus fixture_add(CFDictionaryRef query, CFTypeRef *result) {
    CFMutableDictionaryRef scoped = scoped_query(query, true);
    if (!scoped) return status == errSecSuccess ? errSecParam : status;
#ifdef STAGE8_UPDATE_FIXTURE
    OSStatus answer = fixture_update_access(scoped);
    if (answer == errSecSuccess)
        answer = SecItemAdd(scoped, result);
#else
    OSStatus answer = SecItemAdd(scoped, result);
#endif
    CFRelease(scoped);
    return answer;
}
INTERPOSE(fixture_add, SecItemAdd);

static OSStatus fixture_read(CFDictionaryRef query, CFTypeRef *result) {
    CFMutableDictionaryRef scoped = scoped_query(query, false);
    if (!scoped) return status == errSecSuccess ? errSecItemNotFound : status;
    OSStatus answer = SecItemCopyMatching(scoped, result);
    CFRelease(scoped);
    return answer;
}
INTERPOSE(fixture_read, SecItemCopyMatching);

static OSStatus fixture_update(CFDictionaryRef query, CFDictionaryRef attributes) {
    CFMutableDictionaryRef scoped = scoped_query(query, false);
    if (!scoped) return status == errSecSuccess ? errSecParam : status;
    OSStatus answer = SecItemUpdate(scoped, attributes);
    CFRelease(scoped);
    return answer;
}
INTERPOSE(fixture_update, SecItemUpdate);

static OSStatus fixture_delete(CFDictionaryRef query) {
    CFMutableDictionaryRef scoped = scoped_query(query, false);
    if (!scoped) return status == errSecSuccess ? errSecItemNotFound : status;
    OSStatus answer = SecItemDelete(scoped);
    CFRelease(scoped);
    return answer;
}
INTERPOSE(fixture_delete, SecItemDelete);

// The audit owns one disposable agent and no legacy desktop processes.
// Scope migration inventory to that fixture so an unrelated running GitTerm
// cannot participate in the cutover of these temporary files.
static int fixture_inventory(pid_t *pid, const char *path,
                             const posix_spawn_file_actions_t *actions,
                             const posix_spawnattr_t *attributes,
                             char *const argv[], char *const envp[]) {
#ifdef STAGE8_UPDATE_FIXTURE
    int update = fixture_update_spawn(pid, path, actions, attributes, argv, envp);
    if (update >= 0)
        return update;
#endif
    char own_pid[32];
    snprintf(own_pid, sizeof(own_pid), "%d", getpid());
    if (strcmp(path, "/bin/ps") == 0 && argv[1] && argv[2] && argv[3]
        && strcmp(argv[1], "-ww") == 0 && strcmp(argv[2], "-axo") == 0
        && strcmp(argv[3], "uid=,pid=,ppid=,comm=") == 0) {
        char *args[] = {argv[0], "-ww", "-p", own_pid, "-o", argv[3], NULL};
        return posix_spawnp(pid, path, actions, attributes, args, envp);
    }
#ifdef STAGE8_UPDATE_FIXTURE
    const char *desktop = FIXTURE_HOME "/.config/gitterm-v6";
#else
    const char *desktop = getenv("GITTERM_V6_CONFIG_DIR");
#endif
    if (desktop && strcmp(path, "/usr/sbin/lsof") == 0 && argv[1] && argv[2] && argv[3]
        && strcmp(argv[1], "-Fp") == 0 && strcmp(argv[2], "--") == 0) {
        char lock[PATH_MAX];
        int length = snprintf(lock, sizeof(lock), "%s/.task-host.lock", desktop);
        if (length > 0 && (size_t)length < sizeof(lock) && strcmp(argv[3], lock) == 0) {
            char *args[] = {argv[0], "-nP", "-a", "-p", own_pid, "-Fp", "--", argv[3], NULL};
            return posix_spawnp(pid, path, actions, attributes, args, envp);
        }
    }
    return posix_spawnp(pid, path, actions, attributes, argv, envp);
}
INTERPOSE(fixture_inventory, posix_spawnp);
