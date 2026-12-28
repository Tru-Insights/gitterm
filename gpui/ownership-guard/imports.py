"""Check an unexecuted release binary's undefined Mach-O symbols."""
from pathlib import Path
import subprocess
import sys


WATCHED = {
    "FSEventStreamCreate",
    "FSEventStreamCreateRelativeToDevice",
    "listen",
    "accept",
    "accept$NOCANCEL",
    "xpc_connection_create",
    "xpc_connection_create_mach_service",
    "xpc_connection_create_from_endpoint",
    "LSOpenCFURLRef",
    "LSOpenFromURLSpec",
    "LSOpenFromRefSpec",
    "LSOpenURLsWithRole",
}


def check(binary, allowlist):
    allowed = set()
    for line in Path(allowlist).read_text().splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        symbol, _, reason = line.partition(" ")
        if symbol not in WATCHED or symbol in allowed or not reason.strip():
            raise ValueError(f"invalid import allowance: {line!r}")
        allowed.add(symbol)
    output = subprocess.run(["nm", "-u", binary], check=True, text=True, capture_output=True)
    imports = {
        line.strip().removeprefix("_")
        for line in output.stdout.splitlines()
        if line.strip().startswith("_")
    }
    if not imports:
        raise ValueError(f"nm printed no imported symbols for {binary}")
    unexpected = (imports & WATCHED) - allowed
    stale = allowed - imports
    return sorted(unexpected), sorted(stale)


if __name__ == "__main__":
    try:
        unexpected, stale = check(*sys.argv[1:])
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(f"G4 error: {error}")
    for symbol in unexpected:
        print(f"G4 violation: unexpected import {symbol}", file=sys.stderr)
    for symbol in stale:
        print(f"G4 violation: stale import allowance {symbol}", file=sys.stderr)
    sys.exit(2 if unexpected or stale else 0)
