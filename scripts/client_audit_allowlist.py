"""Filesystem exceptions shared by the ES reader and the rootless audit."""

import os
import re
from pathlib import Path

UUID = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"


def allowed_write(path, home, desktop, gpui, user_temp):
    path = Path(os.path.normpath(path))
    for prefix, reason in (
        (home / "Library/Caches/com.cree8.gitterm.gpui", "framework cache"),
        (home / "Library/WebKit", "WebKit framework state"),
        (home / "Library/Saved Application State/com.cree8.gitterm.gpui.savedState",
         "AppKit window restoration"),
    ):
        if path.is_relative_to(prefix):
            return reason

    # Seen once, empty, while AppKit started and before any crash could be
    # written. Only the folder and its parents pass; anything inside fails.
    crash_folder = home / "Library/Application Support/CrashReporter"
    if path in {crash_folder, crash_folder.parent, crash_folder.parent.parent}:
        return "empty system crash folder"

    if path.parent == desktop and path.name in {"gpui.stderr.log", "gpui.stderr.log.1"}:
        return "W1 scoped stderr log and rotation"
    if path.parent == gpui:
        if path.name == "startup-launch":
            return "W2 Safe Mode launch marker"
        if (path.name == "presentation-outbox.json"
                or re.fullmatch(r"\.presentation-outbox\.json\." + UUID + r"\.tmp", path.name)):
            return "W15 presentation outbox and atomic staging"

    if path.parent == user_temp and re.fullmatch(r"gitterm-v6-startup-" + UUID, path.name):
        return "W16 startup retry marker"
    return None
