"""Gate-Mac ES schema probe and a headless launch/idle/quit capture."""

import argparse
from contextlib import contextmanager, nullcontext
import ctypes
import errno
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import sys
import tempfile
import time

from client_audit_log import (
    CAP_SECONDS, EVENTS, MAX_RECORD, cap_expired, exec_args, file_path, paths_for, records,
    responsible, token,
)
from client_audit_scratch import AuditError, terminate

@contextmanager
def capture(directory):
    path = directory / "eslogger.jsonl"
    errors = directory / "eslogger.stderr"
    with path.open("xb") as log, errors.open("xb") as stderr:
        logger = subprocess.Popen(
            ["/usr/bin/sudo", "-n", "/usr/bin/eslogger", "--format", "json", *EVENTS],
            stdin=subprocess.DEVNULL, stdout=log, stderr=stderr, start_new_session=True,
        )
        try:
            yield logger, path
            if logger.poll() is not None:
                raise AuditError(f"eslogger exited ({logger.returncode}); inspect {errors}")
        finally:
            try:
                terminate(logger)
            except OSError as error:
                raise AuditError(f"could not stop the eslogger supervisor: {error}") from error
            if logger.returncode not in {-signal.SIGTERM, 128 + signal.SIGTERM}:
                with errors.open("r", errors="replace") as report:
                    detail = report.read(1024).strip()
                raise AuditError(f"eslogger returned {logger.returncode}; verify noninteractive sudo "
                                 f"and Full Disk Access. {detail}")


def canary(directory):
    """Exercise the SDK fields that the published eslogger examples don't cover."""
    directory.mkdir(mode=0o700)
    src = directory / "probe-start"
    dst = directory / "probe-renamed"
    with src.open("xb") as file:
        file.write(b"schema probe")
    with src.open("rb") as file:
        file.read()
    os.truncate(src, 1)
    src.rename(dst)
    os.link(dst, directory / "probe-linked")
    replacement = directory / "probe-replacement"
    with replacement.open("xb") as file:
        file.write(b"replacement")
    replacement.rename(dst)

    libc = ctypes.CDLL(None, use_errno=True)
    libc.clonefile.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint32]
    if libc.clonefile(os.fsencode(dst), os.fsencode(directory / "probe-cloned"), 0) != 0:
        raise OSError(ctypes.get_errno(), "clonefile schema canary failed")
    dst.unlink()
    child = os.fork()
    if child == 0:
        os.execv("/usr/bin/true", ["/usr/bin/true", str(directory / "probe-exec")])
    _, status = os.waitpid(child, 0)
    if status != 0:
        raise AuditError(f"schema canary exec failed ({status})")


def copyfile_canary(directory):
    src = directory / "probe-copyfile-source"
    src.write_text("copyfile schema probe")
    dst = directory / "probe-copyfile-target"
    # ES reports the XNU syscall, not libc copyfile(3).
    libc = ctypes.CDLL(None, use_errno=True)
    libc.syscall.argtypes = [ctypes.c_int]
    result = libc.syscall(
        227, ctypes.c_char_p(os.fsencode(src)), ctypes.c_char_p(os.fsencode(dst)),
        ctypes.c_int(0o600), ctypes.c_int(0),
    )
    if result != 0:
        code = ctypes.get_errno()
        if code == errno.ENOTSUP:
            return False
        raise OSError(code, "SYS_copyfile schema canary failed")
    return True


def finish_schema_preflight(seen, copyfile_supported):
    expected = set(EVENTS)
    if not copyfile_supported:
        expected.remove("copyfile")
    missing = expected - seen
    if missing:
        raise AuditError("live schema canary lacks: " + ", ".join(sorted(missing)))
    if not copyfile_supported:
        print("G5 copyfile: not provable on this volume (ENOTSUP). "
              "Proven clone and create events cover writes to the same destination.")
    print("G5 live eslogger schema preflight passed")


def await_record(logger, stream, needle):
    until = time.monotonic() + 5
    while time.monotonic() < until:
        if logger.poll() is not None:
            raise AuditError(f"eslogger exited before the capture marker ({logger.returncode})")
        position = stream.tell()
        line = stream.readline(MAX_RECORD + 1)
        if len(line) > MAX_RECORD:
            raise AuditError("oversize eslogger JSON line while waiting for a marker")
        if line.endswith(b"\n"):
            if needle in line:
                return stream.tell()
        else:
            stream.seek(position)
            time.sleep(0.025)
    raise AuditError(f"eslogger did not record the capture marker {needle!r}")


def schema_preflight(logger, path, directory, stream, copyfile_probe):
    # Use the reader's SDK field assumptions on live output before any app launch.
    probe = directory / "schema-probe"
    time.sleep(1)
    check = subprocess.run([sys.executable, "-B", __file__, "--canary", probe],
                           capture_output=True, timeout=5, check=False)
    if check.returncode:
        raise AuditError(f"eslogger schema canary failed: {os.fsdecode(check.stderr).strip()}")
    copyfile_supported = copyfile_canary(copyfile_probe)
    stop = directory / ("probe-end-" + secrets.token_hex(8))
    stop.touch()
    end = await_record(logger, stream, os.fsencode(stop))
    seen = set()
    with path.open("rb") as sample:
        for line, kind, body, parent, _ in records(sample):
            try:
                if kind == "exec":
                    target = body["target"]
                    responsible(parent)
                    responsible(target)
                    token(target["audit_token"])
                    token(target["parent_audit_token"])
                    if file_path(target["executable"]) == Path("/usr/bin/true") and (
                            str(probe / "probe-exec") in exec_args(body)):
                        seen.add(kind)
                elif kind == "fork":
                    token(body["child"]["audit_token"])
                    seen.add(kind)
                elif kind == "exit":
                    seen.add(kind)
                else:
                    encoded = json.dumps(body, ensure_ascii=False).encode()
                    if os.fsencode(probe) in encoded or os.fsencode(copyfile_probe) in encoded:
                        if paths_for(kind, body):
                            seen.add(kind)
            except (KeyError, TypeError, ValueError, AuditError) as error:
                raise AuditError(f"live eslogger schema check, line {line} ({kind}): {error}") from error
            if sample.tell() >= end:
                break
    finish_schema_preflight(seen, copyfile_supported)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    choice = parser.add_mutually_exclusive_group(required=True)
    choice.add_argument("--schema-check", action="store_true")
    choice.add_argument("--canary", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--output", type=Path, help="keep raw evidence in a new private directory")
    parser.add_argument("--copyfile-probe-root", type=Path,
                        help="volume for the disposable SYS_copyfile schema probe")
    args = parser.parse_args()
    if args.canary:
        canary(args.canary)
        return 0
    try:
        if sys.platform != "darwin":
            raise AuditError("Endpoint Security capture requires macOS")
        os.umask(0o077)
        signal.signal(signal.SIGALRM, cap_expired)
        signal.alarm(CAP_SECONDS)
        if args.output:
            output = args.output.resolve()
            output.mkdir(mode=0o700)
            scratch = nullcontext(output)
        else:
            scratch = tempfile.TemporaryDirectory(prefix="gitterm-es-audit-", dir="/private/tmp")
        with scratch as name:
            directory = Path(name)
            with tempfile.TemporaryDirectory(prefix="gitterm-es-copyfile-",
                                             dir=args.copyfile_probe_root or directory) as copy_run, \
                    capture(directory) as (logger, path), path.open("rb") as stream:
                schema_preflight(logger, path, directory, stream, Path(copy_run).resolve())
            return 0
    except (AuditError, OSError, subprocess.SubprocessError) as error:
        print(f"G5 error: {error}", file=sys.stderr)
        return 2
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    raise SystemExit(main())
