"""Isolated macOS build tests. No private key, Apple upload, or real installation."""
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import build_macos as release


class MacRelease(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.install = self.root / "install dir"
        self.install.mkdir()
        self.live = self.install / "McpHub"
        self.live.write_bytes(b"previous")
        self.triple = "aarch64-apple-darwin"
        self.raw = self.root / self.triple / "release" / "McpHub"
        self.output = self.raw.parent.parent / "notarized" / "McpHub"
        self.status = "Accepted"
        self.failure = None
        self.commands = []
        self.signatures = 0
        self.verifications = 0
        for context in (
            patch.dict(os.environ, {"HOME": str(self.root), "MCPHUB_NOTARY_PROFILE": "test-profile",
                                    "CARGO_BUILD_TARGET": self.triple}, clear=True),
            patch.object(release.time, "sleep"),
            patch.object(release.platform, "system", return_value="Darwin"),
            patch.object(release, "run", side_effect=self.run_tool),
            patch("sys.stdout", new_callable=io.StringIO),
        ):
            context.start()
            self.addCleanup(context.stop)

    def run_tool(self, *args, **kwargs):
        command = args[2] if args[0] == "xcrun" else args[0]
        self.commands.append(command)
        self.assertEqual(self.live.read_bytes(), b"previous")
        if self.failure == command:
            raise subprocess.CalledProcessError(1, args)
        if command in ("history", "submit", "log"):
            self.assertEqual(args[args.index("--keychain-profile") + 1], "test-profile")
        if command == "cargo":
            if args[1] == "metadata":
                return json.dumps({"target_directory": str(self.root)})
            self.assertIn("--locked", args)
            self.raw.parent.mkdir(parents=True)
            self.raw.write_bytes(b"raw")
        elif command == "codesign":
            if "--sign" in args:
                self.signatures += 1
                self.assertIn("--timestamp", args)
                self.assertIn("runtime", args)
                self.assertIn("com.soflution.mcphub", args)
                self.assertNotEqual(args[args.index("--sign") + 1], "-")
                args[-1].write_bytes(b"signed")
            else:
                self.verifications += 1
                self.assertIn("--strict", args)
                if "--check-notarization" in args:
                    self.assertIn(release.REQUIREMENT + " and notarized", args)
                    if self.failure == "no-ticket":
                        raise subprocess.CalledProcessError(1, args)
                else:
                    self.assertIn(release.REQUIREMENT, args)
        elif command == "ditto":
            self.staged = args[-2]
            with zipfile.ZipFile(args[-1], "w") as archive:
                archive.write(args[-2], "McpHub")
        elif command == "submit":
            self.assertIn("--wait", args)
            self.assertIn("--timeout", args)
            self.assertEqual(self.signatures, 1)
            self.assertEqual(self.verifications, 1)
            with zipfile.ZipFile(args[3]) as archive:
                self.assertEqual(archive.namelist(), ["McpHub"])
                self.assertEqual(archive.read("McpHub"), b"signed")
            self.digest = hashlib.sha256(args[3].read_bytes()).hexdigest()
            if self.failure == "tamper":
                self.staged.write_bytes(b"tampered")
            return json.dumps({"id": "test-id", "status": self.status})
        elif command == "log":
            digest = "wrong" if self.failure == "mismatch" else self.digest
            return json.dumps({"jobId": "test-id", "status": "Accepted", "sha256": digest,
                               "ticketContents": [{"path": "McpHub.zip/McpHub"}]})
        elif command != "history":
            self.fail(f"Unexpected tool {args}")

    def test_install_only_accepted_bytes(self):
        release.build(self.install)
        self.assertEqual(self.raw.read_bytes(), b"raw")
        self.assertEqual(self.output.read_bytes(), b"signed")
        self.assertEqual(self.live.read_bytes(), b"signed")
        self.assertEqual(self.signatures, 1)
        self.assertEqual(self.verifications, 4)
        self.assertEqual(self.commands.count("submit"), 1)

    def test_build_only(self):
        release.build()
        self.assertEqual(self.output.read_bytes(), b"signed")
        self.assertEqual(self.live.read_bytes(), b"previous")

    def test_credentials_fail_before_build(self):
        self.failure = "history"
        with self.assertRaises(RuntimeError):
            release.build(self.install)
        self.assertEqual(self.commands, ["history"])
        del os.environ["MCPHUB_NOTARY_PROFILE"]
        with self.assertRaises(RuntimeError):
            release.build(self.install)
        self.assertEqual(self.commands, ["history"])

    def test_missing_ticket_does_not_resubmit(self):
        self.failure = "no-ticket"
        with self.assertRaisesRegex(RuntimeError, "not yet verifiable"):
            release.build(self.install)
        self.assertEqual(self.commands.count("submit"), 1)
        self.assertEqual(self.live.read_bytes(), b"previous")

    def test_wrong_archive(self):
        self.failure = "mismatch"
        with self.assertRaisesRegex(RuntimeError, "ticket"):
            release.build(self.install)
        self.assertEqual(self.live.read_bytes(), b"previous")

    def test_apple_reference_and_team(self):
        del os.environ["MCPHUB_NOTARY_PROFILE"]
        ref = self.root / ".McpHub/notary.json"
        ref.parent.mkdir()
        config = {"keyId": "EXAMPLE123", "team": release.TEAM,
                  "issuer": "00000000-0000-0000-0000-000000000000"}
        ref.write_text(json.dumps(config))
        with self.assertRaisesRegex(RuntimeError, "existing Apple key"):
            release.credentials()
        key = self.root / ".appstoreconnect/private_keys/AuthKey_EXAMPLE123.p8"
        key.parent.mkdir(parents=True)
        key.touch()
        self.assertEqual(release.credentials()[1], str(key))
        config["team"] = "UNEXPECTED"
        ref.write_text(json.dumps(config))
        with self.assertRaisesRegex(RuntimeError, "team"):
            release.credentials()

    def test_rejection(self):
        self.status = "Invalid"
        with self.assertRaisesRegex(RuntimeError, "test-id"):
            release.build(self.install)
        self.assertFalse(self.output.exists())
        self.assertEqual(self.live.read_bytes(), b"previous")

    def test_changed_binary(self):
        self.failure = "tamper"
        with self.assertRaisesRegex(RuntimeError, "changed"):
            release.build(self.install)
        self.assertEqual(self.live.read_bytes(), b"previous")

    def test_unsigned_not_submitted(self):
        self.failure = "codesign"
        with self.assertRaises(subprocess.CalledProcessError):
            release.build(self.install)
        self.assertNotIn("submit", self.commands)
        self.assertEqual(self.live.read_bytes(), b"previous")

    def test_submission_error(self):
        self.failure = "submit"
        with self.assertRaisesRegex(RuntimeError, "submission failed"):
            release.build(self.install)
        self.assertEqual(self.live.read_bytes(), b"previous")


if __name__ == "__main__":
    unittest.main()
