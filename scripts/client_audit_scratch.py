"""Private launch roots for the shipped client and its disposable agent."""

from contextlib import contextmanager
import os
import secrets
import subprocess
import time
from pathlib import Path


class AuditError(RuntimeError):
    pass


def private_environment(scratch):
    scratch = scratch.resolve(strict=True)
    home = scratch / "home"
    paths = {
        "HOME": home,
        "CFFIXED_USER_HOME": home,
        "GITTERM_V6_CONFIG_DIR": home / "desktop",
        "GITTERM_GPUI_CONFIG_DIR": home / "gpui",
        "GITTERM_V6_AGENT_CONFIG_DIR": scratch / "agent",
        "TMPDIR": scratch / "tmp",
    }
    for name, path in paths.items():
        path.mkdir(mode=0o700, exist_ok=True)
        if path.resolve() != path or not path.is_relative_to(scratch):
            raise AuditError(f"{name} escapes private scratch")
    env = {name: str(path) for name, path in paths.items()}
    env.update({
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "GITTERM_V6_CHROME_PATH": str(scratch / "no-real-chrome"),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_DATA_HOME": str(home / ".local/share"),
    })
    return env


def own_child(process, env, scratch):
    home = Path(env["HOME"]).resolve(strict=True)
    if home != scratch.resolve(strict=True) / "home":
        raise AuditError("HOME is outside private scratch")
    if process.poll() is not None:
        raise AuditError(f"launched app exited early ({process.returncode})")
    parent = subprocess.run(
        ["/bin/ps", "-p", str(process.pid), "-o", "ppid="],
        capture_output=True, text=True, timeout=2, check=False,
    )
    if parent.returncode or parent.stdout.strip() != str(os.getpid()):
        raise AuditError(f"PID {process.pid} is not the audit's live child")


def terminate(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


REPO = Path(__file__).resolve().parent.parent


@contextmanager
def agent_from_bundle(bundle, directory, env):
    service = Path(env["GITTERM_V6_AGENT_CONFIG_DIR"])
    binary = shipped_executable(bundle, "gitterm-v6-agent")
    descriptor = os.open(service / "token", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w") as file:
        file.write(secrets.token_hex(32))
    library = directory / "agent-isolation.dylib"
    subprocess.run([
        "/usr/bin/clang", "-w", "-dynamiclib", "-framework", "CoreFoundation",
        "-framework", "Security", str(REPO / "gpui/crates/shell/tests/fixtures/stage4_agent_isolation.c"),
        "-o", str(library),
    ], check=True, timeout=30)
    check = directory / "agent-keychain-isolated"
    agent_env = env | {
        "DYLD_INSERT_LIBRARIES": str(library),
        "GITTERM_STAGE4_FIXTURE_KEYCHAIN": str(directory / "agent.keychain-db"),
        "GITTERM_FIXTURE_KEYCHAIN_UI_PROBE": str(check),
    }
    with (directory / "agent.log").open("wb") as log:
        agent = subprocess.Popen(
            [binary, "serve", "--addr", "127.0.0.1:0"],
            env=agent_env, cwd=env["HOME"], stdout=log, stderr=log,
        )
        try:
            deadline = time.monotonic() + 8
            # ADDRESS_FILE in crates/gitterm-core/src/remote/local_owner.rs.
            owner = service / "local-owner-addr"
            while not (check.is_file() and owner.is_file()):
                if agent.poll() is not None or time.monotonic() >= deadline:
                    raise AuditError("disposable agent did not publish its isolated owner listener")
                time.sleep(0.05)
            yield agent
        finally:
            terminate(agent)



def shipped_executable(bundle, name="gitterm-gpui"):
    binary = bundle / "Contents/MacOS" / name
    if binary.resolve(strict=True) != binary or not binary.is_file():
        raise AuditError(f"expected a regular shipped executable: {name}")
    return binary
