#!/usr/bin/env python3
"""Stream eslogger JSON Lines. Exit 0 for clean, 1 for violations, 2 for audit errors."""

import argparse
import json
import os
from pathlib import Path
import signal
import sys

from client_audit_allowlist import allowed_write
from client_audit_scratch import AuditError

CAP_SECONDS = 30 * 60
MAX_RECORD = 16 * 1024 * 1024
EVENTS = ("exec", "fork", "exit", "create", "rename", "unlink", "close", "open",
          "link", "clone", "copyfile", "truncate")
# W16 uses the account's Darwin user temp, independent of TMPDIR.


def integer(value):
    if type(value) is not int or value < 0:
        raise AuditError("expected a nonnegative integer")
    return value


def boolean(value):
    if type(value) is not bool:
        raise AuditError("expected a JSON boolean")
    return value


def token(value):
    # ESMessage.h identifies an execution by (pid, pidversion). Credentials
    # elsewhere in the token can change without changing the execution.
    return integer(value["pid"]), integer(value["pidversion"])


def file_path(value):
    path = value["path"]
    if boolean(value["path_truncated"]):
        raise AuditError("truncated ES file path")
    if not isinstance(path, str) or not path.startswith("/") or "\0" in path:
        raise AuditError("invalid absolute ES file path")
    return Path(path)


def joined(directory, name):
    if not isinstance(name, str) or not name or name in {".", ".."} or "/" in name or "\0" in name:
        raise AuditError("invalid ES destination basename")
    return file_path(directory) / name


def destination(body):
    kind = integer(body["destination_type"])
    data = body["destination"]
    if kind == 0:  # ES_DESTINATION_TYPE_EXISTING_FILE
        return file_path(data["existing_file"])
    if kind == 1:  # ES_DESTINATION_TYPE_NEW_PATH
        return joined(data["new_path"]["dir"], data["new_path"]["filename"])
    raise AuditError("unknown ES destination_type")


def paths_for(kind, body):
    if kind == "open":
        return (file_path(body["file"]),)
    if kind == "create":
        return (destination(body),)
    if kind == "rename":
        return (file_path(body["source"]), destination(body))
    if kind == "link":
        return (file_path(body["source"]), joined(body["target_dir"], body["target_filename"]))
    if kind in {"clone", "copyfile"}:
        target = joined(body["target_dir"], body["target_name"])
        if kind == "copyfile" and body["target_file"] is not None:
            if file_path(body["target_file"]) != target:
                raise AuditError("inconsistent ES copyfile target")
        return (target,)
    if kind == "close" and not boolean(body["modified"]):
        return ()
    return (file_path(body["target"]),)


def exec_args(body):
    argv = body["args"]
    if not isinstance(argv, list) or any(not isinstance(arg, str) for arg in argv):
        raise AuditError("expected an ES exec args array")
    return argv


def records(stream, *, mach_time=False):
    # seq_num is per client and event type, according to ESMessage.h. Using a
    # per-process counter incorrectly rejects interleaved system activity.
    previous = None
    by_kind = {}
    lineno = 0
    while raw := stream.readline(MAX_RECORD + 1):
        lineno += 1
        try:
            if len(raw) > MAX_RECORD or not raw.endswith(b"\n"):
                raise AuditError("oversize or incomplete JSON line")
            message = json.loads(raw)
            if integer(message["schema_version"]) != 1 or integer(message["version"]) < 4:
                raise AuditError("unsupported eslogger schema or ES message version")
            seq = integer(message["global_seq_num"])
            if previous is not None and seq != previous + 1:
                raise AuditError(f"global_seq_num gap: expected {previous + 1}, got {seq}")
            previous = seq
            event = message["event"]
            (kind,) = event
            if kind not in EVENTS:
                raise AuditError(f"unsubscribed ES event {kind!r}")
            seq = integer(message["seq_num"])
            if kind in by_kind and seq != by_kind[kind] + 1:
                raise AuditError(f"seq_num gap for {kind}: expected {by_kind[kind] + 1}, got {seq}")
            by_kind[kind] = seq
            process = message["process"]
            row = lineno, kind, event[kind], process, token(process["audit_token"])
            yield (*row, integer(message["mach_time"])) if mach_time else row
        except (KeyError, TypeError, ValueError, AuditError) as error:
            raise AuditError(f"eslogger schema/sequence error at line {lineno}: {error}") from error
    if not lineno:
        raise AuditError("empty eslogger capture")


def responsible(process):
    value = process["responsible_audit_token"]
    return None if value is None else token(value)


class Audit:
    def __init__(self, options):
        self.options = options
        self.root = None
        self.live = {}
        self.exited = False
        self.idle = False
        self.idle_finished = False
        self.violations = 0

    def violation(self, message):
        self.violations += 1
        print(f"G5 violation: {message}")

    def launchctl(self, path, argv):
        fixture = self.options.fixture_launchctl
        if fixture is None or path != fixture:
            return False
        domain = f"gui/{self.options.uid}"
        service = f"{domain}/com.cree8.gitterm.v6.agent"
        plist = self.options.home / "Library/LaunchAgents/com.cree8.gitterm.v6.agent.plist"
        return argv[:1] == [str(fixture)] and argv[1:] in (
            ["print", service], ["kickstart", service], ["bootstrap", domain, str(plist)],
        )

    def handle(self, kind, body, process, identity):
        if kind == "exec":
            target = body["target"]
            child = token(target["audit_token"])
            parent = token(target["parent_audit_token"])
            path = file_path(target["executable"])
            owner = {responsible(process), responsible(target)}
            if child[0] == self.options.pid and path == self.options.app:
                if self.root is not None:
                    raise AuditError("multiple matching root execs")
                self.root = child
                self.live[child] = "root"
                return
            ancestry = self.live.get(identity)
            if self.root is not None and (ancestry is not None or parent in self.live):
                if ancestry == "root":
                    raise AuditError("GPUI replaced its executable")
                if child[0] == identity[0]:
                    self.live.pop(identity, None)
                self.live[child] = "exec"
                if not self.launchctl(path, exec_args(body)):
                    self.violation(f"descendant exec {str(path)!r}")
            elif self.root is not None and self.root in owner:
                print(f"G5 responsible exec: {str(path)!r}")
                if path != self.options.click_target:
                    self.violation(f"unexpected responsible exec {str(path)!r}")
            return

        if identity not in self.live:
            if (kind == "open" and self.root is not None and not self.exited
                    and self.options.idle_begin is not None):
                raw_path = body["file"]["path"]
                if raw_path == str(self.options.idle_begin):
                    if self.idle or self.idle_finished:
                        raise AuditError("duplicate idle start marker")
                    self.idle = True
                elif raw_path == str(self.options.idle_end):
                    if not self.idle or self.idle_finished:
                        raise AuditError("idle end without a matching start marker")
                    self.idle = False
                    self.idle_finished = True
            return
        if kind == "fork":
            child = token(body["child"]["audit_token"])
            if child in self.live:
                raise AuditError("duplicate fork token")
            self.live[child] = "fork"
        elif kind == "exit":
            state = self.live.pop(identity)
            if state == "fork":
                self.violation(f"fork without allowed exec (pid {identity[0]})")
            if identity == self.root:
                self.exited = True
        else:
            paths = paths_for(kind, body)
            if self.idle:
                self.violation(f"{kind} file event during idle")
            if kind == "open":
                path = paths[0]
                if path.name.endswith(".bin") and "models" in path.parts[:-1]:
                    self.violation(f"model open {str(path)!r}")
            else:
                for path in paths:
                    if not allowed_write(path, self.options.home, self.options.desktop,
                                         self.options.gpui, self.options.user_temp):
                        self.violation(f"{kind} outside allowlist {str(path)!r}")

    def run(self, stream):
        for line, kind, body, process, identity in records(stream):
            try:
                self.handle(kind, body, process, identity)
            except (KeyError, TypeError, ValueError, AuditError) as error:
                raise AuditError(f"eslogger schema/identity error at line {line} ({kind}): {error}") from error
        if self.root is None or not self.exited:
            raise AuditError("capture lacks the chosen app's matching exec and exit")
        if self.options.idle_begin is not None and not self.idle_finished:
            raise AuditError("capture lacks the complete idle window")
        for identity, state in self.live.items():
            self.violation(f"descendant remained at capture end (pid {identity[0]}, {state})")
        return int(self.violations != 0)


def cap_expired(_signal, _frame):
    raise AuditError("30-minute audit cap exceeded")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--pid", required=True, type=int)
    for name in ("app", "home", "desktop", "gpui", "user-temp"):
        parser.add_argument("--" + name, required=True, type=Path)
    parser.add_argument("--fixture-launchctl", type=Path)
    parser.add_argument("--click-target", type=Path)
    parser.add_argument("--idle-begin", type=Path)
    parser.add_argument("--idle-end", type=Path)
    parser.add_argument("--uid", type=int, default=os.getuid())
    options = parser.parse_args()
    if options.pid <= 1 or any(not getattr(options, name).is_absolute()
                              for name in ("app", "home", "desktop", "gpui", "user_temp")):
        parser.error("expected a positive app PID and absolute paths")
    if (options.idle_begin is None) != (options.idle_end is None):
        parser.error("--idle-begin and --idle-end must be supplied together")
    signal.signal(signal.SIGALRM, cap_expired)
    signal.alarm(CAP_SECONDS)
    try:
        with options.log.open("rb") as stream:
            return Audit(options).run(stream)
    except (AuditError, OSError) as error:
        print(f"G5 error: {error}", file=sys.stderr)
        return 2
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    raise SystemExit(main())
