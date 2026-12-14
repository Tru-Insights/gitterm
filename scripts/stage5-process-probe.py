#!/usr/bin/env python3
"""Measure Stage 5 process assumptions with a disposable macOS LaunchAgent."""
import errno
import fcntl
import json
import os
from pathlib import Path
import plistlib
import pty
import select
import signal
import subprocess
import sys
import tempfile
import termios
import time

SCRIPT = Path(__file__).resolve()
PYTHON = str(Path(sys.executable).resolve())
SIGNALS = (signal.SIGHUP, signal.SIGTERM, signal.SIGINT, signal.SIGTTOU)


def write_json(path, value):
    temporary = path.with_suffix(".tmp")
    with temporary.open("x") as file:
        json.dump(value, file)
        file.flush()
        os.fsync(file.fileno())
    temporary.replace(path)


def until(check, seconds=12):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = check()
        if result is not None:
            return result
        time.sleep(0.02)
    raise TimeoutError("scratch process did not reach its expected state")


def read_json(path):
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return None


def group_probe(pgid):
    try:
        os.killpg(pgid, 0)
        return "success"
    except OSError as error:
        return errno.errorcode[error.errno]


def descendant(root):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    write_json(root / "descendant.json", os.getpid())
    signal.pause()


def guard(root, parent, slave, reader):
    observed = []
    for signum in SIGNALS:
        signal.signal(signum, lambda number, _: observed.append(number))
    if slave >= 0:
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
    child = subprocess.Popen(
        [PYTHON, SCRIPT, "descendant", root], process_group=0
    )
    try:
        until(lambda: read_json(root / "descendant.json"))
        if slave >= 0:
            os.tcsetpgrp(slave, child.pid)
            assert os.tcgetpgrp(slave) == child.pid
        write_json(root / "ready.json", {
            "serve": parent, "guard": os.getpid(), "descendant": child.pid,
            "guard_sid": os.getsid(0), "descendant_sid": os.getsid(child.pid),
            "descendant_pgid": os.getpgid(child.pid), "serve_pgid": os.getpgid(parent),
        })
        while os.getppid() == parent and not observed:
            if select.select([reader], [], [], 0.02)[0]:
                if os.read(reader, 1) == b"":
                    break
        pipe_readable = bool(select.select([reader], [], [], 0)[0])
        parent_changed = os.getppid() != parent
        child.terminate()
        try:
            child.wait(timeout=0.65)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
        write_json(root / "receipt.json", {
            "signals": [signal.Signals(number).name for number in observed],
            "parent_changed": parent_changed, "pipe_readable": pipe_readable,
            "child_status": child.returncode, "group_after": group_probe(child.pid),
        })
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()


def serve(root, leaked_writer=-1, inherited_reader=-1, with_pty=True):
    root = Path(tempfile.mkdtemp(dir=root, prefix="serve-"))
    master, slave = pty.openpty() if with_pty else (-1, -1)
    reader, writer = (os.pipe() if inherited_reader == -1
                      else (inherited_reader, leaked_writer))
    keep = (reader, slave) if with_pty else (reader,)
    subprocess.Popen(
        [PYTHON, SCRIPT, "guard", root, str(os.getpid()), str(slave), str(reader)],
        pass_fds=keep, start_new_session=True,
    )
    os.close(reader)
    if slave >= 0:
        os.close(slave)
    signal.pause()


def ready(root, exclude=()):
    for path in root.glob("serve-*"):
        if path not in exclude and (info := read_json(path / "ready.json")):
            assert info["serve_pgid"] != info["guard"]
            assert info["guard"] == info["guard_sid"] == info["descendant_sid"]
            assert info["descendant"] == info["descendant_pgid"]
            return path, info
    return None


def receipt(path):
    record = until(lambda: read_json(path / "receipt.json"))
    assert record["child_status"] == -signal.SIGKILL, record
    assert record["group_after"] == "ESRCH", record
    return record


def local_probe(root, with_pty):
    root.mkdir()
    reader, writer = os.pipe()
    process = subprocess.Popen(
        [PYTHON, SCRIPT, "serve", root, str(writer), str(reader), str(int(with_pty))],
        pass_fds=(reader, writer),
    )
    try:
        path, info = until(lambda: ready(root))
        assert info["serve"] == process.pid
        process.kill()
        process.wait()
        record = receipt(path)
        assert record["parent_changed"], record
        assert not record["pipe_readable"], record
        if with_pty:
            assert "SIGHUP" in record["signals"], record
        return record
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(reader)
        os.close(writer)


def zombie_probe():
    child = os.fork()
    if child == 0:
        os.setpgid(0, 0)
        os._exit(0)

    try:
        status = os.waitid(os.P_PID, child, os.WEXITED | os.WNOWAIT)
        assert status.si_status == 0, status
        zombie = group_probe(child)
    finally:
        os.waitpid(child, 0)
    return {"zombie": zombie, "reaped": group_probe(child)}


def launchd_probe(root):
    root.mkdir()
    label = f"local.stage5-probe.{root.parent.name}"
    domain = f"gui/{os.getuid()}"
    service = f"{domain}/{label}"
    plist = root / f"{label}.plist"
    plist.write_bytes(plistlib.dumps({
        "Label": label,
        "ProgramArguments": [PYTHON, str(SCRIPT), "serve", str(root)],
        "RunAtLoad": True,
        "KeepAlive": True,
        "EnvironmentVariables": {"GITTERM_V6_CONFIG_DIR": str(root)},
        "StandardOutPath": str(root / "stdout.log"),
        "StandardErrorPath": str(root / "stderr.log"),
    }))

    def launchctl(*args):
        return subprocess.run(["/bin/launchctl", *args], check=True)

    launchctl("bootstrap", domain, str(plist))
    booted_out = False
    try:
        first, original = until(lambda: ready(root))
        start = time.monotonic()
        launchctl("kickstart", "-k", service)
        second, replacement = until(lambda: ready(root, (first,)))
        assert original["serve"] != replacement["serve"]
        late_at_replacement_ready = not (first / "receipt.json").is_file()
        kicked = receipt(first)
        kicked["seconds_until_observed"] = round(time.monotonic() - start, 3)
        kicked["late_at_replacement_ready"] = late_at_replacement_ready
        start = time.monotonic()
        launchctl("bootout", service)
        booted_out = True
        stopped = receipt(second)
        stopped["seconds_until_observed"] = round(time.monotonic() - start, 3)
        return {"kickstart_k": kicked, "bootout": stopped}
    finally:
        if not booted_out:
            launchctl("bootout", service)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] != "--local":
        mode, directory, *arguments = sys.argv[1:]
        {"descendant": descendant, "guard": guard, "serve": serve}[mode](
            Path(directory), *(int(value) for value in arguments)
        )
    else:
        base = Path("/private/tmp/stage5")
        base.mkdir(exist_ok=True, mode=0o700)
        root = Path(tempfile.mkdtemp(dir=base, prefix="process-probe-"))
        print(f"scratch fixture: {root}", flush=True)
        print(json.dumps({
            "zombie_leader": zombie_probe(),
            "parent_death_with_inherited_writer": local_probe(root / "parent-death", False),
            "pty_close_with_inherited_writer": local_probe(root / "pty-close", True),
        }, indent=2), flush=True)
        if len(sys.argv) == 1:
            print(json.dumps(launchd_probe(root / "launchd"), indent=2), flush=True)
