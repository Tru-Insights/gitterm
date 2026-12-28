"""Check direct host dependency edges in Cargo's normal/build graph."""
from pathlib import Path
import re
import sys


FORBIDDEN = {
    "gitterm-core": {"agent-host", "claude-native-host", "acp-host", "legacy-iced-host", "stt-inference"},
    "gitterm-browser": {"agent-host"},
    "gitterm-terminal": {"test-local-pty"},
}
HOST_DEPENDENCIES = {"notify", "warp", "axum", "whisper-rs", "whisper-rs-sys"}
WHISPER = {"whisper-rs", "whisper-rs-sys"}
LINE = re.compile(r"^(\d+)([\w-]+) v[^|]+\|([^\s]*)(?: \(\*\))?$")


def check(lines, root):
    names = set()
    stack = []
    violations = set()
    for line in lines:
        if not line:
            continue
        match = LINE.fullmatch(line)
        if match is None:
            raise ValueError(f"unexpected cargo tree line: {line!r}")
        depth, name, features = match.groups()
        depth = int(depth)
        if depth > len(stack):
            raise ValueError(f"unexpected cargo tree depth: {line!r}")
        stack[depth:] = []
        names.add(name)
        selected = set(features.split(","))
        if root != "gitterm-mobile":
            for feature in sorted(selected & FORBIDDEN.get(name, set())):
                violations.add(f"{name} enables {feature}")
            if stack and stack[-1] in {"gitterm-core", "gitterm-browser"} and name in HOST_DEPENDENCIES:
                violations.add(f"{stack[-1]} -> {name}")
            if name in WHISPER:
                violations.add(f"desktop graph links {name}")
        elif name in WHISPER | {"cpal"}:
            violations.add(f"mobile graph links {name}")
        stack.append(name)
    if root not in names:
        raise ValueError(f"cargo tree did not print {root}")
    if root == "gitterm-gpui" and not FORBIDDEN.keys() <= names:
        raise ValueError("desktop graph is missing a core, browser or terminal package")
    return sorted(violations)


if __name__ == "__main__":
    try:
        violations = check(Path(sys.argv[2]).read_text().splitlines(), sys.argv[1])
    except (OSError, ValueError) as error:
        sys.exit(f"G1 error: {error}")
    for violation in violations:
        print(f"G1 violation: {violation}", file=sys.stderr)
    sys.exit(2 if violations else 0)
