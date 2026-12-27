#!/usr/bin/env python3
"""Rootless shipped-client audit. Launch directly, idle ten seconds, signal our child."""

import argparse
from contextlib import nullcontext
import os
from pathlib import Path
import signal
import stat
import sys
import subprocess
import tempfile
import time

from client_audit_allowlist import allowed_write
from client_audit_scratch import AuditError, agent_from_bundle, own_child, private_environment, shipped_executable, terminate


def snapshot(root):
    entries = {}

    def walk(directory):
        with os.scandir(directory) as children:
            for child in children:
                metadata = child.stat(follow_symlinks=False)
                # Directory mtimes also change when an allowed file is written.
                attributes = (metadata.st_mode, metadata.st_uid, metadata.st_gid)
                path = Path(child.path)
                if stat.S_ISDIR(metadata.st_mode):
                    entries[path] = attributes
                    walk(path)
                else:
                    entries[path] = (*attributes, metadata.st_ino, metadata.st_size,
                                     metadata.st_mtime_ns, metadata.st_ctime_ns)

    walk(root)
    return entries


def lsof(pid, *filters):
    result = subprocess.run(
        ["/usr/sbin/lsof", "-nP", "-a", "-p", str(pid), "-F0pfnT", *filters],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3, check=False,
    )
    if result.returncode not in {0, 1} or result.stderr or (result.returncode and result.stdout):
        raise AuditError(f"lsof {' '.join(filters)} failed ({result.returncode}): "
                         f"{os.fsdecode(result.stderr).strip()}")
    return [field.lstrip(b"\n") for field in result.stdout.split(b"\0")]


def listener(pid):
    if b"ftxt" not in lsof(pid, "-d", "txt"):
        raise AuditError("lsof could not verify the launched process")
    if any(item.startswith(b"f") for item in lsof(pid, "-iTCP", "-sTCP:LISTEN")):
        return "TCP listener"
    # UDP has no LISTEN state. A connected peer is an outbound socket.
    for field in lsof(pid, "-iUDP"):
        if field.startswith(b"n") and b"->" not in field and not field.endswith(b":0"):
            return "bound UDP socket"
    # Darwin lsof gives bound AF_UNIX nodes their path. Unnamed socketpair
    # endpoints and connections have no path or show the peer with an arrow.
    for field in lsof(pid, "-U"):
        if field.startswith(b"n/") and b"->" not in field:
            return "bound UNIX socket"
    return None


def run(executable, sampler, scratch, agent=None, old_control=False):
    env = private_environment(scratch)
    home, desktop, gpui = (Path(env[name]) for name in (
        "HOME", "GITTERM_V6_CONFIG_DIR", "GITTERM_GPUI_CONFIG_DIR"))
    if agent is not None:
        # Preview startup asks the fixture agent to supervise its task host.
        # Seed that agent-owned empty lease before taking the HOME baseline.
        # The node stays in the snapshot and any rewrite still fails the check.
        with (gpui / ".agent-scratch.lease").open("xb"):
            pass
    before = snapshot(home)
    started = time.monotonic()
    violations = set()
    with (scratch / "app.log").open("wb") as output:
        app = subprocess.Popen([executable, "--preview"], env=env, cwd=home,
                               stdout=output, stderr=output)
        try:
            monitor = subprocess.Popen([sampler, str(os.getpid()), str(app.pid), "60"],
                                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            try:
                deadline = time.monotonic() + 10
                while not (gpui / "startup-launch").is_file():
                    own_child(app, env, scratch)
                    if time.monotonic() >= deadline:
                        raise AuditError("shipped app did not reach its launch marker")
                    time.sleep(0.05)
                idle_started = time.monotonic()
                for tick in range(11):
                    delay = idle_started + tick - time.monotonic()
                    if delay > 0:
                        time.sleep(delay)
                    if app.poll() is not None:
                        raise AuditError(f"shipped app exited early ({app.returncode})")
                    if agent is not None and agent.poll() is not None:
                        raise AuditError("audit-owned agent exited during the with-agent run")
                    found = listener(app.pid)
                    if found:
                        violations.add(found)
                own_child(app, env, scratch)
                app.send_signal(signal.SIGTERM)
                if app.wait(timeout=3) not in {0, -signal.SIGTERM}:
                    raise AuditError(f"shipped app exited on quit with {app.returncode}")
            finally:
                terminate(monitor)
                sampled = monitor.stdout.read().decode(errors="replace").strip()
                monitor.stdout.close()
            if monitor.returncode == 1 and "child process of " in sampled:
                violations.add(sampled)
            elif monitor.returncode != -signal.SIGTERM or sampled != "ready":
                raise AuditError(f"descendant sampler failed ({monitor.returncode}): {sampled}")
        finally:
            terminate(app)

    after = snapshot(home)
    user_temp = Path(subprocess.check_output(
        ["/usr/bin/getconf", "DARWIN_USER_TEMP_DIR"], text=True).strip()).resolve()
    for path in before.keys() | after.keys():
        if before.get(path) != after.get(path) and not allowed_write(path, home, desktop, gpui, user_temp):
            violations.add(f"HOME change: {path.relative_to(home)}")
    for violation in sorted(violations):
        print(f"G5 violation: {violation}")
    print(f"G5 launch, idle and quit: {time.monotonic() - started:.2f}s")
    if old_control:
        if not any(item.endswith("/.task-host.lock") for item in violations):
            raise AuditError("old-bundle control lacks .task-host.lock")
        print("G5 old-bundle control detected .task-host.lock. A sampled Preview child is listed above if present.")
        return 0
    return int(bool(violations))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("sampler", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--old-control", action="store_true")
    args = parser.parse_args()
    print("G5 model open, osascript and settings.json write: proof from reader controls only.")
    print("G5 outdated on the shipped binary: not proven by this run.")
    try:
        bundle = args.bundle.resolve(strict=True)
        target = Path(__file__).resolve().parent.parent / "gpui/target"
        if not bundle.is_relative_to(target) and not bundle.is_relative_to(Path("/private/tmp")):
            raise AuditError("use a locally built bundle or a disposable copy under /private/tmp")
        app = shipped_executable(bundle)
        sampler = args.sampler.resolve(strict=True)
        os.umask(0o077)
        if args.output:
            scratch = args.output.resolve()
            scratch.mkdir(mode=0o700)
            directory = nullcontext(scratch)
        else:
            directory = tempfile.TemporaryDirectory(prefix="gitterm-idle-")
        with directory as output:
            scratch = Path(output).resolve(strict=True)
            if args.old_control:
                print("G5 old-bundle control: Preview")
                return run(app, sampler, scratch, old_control=True)
            status = 0
            for state in ("no-agent", "with-agent"):
                print(f"G5 {state}: Preview (avoids Live enrollment in the login Keychain)", flush=True)
                state_dir = scratch / state
                state_dir.mkdir(mode=0o700)
                env = private_environment(state_dir)
                service = (agent_from_bundle(bundle, state_dir, env)
                           if state == "with-agent" else nullcontext())
                with service as agent:
                    status |= run(app, sampler, state_dir, agent)
            return status
    except (AuditError, OSError, subprocess.SubprocessError) as error:
        print(f"G5 error: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
