#!/usr/bin/env python3
"""Test Windows packaging profile validation with synthetic inputs."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest


spec = importlib.util.spec_from_file_location(
    "package_sub2api", Path(__file__).with_name("package-sub2api-windows.py")
)
package = importlib.util.module_from_spec(spec)
spec.loader.exec_module(package)


class ProfileTests(unittest.TestCase):
    def check_profile(self, profile, binary=None):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "profile.json"
            path.write_bytes(profile)
            if binary is None:
                binary = b"executable" + profile
            package.validate_profile(path, binary)

    def test_rejects_missing_or_blank_relay_even_if_embedded(self):
        for profile in ({}, {"relay_server": None}, {"relay_server": " "}, {"relay_server": 42}):
            with self.subTest(profile=profile), self.assertRaisesRegex(SystemExit, "fixed relay_server"):
                self.check_profile(json.dumps(profile).encode("utf-8"))

    def test_rejects_executable_built_with_a_different_profile(self):
        profile = b'{"relay_server":"192.0.2.1:8900"}'
        other = b'{"relay_server":"192.0.2.2:8900"}'
        with self.assertRaisesRegex(SystemExit, "does not contain"):
            self.check_profile(profile, b"executable" + other)

    def test_accepts_exact_utf8_profile_with_crlf(self):
        profile = (
            '{\r\n"relay_server":"192.0.2.1:8900",\r\n'
            '"signal_server":"示例.invalid:8900"\r\n}\r\n'
        ).encode("utf-8")
        self.check_profile(profile)

    def test_rejects_invalid_profile_without_exposing_its_contents(self):
        with self.assertRaises(SystemExit) as error:
            self.check_profile(b'{"password":"example-only"')
        self.assertNotIn("example-only", str(error.exception))


if __name__ == "__main__":
    unittest.main()
