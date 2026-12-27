#!/usr/bin/env python3
"""G5 positive and negative controls without Endpoint Security privileges."""

from collections import Counter
import contextlib
import io
import json
import os
from pathlib import Path
import re
import runpy
import socket
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))

from client_audit_allowlist import allowed_write
from client_audit_capture import finish_schema_preflight
from client_audit_log import Audit, AuditError, CAP_SECONDS, EVENTS
from client_audit_release import Probe, ReleaseAudit, SCENARIOS, create_label, run_capture
from client_audit_scratch import own_child, private_environment

idle = runpy.run_path(str(SCRIPTS / "audit-client-idle.py"))
APP = Path("/audit/GitTerm GPUI.app/Contents/MacOS/gitterm-gpui")
HOME = Path("/audit/home")
GPUI = HOME / "gpui"
DESKTOP = HOME / "desktop"
TEMP = Path("/audit/tmp")
UUID = "01234567-abcd-4321-9abc-0123456789ab"
ROOT = 1100
OTHER = 1200


def token(pid, version=1):
    return {"pid": pid, "pidversion": version}


def file(path):
    return {"path": str(path), "path_truncated": False}


def process(identity, parent=None, responsible=None, executable="/usr/bin/true"):
    return {
        "audit_token": identity, "parent_audit_token": parent or token(1),
        "responsible_audit_token": responsible, "executable": file(executable),
    }


def event(kind, data, identity=None, owner=None):
    return kind, data, process(identity or token(ROOT), responsible=owner)


def execute(pid, path, *, before=None, parent=None, responsible=None, argv=None, version=1):
    body = {"target": process(token(pid, version), parent, responsible, path),
            "args": argv if argv is not None else [str(path)]}
    return event("exec", body, before or token(pid))


def close(path):
    return event("close", {"target": file(path), "modified": True})


def trace(*events):
    return [execute(ROOT, APP, before=token(ROOT, 0)), *events, event("exit", {"stat": 0})]


def records(events):
    counts = Counter()
    for number, (kind, body, source) in enumerate(events, 1):
        counts[kind] += 1
        yield {"schema_version": 1, "version": 6, "global_seq_num": number,
               "seq_num": counts[kind], "event": {kind: body}, "process": source}


class SchemaControls(unittest.TestCase):
    def test_copyfile_volume_exception_requires_other_probes(self):
        remaining = set(EVENTS) - {"copyfile"}
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            finish_schema_preflight(remaining, copyfile_supported=False)
        self.assertIn("not provable on this volume (ENOTSUP)", output.getvalue())
        self.assertIn("clone and create", output.getvalue())
        for kind in remaining:
            with self.subTest(kind=kind), self.assertRaisesRegex(AuditError, f"lacks: {kind}"):
                finish_schema_preflight(remaining - {kind}, copyfile_supported=False)
        with self.assertRaisesRegex(AuditError, "lacks: copyfile"):
            finish_schema_preflight(remaining, copyfile_supported=True)


class LogControls(unittest.TestCase):
    def check(self, rows, expected, text="", **options):
        args = SimpleNamespace(pid=ROOT, app=APP, home=HOME, desktop=DESKTOP, gpui=GPUI,
                               user_temp=TEMP, fixture_launchctl=None, click_target=None,
                               idle_begin=None, idle_end=None, uid=501)
        vars(args).update(options)
        output = io.StringIO()
        log = io.BytesIO(b"".join(json.dumps(row).encode() + b"\n" for row in rows))
        with contextlib.redirect_stdout(output):
            if expected == 2:
                with self.assertRaisesRegex(AuditError, text):
                    Audit(args).run(log)
            else:
                self.assertEqual(Audit(args).run(log), expected, output.getvalue())
                self.assertIn(text, output.getvalue())

    def test_allowlist_and_prefix_boundaries(self):
        files = {
            HOME / "Library/Caches/com.cree8.gitterm.gpui/saved": "framework cache",
            HOME / "Library/WebKit/cache": "WebKit",
            HOME / "Library/Saved Application State/com.cree8.gitterm.gpui.savedState/window": "AppKit",
            DESKTOP / "gpui.stderr.log": "W1",
            DESKTOP / "gpui.stderr.log.1": "W1",
            GPUI / "startup-launch": "W2",
            GPUI / "presentation-outbox.json": "W15",
            GPUI / f".presentation-outbox.json.{UUID}.tmp": "W15",
            TEMP / f"gitterm-v6-startup-{UUID}": "W16",
        }
        for path, reason in files.items():
            with self.subTest(path=path):
                self.assertIn(reason, allowed_write(path, HOME, DESKTOP, GPUI, TEMP))
                self.assertIsNone(allowed_write(Path(str(path) + ".extra"), HOME, DESKTOP, GPUI, TEMP)
                                  if path.parent in {DESKTOP, GPUI, TEMP} else
                                  allowed_write(Path(str(path.parent) + "-other") / path.name,
                                                HOME, DESKTOP, GPUI, TEMP))
        self.check(records(trace(*(close(path) for path in files))), 0)

    def test_only_the_empty_crash_folder_passes(self):
        folder = HOME / "Library/Application Support/CrashReporter"
        for path in (folder, folder.parent, folder.parent.parent):
            self.assertIn("crash folder", allowed_write(path, HOME, DESKTOP, GPUI, TEMP))
        for path in (folder / "gitterm-gpui.plist", folder.parent / "other", HOME / "Library/other", HOME):
            self.assertIsNone(allowed_write(path, HOME, DESKTOP, GPUI, TEMP), path)

    def test_sequence_gaps_and_missing_capture_are_errors(self):
        rows = list(records(trace(close(GPUI / "startup-launch"), event("open", {"file": file(TEMP)}))))
        self.check(rows[:1] + rows[2:], 2, "global_seq_num gap")
        rows[-1]["seq_num"] += 2
        many_exits = rows[:2] + [{
            **rows[-1], "global_seq_num": 3, "seq_num": 1, "process": process(token(OTHER))
        }, rows[-1]]
        self.check(many_exits, 2, "seq_num gap for exit")
        self.check(rows[:1], 2, "matching exec and exit")
        del rows[0]["process"]["audit_token"]["pidversion"]
        self.check(rows, 2, "pidversion")

    def test_legacy_effects_are_violations(self):
        log = list(records(trace(
            event("open", {"file": file(HOME / "models/base.bin")}),
            event("fork", {"child": process(token(OTHER))}),
            execute(OTHER, "/audit/preview-agent", before=token(OTHER), parent=token(ROOT), version=2),
            event("exit", {"stat": 0}, token(OTHER, 2)),
            execute(OTHER + 1, "/usr/bin/osascript", parent=token(ROOT)),
            event("exit", {"stat": 0}, token(OTHER + 1)),
            close(DESKTOP / "settings.json"),
            event("create", {"destination_type": 0,
                            "destination": {"existing_file": file(GPUI / ".task-host.lock")}}),
        )))
        for message in ("model open", "preview-agent", "osascript", "settings.json", ".task-host.lock"):
            self.check(log, 1, message)

    def test_responsibility_and_audit_token_reuse(self):
        target = Path("/audit/FakeBrowser")
        allowed = execute(OTHER, target, responsible=token(ROOT))
        independent = execute(ROOT, "/audit/reused-pid", before=token(ROOT, 2),
                              responsible=token(ROOT, 2), version=3)
        self.check(records(trace(allowed, independent)), 0, "responsible exec", click_target=target)
        self.check(records(trace(allowed)), 1, "unexpected responsible exec")
        self.check(records([*trace(), close(DESKTOP / "settings.json")]), 0)

    def test_fork_and_launchctl_vectors(self):
        tool = Path("/audit/fake-launchctl")
        fork = event("fork", {"child": process(token(OTHER))})
        ended = event("exit", {"stat": 0}, token(OTHER, 2))
        service = "gui/501/com.cree8.gitterm.v6.agent"
        plist = HOME / "Library/LaunchAgents/com.cree8.gitterm.v6.agent.plist"
        for vector in (["print", service], ["kickstart", service], ["bootstrap", "gui/501", str(plist)]):
            child = execute(OTHER, tool, before=token(OTHER), parent=token(ROOT), version=2,
                            argv=[str(tool), *vector])
            self.check(records(trace(fork, child, ended)), 0, fixture_launchctl=tool)
            child[1]["args"].append("--extra")
            self.check(records(trace(fork, child, ended)), 1, "descendant exec", fixture_launchctl=tool)
        self.check(records(trace(fork)), 1, "descendant remained")
        self.check(records(trace(fork, event("exit", {"stat": 0}, token(OTHER)))),
                   1, "fork without allowed exec")

    def test_all_mutating_events_fail_outside_allowlist(self):
        root = file("/audit/no")
        path = file("/audit/no/file")
        new_path = {"destination_type": 1, "destination": {"new_path": {"dir": root, "filename": "file"}}}
        for kind, payload in (
            ("create", new_path),
            ("rename", new_path | {"source": file(GPUI / "startup-launch")}),
            ("unlink", {"target": path}),
            ("truncate", {"target": path}),
            ("close", {"modified": True, "target": path}),
            ("link", {"source": path, "target_dir": root, "target_filename": "file"}),
            ("clone", {"source": path, "target_dir": root, "target_name": "file"}),
            ("copyfile", {"source": path, "target_dir": root, "target_name": "file", "target_file": None}),
        ):
            with self.subTest(kind=kind):
                self.check(records(trace(event(kind, payload))), 1, f"{kind} outside allowlist")

    def test_idle_window_rejects_allowlisted_file_activity(self):
        start, stop = TEMP / "start", TEMP / "stop"
        begin = event("open", {"file": file(start)}, token(OTHER))
        end = event("open", {"file": file(stop)}, token(OTHER))
        self.check(records(trace(begin, end)), 0, idle_begin=start, idle_end=stop)
        self.check(records(trace(begin, close(GPUI / "startup-launch"), end)), 1,
                   "file event during idle", idle_begin=start, idle_end=stop)
        self.check(records(trace(begin)), 2, "complete idle window", idle_begin=start, idle_end=stop)

    def test_cap_expires_as_error(self):
        self.assertEqual(CAP_SECONDS, 1800)
        with tempfile.TemporaryDirectory() as run:
            stalled = Path(run) / "stalled.jsonl"
            os.mkfifo(stalled)
            result = subprocess.run([
                sys.executable, "-B", "-c",
                "import client_audit_log as reader; reader.CAP_SECONDS = 1; "
                "raise SystemExit(reader.main())",
                str(stalled), "--pid", str(ROOT), "--app", str(APP), "--home", str(HOME),
                "--desktop", str(DESKTOP), "--gpui", str(GPUI), "--user-temp", str(TEMP),
            ], env=os.environ | {"PYTHONPATH": str(SCRIPTS)}, capture_output=True,
                text=True, timeout=3)
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn("30-minute audit cap exceeded", result.stderr)


@unittest.skipUnless(sys.platform == "darwin", "macOS rootless controls")
class CoverageControls(unittest.TestCase):
    def test_stage9_runtime_coverage(self):
        repo = SCRIPTS.parent
        table = (repo / "gpui/ownership-guard/runtime-coverage.md").read_text()
        sources = repo / "gpui/crates/shell/src"
        tests = set()
        for relative in ("stage4_trace_tests.rs", "stage8_client_audit.rs", "content/client/tests.rs"):
            tests.update(re.findall(r"#\[(?:gpui::)?test\]\s+fn (\w+)", (sources / relative).read_text()))
        states = ("enabled", "unavailable", "outdated", "restarted")
        cells = {}
        names = []
        for row in table.splitlines():
            if not row.startswith("| ") or row.startswith(("| Scenario", "| ---")):
                continue
            scenario, *entries = [item.strip() for item in row.strip("|").split("|")]
            self.assertEqual(len(entries), len(states), scenario)
            names.append(scenario)
            cells.update({f"{scenario}/{state}": item for state, item in zip(states, entries)})
        self.assertEqual(names, [name for name in SCENARIOS if name != "idle"])
        for key, item in cells.items():
            with self.subTest(cell=key):
                if item.startswith("same as "):
                    alias = re.fullmatch(r"same as (.+) \((.+)\)", item)
                    self.assertIsNotNone(alias)
                    self.assertIn(alias[1], cells)
                    self.assertTrue(cells[alias[1]].startswith("`"), "alias must name a trace cell")
                elif item.startswith("release proof"):
                    self.assertRegex(item, r"^release proof \(.+\)$")
                else:
                    self.assertRegex(item, r"^`\w+` \(.+\)$")
                    for name in re.findall(r"`(\w+)`", item):
                        self.assertIn(name, tests)


class ReleaseControls(unittest.TestCase):
    def audit(self):
        audit = ReleaseAudit(APP, ("signed.gpui", "TEAM", "a" * 40), HOME, DESKTOP, GPUI,
                             TEMP, Path("/Applications/Browser"), 1, launched_pid=ROOT)
        return audit

    def app_exec(self, pid=ROOT, version=1):
        row = execute(pid, APP, before=token(pid, version - 1), version=version)
        row[1]["env"] = ["HOME=" + str(HOME), "PRIVATE_TOKEN=never print"]
        target = row[1]["target"]
        target["audit_token"]["euid"] = os.getuid()
        target.update(signing_id="signed.gpui", team_id="TEAM", cdhash="A" * 40,
                      start_time="2026-12-27T12:00:00.123456Z")
        return row

    def handle(self, audit, row, tick=0):
        kind, body, process = row
        audit.handle(kind, body, process,
                     (process["audit_token"]["pid"], process["audit_token"]["pidversion"]), tick)

    def test_identity_and_roots_are_required(self):
        for field, value in (("cdhash", "b" * 40), ("team_id", "OTHER"), ("signing_id", "other")):
            with self.subTest(field=field), self.assertRaisesRegex(AuditError, "differs from G4"):
                row = self.app_exec()
                row[1]["target"][field] = value
                self.handle(self.audit(), row)
        row = self.app_exec()
        row[1]["env"] = ["HOME=/wrong"]
        with self.assertRaisesRegex(AuditError, "different HOME"):
            self.handle(self.audit(), row)

    def test_restart_tracks_both_generations_and_refuses_late_marks(self):
        audit = self.audit()
        with contextlib.redirect_stdout(io.StringIO()) as output:
            self.handle(audit, self.app_exec())
            audit.mark("startup", 1)
            self.handle(audit, self.app_exec(OTHER, 2))
            self.handle(audit, event("exit", {}, token(ROOT)))
            self.handle(audit, event("exit", {}, token(ROOT, 2)))  # unrelated PID reuse
            self.assertEqual(audit.app_tokens(), {(OTHER, 2)})
            audit.mark("quit", 2)
            self.handle(audit, event("exit", {}, token(OTHER, 2)))
            audit.finish(3)
            self.assertEqual(audit.results, {"startup": "proven", "quit": "proven"})
            self.assertNotIn("PRIVATE_TOKEN", output.getvalue())
            self.assertIn("G5 exit app 1200:2", output.getvalue())
            with self.assertRaisesRegex(AuditError, "no audited app lived"):
                audit.mark("idle", 4)

    def test_marked_intervals_require_effects_and_65_seconds(self):
        audit = self.audit()
        with contextlib.redirect_stdout(io.StringIO()):
            self.handle(audit, self.app_exec())
            audit.mark("startup", 1)
            audit.mark("Open in browser", 2)
            audit.mark("Open in browser", 3)
            self.assertEqual(audit.results["Open in browser"], "not proven")
            audit.mark("Start agent", 4)
            launchctl = "/bin/launchctl"
            domain = f"gui/{os.getuid()}/com.cree8.gitterm.v6.agent"
            self.handle(audit, execute(OTHER, launchctl, parent=token(ROOT),
                                       argv=[launchctl, "kickstart", domain]))
            audit.mark("Start agent", 5)
            self.assertEqual(audit.results["Start agent"], "proven")
            audit.mark("idle", 6)
            audit.mark("idle", 65_000_000_005)
            self.assertEqual(audit.results["idle"], "not proven")


    def test_create_markers_and_probe_order(self):
        directory = Path("/probe")
        process_info = process(token(ROOT))
        process_info["audit_token"]["euid"] = os.getuid()

        def created(path):
            return {"destination_type": 1, "destination": {"new_path": {
                "dir": file(path.parent), "filename": path.name,
            }}}

        marker = created(directory / ("0-" + "a" * 24))
        self.assertEqual(create_label("create", marker, process_info, directory), "startup")
        self.assertIsNone(create_label("create", marker, process_info, TEMP))
        source, target = directory / "created", directory / "renamed"
        probe = Probe(directory)
        actor = ROOT, 1
        execution = execute(OTHER, "/usr/bin/true", parent=token(ROOT),
                            argv=["/usr/bin/true", str(directory / "exec")])[1]
        self.assertFalse(probe.observe("exec", execution, (OTHER, 0)))
        self.assertFalse(probe.observe("create", created(source), actor))
        self.assertFalse(probe.observe("rename", created(target) | {"source": file(source)}, actor))
        self.assertFalse(probe.observe("unlink", {"target": file(target)}, actor))
        self.assertTrue(probe.observe("exec", execution, (OTHER, 0)))

    def test_release_capture_probes_and_results(self):
        def created(path):
            row = event("create", {"destination_type": 1, "destination": {"new_path": {
                "dir": file(path.parent), "filename": path.name,
            }}}, token(OTHER))
            row[2]["audit_token"]["euid"] = os.getuid()
            return row

        def probe(directory):
            source, target = directory / "created", directory / "renamed"
            rename = created(target)[1] | {"source": file(source)}
            return [
                created(source),
                event("rename", rename, token(OTHER)),
                event("unlink", {"target": file(target)}, token(OTHER)),
                execute(2020, "/usr/bin/true", parent=token(OTHER),
                        argv=["/usr/bin/true", str(directory / "exec")]),
            ]

        with tempfile.TemporaryDirectory(dir="/private/tmp") as temporary:
            directory = Path(temporary)
            audit = self.audit()
            path = directory / "eslogger.jsonl"
            marks = directory / "marks"
            audit.directory = directory
            publish = [*probe(directory / "start-probe"), self.app_exec()]
            for index, label in enumerate(SCENARIOS):
                publish.append(created(marks / f"{index}-{'a' * 24}"))
                if label == "startup":
                    continue
                if label == "quit":
                    publish.append(event("exit", {}, token(ROOT)))
                    continue
                if label == "Open in browser":
                    publish.append(execute(2021, audit.click_target, responsible=token(ROOT)))
                if label == "Start agent":
                    vector = ["/bin/launchctl", "kickstart", f"gui/{os.getuid()}/com.cree8.gitterm.v6.agent"]
                    publish.append(execute(2022, vector[0], parent=token(ROOT), argv=vector))
                    publish.append(event("exit", {}, token(2022)))
                publish.append(created(marks / f"{index}-{'b' * 24}"))
            publish.append(created(marks / ("finish-" + "c" * 24)))
            publish.extend(probe(directory / "end-probe"))
            payload = [json.dumps(row | {"mach_time": number * 70_000_000_000}) + "\n"
                       for number, row in enumerate(records(publish))]
            path.write_text("".join(payload))

            @contextlib.contextmanager
            def capture_log(_directory):
                yield SimpleNamespace(poll=lambda: None), path

            with mock.patch("client_audit_release.capture", capture_log), \
                    mock.patch("client_audit_release.require_app_closed"), \
                    mock.patch("client_audit_release.Probe.run"), \
                    mock.patch("client_audit_release.time.sleep"), \
                    mock.patch("client_audit_release.subprocess.Popen") as launch, \
                    contextlib.redirect_stdout(io.StringIO()) as output:
                launch.return_value.pid = ROOT
                self.assertEqual(run_capture(audit, {}), 0)
                self.assertEqual(set(audit.results.values()), {"proven"})
                self.assertNotIn("PRIVATE_TOKEN", output.getvalue())
                self.assertEqual(json.loads((directory / "members.json").read_text())["members"], [])
                launch.assert_called_once()
                marks.rmdir()  # Only the simulated eslogger stream created mark events.
                audit = self.audit()
                audit.directory = directory
                path.write_text("".join(payload[:2] + payload[3:]))
                with self.assertRaisesRegex(AuditError, "global_seq_num gap"):
                    run_capture(audit, {})
                launch.assert_called_once()



class IdleControls(unittest.TestCase):
    def test_descendant_sampler(self):
        app = subprocess.Popen(
            ["/bin/sh", "-c", '/bin/sleep 4 & echo ready; wait'], stdout=subprocess.PIPE,
        )
        try:
            self.assertEqual(app.stdout.readline(), b"ready\n")
            result = subprocess.run([SAMPLER, str(os.getpid()), str(app.pid), "1"],
                                    capture_output=True, text=True, timeout=3)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn(f"child process of {app.pid}", result.stdout)
            app.wait(timeout=5)
        finally:
            app.kill()
            app.wait()
            app.stdout.close()

    def test_extended_syscall_tracer(self):
        fixtures = SCRIPTS.parent / "gpui/crates/shell/tests/fixtures"
        with tempfile.TemporaryDirectory(dir="/private/tmp") as root:
            directory = Path(root)
            library = directory / "tracer.dylib"
            binary = directory / "control"
            subprocess.run(["/usr/bin/clang", "-dynamiclib", "-framework", "CoreServices",
                            fixtures / "stage4_write_trace.c", "-o", library],
                           check=True, timeout=30)
            subprocess.run(["/usr/bin/clang", fixtures / "stage9_trace_control.c",
                            "-o", binary], check=True, timeout=30)
            result = subprocess.run([binary], cwd=directory, env=os.environ | {
                "DYLD_INSERT_LIBRARIES": str(library),
            }, capture_output=True, text=True, timeout=5, check=True)
            for operation, name in (
                ("renamex_np-from", "rename-source"), ("renamex_np-to", "rename-target"),
                ("renameatx_np-from", "renameat-source"), ("renameatx_np-to", "renameat-target"),
                ("clonefile-to", "clone-target"), ("clonefileat-to", "cloneat-target"),
                ("fclonefileat-to", "descriptor-clone-target"), ("copyfile-to", "copy-target"),
                ("fcopyfile-to", "descriptor-target"), ("mkdirat", "directory-target"),
                ("linkat-from", "source"), ("linkat-to", "hardlink-target"),
                ("symlinkat-to", "symlink-target"),
                ("ftruncate", "descriptor-target"),
            ):
                with self.subTest(operation=operation):
                    path = directory / name
                    self.assertIn(f"stage8-file\t{operation}\t{path}", result.stderr.splitlines())
                    self.assertIsNone(allowed_write(path, directory, directory, directory, directory))

            with subprocess.Popen([binary, "vfork"], stdout=subprocess.PIPE) as parent:
                self.assertEqual(parent.stdout.readline(), b"ready\n")
                result = subprocess.run([SAMPLER, str(os.getpid()), str(parent.pid), "1"],
                                        capture_output=True, text=True, timeout=2)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(f"child process of {parent.pid}", result.stdout)
                self.assertIn('("sleep")', result.stdout)
                self.assertEqual(parent.wait(timeout=3), 0)

    def test_foreign_pid_and_home_are_refused(self):
        with tempfile.TemporaryDirectory() as root:
            scratch = Path(root).resolve()
            env = private_environment(scratch)
            with subprocess.Popen(["/bin/sleep", "3"]) as child:
                try:
                    own_child(child, env, scratch)
                    with self.assertRaisesRegex(AuditError, "HOME is outside"):
                        own_child(child, env | {"HOME": "/"}, scratch)
                    mock = SimpleNamespace(poll=lambda: None, pid=os.getpid())
                    with self.assertRaisesRegex(AuditError, "is not the audit's live child"):
                        own_child(mock, env, scratch)
                finally:
                    child.terminate()

    def test_tcp_udp_and_unix_listeners(self):
        with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="ga-") as run:
            for family, kind, address, expected in (
                (socket.AF_INET, socket.SOCK_STREAM, ("127.0.0.1", 0), "TCP listener"),
                (socket.AF_INET, socket.SOCK_DGRAM, ("127.0.0.1", 0), "bound UDP socket"),
                (socket.AF_UNIX, socket.SOCK_STREAM, run + "/test.sock", "bound UNIX socket"),
            ):
                with self.subTest(expected=expected), socket.socket(family, kind) as sock:
                    sock.bind(address)
                    if kind == socket.SOCK_STREAM:
                        sock.listen(1)
                    self.assertEqual(idle["listener"](os.getpid()), expected)
        self.assertIsNone(idle["listener"](os.getpid()))

    def test_home_difference(self):
        with tempfile.TemporaryDirectory() as run:
            home = Path(run)
            before = idle["snapshot"](home)
            (home / "settings.json").write_text("{}")
            after = idle["snapshot"](home)
            self.assertEqual(set(after) - set(before), {home / "settings.json"})
            self.assertIsNone(allowed_write(home / "settings.json", home, home, home, home))


if __name__ == "__main__":
    SAMPLER = sys.argv.pop(1) if len(sys.argv) > 1 else None
    if not SAMPLER:
        unittest.main(defaultTest=("SchemaControls", "LogControls", "CoverageControls", "ReleaseControls"))
    else:
        unittest.main()
