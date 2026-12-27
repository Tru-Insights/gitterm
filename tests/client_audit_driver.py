#!/usr/bin/env python3
"""Test the optional release driver's identity checks without querying permissions."""

import ctypes
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest


@unittest.skipUnless(sys.platform == "darwin" and os.environ.get("GITTERM_AUDIT_DRIVER"),
                     "set GITTERM_AUDIT_DRIVER to the compiled Swift driver")
class DriverRefusals(unittest.TestCase):
    def driver(self, *args):
        return subprocess.run([os.environ["GITTERM_AUDIT_DRIVER"], *map(str, args)],
                              capture_output=True, text=True, timeout=5, check=False)

    def assert_refusal(self, result, message):
        self.assertEqual(result.returncode, 2, result)
        self.assertEqual(result.stdout, "")
        self.assertEqual(len(result.stderr.splitlines()), 1, result)
        self.assertIn(message, result.stderr)

    def test_membership_path_hash_and_birth(self):
        driver = Path(os.environ["GITTERM_AUDIT_DRIVER"]).resolve()
        signature = subprocess.run(["/usr/bin/codesign", "-d", "--verbose=4", driver],
                                   capture_output=True, text=True, timeout=5, check=True)
        cdhash = next(line[7:] for line in signature.stderr.splitlines() if line.startswith("CDHash="))
        with tempfile.TemporaryDirectory(dir="/private/tmp") as root,                 subprocess.Popen([driver, "--test-child"], stdin=subprocess.PIPE) as child:
            directory = Path(root)
            membership = directory / "members.json"
            # PROC_PIDTBSDINFO ends in the two uint64_t birth-time fields.
            data = ctypes.create_string_buffer(4096)
            size = ctypes.CDLL("/usr/lib/libproc.dylib").proc_pidinfo(
                child.pid, 3, ctypes.c_uint64(0), data, len(data))
            self.assertGreater(size, 16)
            seconds, microseconds = struct.unpack_from("=QQ", data, size - 16)
            member = {"pid": child.pid, "seconds": seconds, "microseconds": microseconds}

            def run(app=driver, code=cdhash, members=(member,)):
                membership.write_text(json.dumps({"app": str(app), "cdhash": code, "members": members}))
                membership.chmod(0o600)
                return self.driver(child.pid, directory, "check-member")

            result = run()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assert_refusal(run(members=[]), "outside the release audit's live set")
            self.assert_refusal(run(members=[member | {"microseconds": microseconds + 1}]),
                                "outside the release audit's live set")
            self.assert_refusal(run(app="/bin/false"), "does not have the installed executable path")
            self.assert_refusal(run(code="0" * 40), "different running code hash")
            directory.chmod(0o755)
            self.assert_refusal(run(), "release capture directory must be private")

    def test_missing_permission(self):
        self.assert_refusal(self.driver("--test-missing-grant"),
                            "Accessibility permission is required for the gate terminal.")


if __name__ == "__main__":
    unittest.main()
