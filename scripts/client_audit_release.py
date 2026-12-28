"""G5 live release proof. Raw Endpoint Security data stays in private scratch."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import ctypes
from datetime import datetime
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import pwd
import re
import signal
import stat
import subprocess
import sys
import time

from client_audit_allowlist import allowed_write
from client_audit_capture import capture
from client_audit_log import (
    destination, exec_args, file_path, paths_for, records, responsible, token,
)
from client_audit_scratch import AuditError, REPO, shipped_executable

RELEASE_SECONDS = 90 * 60
SCENARIOS = ("startup", "open workspace", "new chat", "terminal", "Find",
             "file and artifact", "Open in browser", "Open in editor", "attach image",
             "Preview", "Safe Mode", "Start agent", "idle", "quit")
EFFECTS = {"startup": "verified exec", "quit": "exit", "Open in browser": "click target launch",
           "Start agent": "launchctl bootstrap or kickstart", "idle": "65 seconds"}


def user_temp():
    return Path(subprocess.check_output(
        ["/usr/bin/getconf", "DARWIN_USER_TEMP_DIR"], text=True, timeout=5).strip()).resolve(strict=True)


def private_dir(path):
    info = path.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
            or stat.S_IMODE(info.st_mode) != 0o700):
        raise AuditError("release capture requires a directory owned by you with mode 0700")
    return path


def active_path(temp):
    return temp / "gitterm-v6-release-audit"


@contextmanager
def register(temp, directory):
    active = active_path(temp)
    try:
        active.mkdir(mode=0o700)
    except FileExistsError as error:
        raise AuditError("another release audit is registered in this login") from error
    try:
        (active / "capture").write_text(str(directory))
        yield
    finally:
        (directory / "members.json").unlink(missing_ok=True)
        (directory / "members.new").unlink(missing_ok=True)
        (active / "capture").unlink(missing_ok=True)
        active.rmdir()


def mark(temp, label):
    active = private_dir(active_path(temp))
    directory = private_dir(Path((active / "capture").read_text()))
    markers = private_dir(directory / "marks")
    # A new file emits one ES create event. Labels are fixed and no operator
    # input or document text is written into the log by this command.
    index = "finish" if label is None else str(SCENARIOS.index(label))
    with (markers / f"{index}-{os.urandom(12).hex()}").open("xb"):
        pass


def signing_identity(binary):
    result = subprocess.run(["/usr/bin/codesign", "-d", "--verbose=4", binary],
                            capture_output=True, text=True, check=True, timeout=10)
    info = dict(line.split("=", 1) for line in result.stderr.splitlines() if "=" in line)
    signing_id, team_id, cdhash = (info.get(key) for key in ("Identifier", "TeamIdentifier", "CDHash"))
    if not signing_id or not team_id or not re.fullmatch(r"[0-9a-fA-F]{40}", cdhash or ""):
        raise AuditError("codesign did not return the installed app signing identity and CDHash")
    return signing_id, None if team_id == "not set" else team_id, cdhash.lower()


def verify_g4(bundle, app):
    identity = signing_identity(app)
    result = subprocess.run([REPO / "scripts/check-client-ownership.sh", "g4", bundle],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=180)
    if result.returncode:
        raise AuditError(f"G4 rejected the installed bundle (exit {result.returncode})")
    if signing_identity(app) != identity:
        raise AuditError("installed app changed during G4 verification")
    return identity


def require_app_closed():
    # ps comm is the executable name, independent of the command arguments.
    rows = subprocess.check_output(["/bin/ps", "-ax", "-o", "comm="], text=True, timeout=5)
    if any(Path(line.strip()).name in {"gitterm-gpui", "gitterm-v6"} for line in rows.splitlines()):
        raise AuditError("GitTerm is already running. Quit it yourself before starting the release audit.")


def creation_under(body, directory):
    # Most ES events are unrelated. Only decode and validate full paths for
    # creates that name the marker directory.
    item = body["destination"]
    if body["destination_type"] == 1:
        return item["new_path"]["dir"]["path"] == str(directory)
    if body["destination_type"] == 0:
        return Path(item["existing_file"]["path"]).parent == directory
    return False


def elapsed_scale():
    values = (ctypes.c_uint32 * 2)()
    if ctypes.CDLL(None).mach_timebase_info(ctypes.byref(values)) or not all(values):
        raise AuditError("could not read the Mach timebase")
    return values[0] / values[1]


class Follow:
    """Only advance past whole records. A capture that loses eslogger fails closed."""

    def __init__(self, stream, logger):
        self.stream = stream
        self.logger = logger
        self.deadline = None
        self.phase = ""

    def readline(self, size):
        while True:
            if self.deadline is not None and time.monotonic() > self.deadline:
                raise AuditError(f"capture timed out waiting for {self.phase}")
            if self.logger.poll() is not None:
                raise AuditError("eslogger stopped before the end probe")
            offset = self.stream.tell()
            raw = self.stream.readline(size)
            if len(raw) >= size or raw.endswith(b"\n"):
                return raw
            self.stream.seek(offset)
            time.sleep(0.025)


@dataclass
class Interval:
    label: str
    started: int
    effect: bool = False
    violation: bool = False


@dataclass
class Probe:
    directory: Path
    position: int = 0
    actor: tuple | None = None

    def run(self):
        self.directory.mkdir(mode=0o700)
        source = self.directory / "created"
        with source.open("xb") as file:
            file.write(b"G5 probe")
        target = self.directory / "renamed"
        source.rename(target)
        target.unlink()
        subprocess.run(["/usr/bin/true", self.directory / "exec"],
                       check=True, timeout=5)

    def observe(self, kind, body, identity):
        source = self.directory / "created"
        target = self.directory / "renamed"
        matches = (
            kind == "create" and creation_under(body, self.directory) and destination(body) == source,
            kind == "rename" and body["source"]["path"] == str(source)
            and file_path(body["source"]) == source and destination(body) == target,
            kind == "unlink" and body["target"]["path"] == str(target)
            and file_path(body["target"]) == target,
            kind == "exec" and body["target"]["executable"]["path"] == "/usr/bin/true"
            and file_path(body["target"]["executable"]) == Path("/usr/bin/true")
            and str(self.directory / "exec") in exec_args(body)
            and token(body["target"]["parent_audit_token"]) == self.actor,
        )
        if self.position < len(matches) and matches[self.position]:
            if self.position == 0:
                self.actor = identity
            elif kind != "exec" and identity != self.actor:
                raise AuditError("probe file events came from different processes")
            self.position += 1
        return self.position == len(matches)


@dataclass
class ReleaseAudit:
    app: Path
    identity: tuple
    home: Path
    desktop: Path
    gpui: Path
    temp: Path
    click_target: Path | None
    time_scale: float
    directory: Path | None = None
    launched_pid: int | None = None
    followed: dict = field(default_factory=dict)
    births: dict = field(default_factory=dict)
    saw_launch: bool = False
    violations: int = 0
    interval: Interval | None = None
    results: dict = field(default_factory=dict)

    def app_tokens(self):
        return {identity for identity, image in self.followed.items() if image == "app"}

    def publish(self):
        if self.directory is None:
            return
        snapshot = self.directory / "members.new"
        snapshot.write_text(json.dumps({
            "app": str(self.app), "cdhash": self.identity[2],
            "members": [{"pid": identity[0], "seconds": self.births[identity][0],
                         "microseconds": self.births[identity][1]}
                        for identity in sorted(self.app_tokens())],
        }))
        snapshot.replace(self.directory / "members.json")

    def violation(self, identity, reason):
        self.violations += 1
        if self.interval:
            self.interval.violation = True
        print(f"G5 violation: {identity[0]}:{identity[1]} {reason}", flush=True)

    def observe_effect(self, label):
        if self.interval and self.interval.label == label:
            self.interval.effect = True

    def allowed_activation(self, path, body):
        if path != Path("/bin/launchctl"):
            return None
        argv = exec_args(body)
        domain = f"gui/{os.getuid()}"
        service = f"{domain}/com.cree8.gitterm.v6.agent"
        plist = self.home / "Library/LaunchAgents/com.cree8.gitterm.v6.agent.plist"
        for args in (["print", service], ["kickstart", service], ["bootstrap", domain, str(plist)]):
            if argv == ["/bin/launchctl", *args]:
                return args[0]
        return None

    def verify_roots(self, body):
        # Validate those environment values that can affect filesystem roots.
        # Use passwd defaults when LaunchServices leaves HOME unset on restart.
        names = {"HOME", "CFFIXED_USER_HOME", "GITTERM_V6_CONFIG_DIR", "GITTERM_GPUI_CONFIG_DIR"}
        selected = {}
        env = body["env"]
        if not isinstance(env, list):
            raise AuditError("expected an ES exec env array")
        for entry in env:
            key, sep, value = entry.partition("=")
            if sep and key in names:
                if key in selected:
                    raise AuditError("audited app has an ambiguous config environment")
                selected[key] = value
        for name, expected in (
            ("HOME", self.home), ("CFFIXED_USER_HOME", self.home),
            ("GITTERM_V6_CONFIG_DIR", self.desktop), ("GITTERM_GPUI_CONFIG_DIR", self.gpui),
        ):
            if name in selected:
                supplied = Path(selected[name])
                if not supplied.is_absolute() or supplied.resolve() != expected:
                    raise AuditError(f"audited app launched with a different {name}")

    def handle(self, kind, body, process, identity, when):
        if kind == "exec":
            target = body["target"]
            executable = target["executable"]
            child = token(target["audit_token"])
            parent = token(target["parent_audit_token"])
            if executable["path"] == str(self.app):
                if file_path(executable) != self.app or target["audit_token"]["euid"] != os.getuid():
                    raise AuditError("installed app exec has the wrong path or user")
                self.verify_roots(body)
                actual = (target["signing_id"], target["team_id"], target["cdhash"].lower())
                if actual != self.identity:
                    raise AuditError("installed app exec signing identity or CDHash differs from G4")
                if not self.saw_launch:
                    if child[0] != self.launched_pid:
                        raise AuditError("the first installed app exec was not the audit's launch")
                    self.saw_launch = True
                    self.interval = Interval("startup", when, effect=True)
                if child[0] == identity[0]:
                    self.followed.pop(identity, None)
                    self.births.pop(identity, None)
                if self.interval and self.interval.label == "idle":
                    self.violation(child, "app exec during idle")
                born = datetime.fromisoformat(target["start_time"].replace("Z", "+00:00"))
                if born.tzinfo is None:
                    raise AuditError("audited process start time lacks a timezone")
                self.births[child] = int(born.replace(microsecond=0).timestamp()), born.microsecond
                self.followed[child] = "app"
                print(f"G5 start app {child[0]}:{child[1]} (G4 path and signature match)", flush=True)
                self.publish()
            elif identity in self.followed or parent in self.followed:
                replaced = self.followed.pop(identity, None) if child[0] == identity[0] else None
                self.followed[child] = "descendant"
                print(f"G5 exec descendant {child[0]}:{child[1]}", flush=True)
                if replaced == "app":
                    self.births.pop(identity)
                    self.publish()
                if self.interval and self.interval.label == "idle":
                    self.violation(child, "descendant exec during idle")
                activation = self.allowed_activation(file_path(executable), body)
                if activation and replaced != "app":
                    if activation in {"bootstrap", "kickstart"}:
                        self.observe_effect("Start agent")
                else:
                    self.violation(child, "unexpected descendant exec")
            elif self.app_tokens() & {responsible(process), responsible(target)}:
                print(f"G5 exec responsible target {child[0]}:{child[1]}", flush=True)
                if (file_path(executable) == self.click_target and self.interval
                        and self.interval.label == "Open in browser"):
                    self.observe_effect("Open in browser")
                else:
                    self.violation(child, "unexpected app-responsible exec")
            return

        if identity not in self.followed:
            return
        if kind == "fork":
            child = token(body["child"]["audit_token"])
            if child in self.followed:
                raise AuditError("duplicate fork token")
            self.followed[child] = "fork"
            print(f"G5 start descendant {child[0]}:{child[1]}", flush=True)
            if self.interval and self.interval.label == "idle":
                self.violation(child, "fork during idle")
        elif kind == "exit":
            image = self.followed.pop(identity)
            print(f"G5 exit {image} {identity[0]}:{identity[1]}", flush=True)
            if image == "fork":
                self.violation(identity, "fork without allowed exec")
            if image == "app":
                self.births.pop(identity)
                if not self.app_tokens():
                    self.observe_effect("quit")
                self.publish()
        else:
            paths = paths_for(kind, body)
            if self.interval and self.interval.label == "idle":
                self.violation(identity, f"{kind} file event during idle")
            if kind == "open":
                path = paths[0]
                if path.name.endswith(".bin") and "models" in path.parts[:-1]:
                    self.violation(identity, "model open")
            elif any(not allowed_write(path, self.home, self.desktop, self.gpui, self.temp)
                     for path in paths):
                self.violation(identity, f"{kind} outside allowlist (path retained in private log)")

    def mark(self, label, when):
        if not self.app_tokens():
            raise AuditError(f"mark for {label} occurred while no audited app lived")
        if label in self.results:
            raise AuditError(f"duplicate interval for {label}")
        if self.interval:
            if label != self.interval.label or label == "quit":
                raise AuditError(f"close the {self.interval.label} interval first")
            self.close(when)
        elif label == "startup":
            raise AuditError("the audited exec starts the startup interval")
        else:
            self.interval = Interval(label, when, effect=label not in EFFECTS)
        action = "closed" if label in self.results else "opened"
        print(f"G5 mark {label}: {action}", flush=True)

    def close(self, when):
        current = self.interval
        if current.label == "idle":
            current.effect = (when - current.started) * self.time_scale >= 65_000_000_000
        self.results[current.label] = ("violation" if current.violation
                                       else "proven" if current.effect else "not proven")
        self.interval = None

    def finish(self, when):
        if self.app_tokens():
            raise AuditError("GitTerm still runs. Quit it before finishing the release proof.")
        if not self.saw_launch:
            raise AuditError("capture lacks the app's matching exec")
        if self.followed:
            for identity in self.followed:
                self.violation(identity, "descendant still running at finish")
        if self.interval and self.interval.label == "quit":
            self.close(when)

    def report(self):
        print("G5 release proof | result")
        for label in SCENARIOS:
            result = self.results.get(label, "not proven")
            reason = f" (expected {EFFECTS[label]})" if result == "not proven" and label in EFFECTS else ""
            print(f"{label} | {result}{reason}")
        print("G5 model open, osascript and settings.json write: proof from reader controls only.")
        print("G5 outdated on the shipped binary: not proven by this run.")
        return 1 if self.violations else 0 if all(
            self.results.get(label) == "proven" for label in SCENARIOS) else 2


def create_label(kind, body, process, markers):
    if kind != "create" or not creation_under(body, markers):
        return None
    path = destination(body)
    if path.parent != markers:
        return None
    if process["audit_token"]["euid"] != os.getuid():
        raise AuditError("capture marker came from another user")
    match = re.fullmatch(r"(finish|[0-9]+)-[0-9a-f]{24}", path.name)
    if not match:
        raise AuditError("invalid capture marker file")
    label = match[1]
    if label == "finish":
        return label
    if int(label) >= len(SCENARIOS):
        raise AuditError("unknown scenario marker")
    return SCENARIOS[int(label)]


def run_capture(audit, env):
    directory = audit.directory
    markers = directory / "marks"
    markers.mkdir(mode=0o700)
    start = Probe(directory / "start-probe")
    end = Probe(directory / "end-probe")
    with capture(directory) as (logger, path), path.open("rb") as stream:
        # Wait for subscriptions to come up. The start probe still has to be
        # present and complete before the app can be launched.
        time.sleep(1)
        start.run()
        app = None
        finish_time = None
        follow = Follow(stream, logger)
        follow.deadline = time.monotonic() + 10
        follow.phase = "the complete start probe"
        for line, kind, body, process, identity, when in records(follow, mach_time=True):
            try:
                label = create_label(kind, body, process, markers)
                if app is None:
                    if label is not None:
                        raise AuditError(f"mark for {label} occurred before the app launch")
                    if kind == "exec" and body["target"]["executable"]["path"] == str(audit.app):
                        raise AuditError("GitTerm started before the audit launch")
                    if start.observe(kind, body, identity):
                        require_app_closed()
                        app = subprocess.Popen([audit.app], env=env, cwd=audit.home,
                                               stdin=subprocess.DEVNULL,
                                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                        audit.launched_pid = app.pid
                        follow.deadline = time.monotonic() + 10
                        follow.phase = "the installed app exec"
                        print("G5 capture active. Mark startup once the app is ready.", flush=True)
                    continue
                if kind == "exit" and identity[0] == app.pid:
                    app.poll()
                audit.handle(kind, body, process, identity, when)
                if audit.saw_launch and finish_time is None:
                    follow.deadline = None
                if finish_time is not None and audit.app_tokens():
                    raise AuditError("GitTerm relaunched during the end probe")
                if label == "finish":
                    if finish_time is not None:
                        raise AuditError("duplicate finish marker")
                    if audit.app_tokens():
                        raise AuditError("GitTerm still runs. Quit it before finishing the release proof.")
                    if not audit.saw_launch:
                        raise AuditError("capture lacks the app's matching exec")
                    finish_time = when
                    end.run()
                    follow.deadline = time.monotonic() + 10
                    follow.phase = "the complete end probe"
                elif label:
                    audit.mark(label, when)
                if finish_time is not None and end.observe(kind, body, identity):
                    audit.finish(finish_time)
                    break
            except (KeyError, TypeError, AttributeError, ValueError, AuditError) as error:
                if isinstance(error, AuditError):
                    raise
                raise AuditError(f"release reader schema error at line {line} ({kind})") from error
    return audit.report()


def release(bundle, directory, click_target):
    require_app_closed()
    bundle = bundle.resolve(strict=True)
    home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve(strict=True)
    if not any(bundle.is_relative_to(root) for root in (Path("/Applications"), home / "Applications")):
        raise AuditError("release proof requires the real app under /Applications or ~/Applications")
    app = shipped_executable(bundle)
    signature = verify_g4(bundle, app)

    directory = directory.resolve()
    if not directory.is_relative_to(Path("/private/tmp")):
        raise AuditError("release capture must use a new directory under /private/tmp on this Mac")
    directory.mkdir(mode=0o700)
    temp = user_temp()
    target = click_target.resolve(strict=True) if click_target else None
    if target is not None and not target.is_file():
        raise AuditError("the click target must be its actual executable")
    # Launch with the account's Finder-style roots. Strip inherited scratch
    # overrides so an in-app restart through LaunchServices uses the same roots.
    env = {"HOME": str(home), "USER": pwd.getpwuid(os.getuid()).pw_name,
           "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "TMPDIR": str(temp) + "/"}
    audit = ReleaseAudit(app, signature, home, (home / ".config/gitterm-v6").resolve(),
                         (home / ".config/gitterm-gpui").resolve(), temp, target,
                         elapsed_scale(), directory)
    print(f"G5 raw capture stays on this Mac in {str(directory)!r}", flush=True)
    with register(temp, directory):
        return run_capture(audit, env)


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    run = commands.add_parser("release")
    run.add_argument("bundle", type=Path)
    run.add_argument("--output", type=Path, required=True)
    run.add_argument("--click-target", type=Path)
    commands.add_parser("mark").add_argument("scenario", choices=SCENARIOS)
    commands.add_parser("finish")
    args = parser.parse_args(argv)
    try:
        if sys.platform != "darwin":
            raise AuditError("release proof requires macOS")
        os.umask(0o077)
        if args.command == "release":
            def expired(_signal, _frame):
                raise AuditError("90-minute release audit cap exceeded")
            signal.signal(signal.SIGALRM, expired)
            signal.alarm(RELEASE_SECONDS)
            return release(args.bundle, args.output, args.click_target)
        mark(user_temp(), args.scenario if args.command == "mark" else None)
        return 0
    except subprocess.SubprocessError as error:
        print(f"G5 error: release subprocess failed ({type(error).__name__})", file=sys.stderr)
        return 2
    except (AuditError, OSError) as error:
        print(f"G5 error: {error}", file=sys.stderr)
        return 2
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
