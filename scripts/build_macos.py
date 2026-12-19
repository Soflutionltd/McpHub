#!/usr/bin/env python3
"""Build a signed, notarized McpHub on macOS, then optionally install those exact bytes."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
IDENTIFIER = "com.soflution.mcphub"
TEAM = "TB8CC687M3"
REQUIREMENT = (
    f'=identifier "{IDENTIFIER}" and anchor apple generic and '
    'certificate 1[field.1.2.840.113635.100.6.2.6] exists and '
    'certificate leaf[field.1.2.840.113635.100.6.1.13] exists and '
    f'certificate leaf[subject.OU] = "{TEAM}"'
)


def run(*args, capture=False, **options):
    return subprocess.run(
        args, check=True, cwd=ROOT, text=True,
        stdout=subprocess.PIPE if capture else None, **options
    ).stdout


def verify(binary):
    run("codesign", "--verify", "--strict", "-R", REQUIREMENT, binary)


def verify_ticket(binary):
    # The ticket may take a moment to propagate after acceptance. Never submit twice.
    for delay in (0, 3, 10, 20, 30):
        if delay:
            time.sleep(delay)
        try:
            run("codesign", "--verify", "--strict", "--check-notarization", "-R",
                REQUIREMENT + " and notarized", binary, stderr=subprocess.PIPE, timeout=60)
            return
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            continue
    raise RuntimeError("The Apple ticket is not yet verifiable. The installed binary is unchanged.")


def fingerprint(binary):
    with binary.open("rb") as stream:
        return hashlib.sha256(stream.read()).digest()


def publish(binary, destination, expected):
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as stage:
        candidate = Path(stage) / "McpHub"
        shutil.copyfile(binary, candidate)
        candidate.chmod(0o700)
        verify(candidate)
        if fingerprint(candidate) != expected:
            raise RuntimeError("The executable changed after signing. Installation refused.")
        os.replace(candidate, destination)


def credentials():
    profile = os.environ.get("MCPHUB_NOTARY_PROFILE", "").strip()
    if profile:
        return ["--keychain-profile", profile]
    # Only public identifiers. The Apple tools open the existing private key directly.
    reference = Path.home() / ".McpHub" / "notary.json"
    if not reference.is_file():
        raise RuntimeError("Missing McpHub notary reference or MCPHUB_NOTARY_PROFILE.")
    if reference.is_symlink() or reference.stat().st_uid != os.getuid():
        raise RuntimeError("Unexpected notary reference owner or symlink.")
    config = json.loads(reference.read_text())
    key_id, issuer = config["keyId"], config["issuer"]
    if (config["team"] != TEAM or not re.fullmatch(r"[A-Z0-9]{10}", key_id)
            or not re.fullmatch(r"[a-fA-F0-9]{8}(?:-[a-fA-F0-9]{4}){3}-[a-fA-F0-9]{12}", issuer)):
        raise RuntimeError("Unexpected notary team or invalid key reference.")
    key = Path.home() / ".appstoreconnect" / "private_keys" / f"AuthKey_{key_id}.p8"
    if key.is_symlink() or not key.is_file() or key.stat().st_uid != os.getuid():
        raise RuntimeError("Expected an existing Apple key owned by this user.")
    return ["--key", str(key), "--key-id", key_id, "--issuer", issuer]


def preflight():
    if platform.system() != "Darwin":
        raise RuntimeError("A local Mac is required.")
    auth = credentials()
    # Authenticate before starting Cargo. Never print submission history or credentials.
    try:
        run("xcrun", "notarytool", "history", *auth,
            "--output-format", "json", capture=True, timeout=60, stderr=subprocess.PIPE)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
        raise RuntimeError("Apple notary service unavailable. Check the profile and connection.") from exc

    return auth


def notarize(binary, auth):
    verify(binary)
    expected = fingerprint(binary)
    with tempfile.TemporaryDirectory(prefix="mcphub-submit-") as stage:
        archive = Path(stage) / "McpHub.zip"
        run("ditto", "-c", "-k", "--norsrc", "--noextattr", binary, archive)
        try:
            response = json.loads(run(
                "xcrun", "notarytool", "submit", archive, *auth, "--wait",
                "--timeout", "30m", "--output-format", "json", capture=True,
                stderr=subprocess.PIPE, timeout=2100
            ))
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
            raise RuntimeError("Apple submission failed or timed out. Check notary history before retrying.") from exc
        submission = response.get("id")
        if response.get("status") != "Accepted" or not submission:
            raise RuntimeError(f"Apple did not accept the submission ({submission or 'no ID'}).")
        try:
            report = json.loads(run("xcrun", "notarytool", "log", submission, *auth,
                                    capture=True, stderr=subprocess.PIPE, timeout=90))
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
            raise RuntimeError(f"Could not retrieve Apple's ticket for {submission}.") from exc
        if (report.get("jobId") != submission or report.get("status") != "Accepted"
                or report.get("sha256") != fingerprint(archive).hex()
                or not report.get("ticketContents")):
            raise RuntimeError(f"No matching Apple ticket for the submitted archive ({submission}).")
        if fingerprint(binary) != expected:
            raise RuntimeError("The executable changed during notarization.")
        print(f"Apple accepted {submission}. Checking the ticket on this Mac.", flush=True)
        verify_ticket(binary)
        return expected


def build(install_dir=None):
    auth = preflight()
    identity = os.environ.get("SIGN_ID") or f"Developer ID Application: Soflution ltd ({TEAM})"
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1",
                              "--no-deps", capture=True))
    target = Path(metadata["target_directory"])
    # Set the target explicitly so Cargo's output path is unambiguous with cross-target configs.
    host = {"arm64": "aarch64-apple-darwin", "x86_64": "x86_64-apple-darwin"}
    triple = os.environ.get("CARGO_BUILD_TARGET") or host.get(platform.machine())
    if triple not in host.values():
        raise RuntimeError("Expected an Apple Silicon or Intel macOS target.")
    run("cargo", "build", "--release", "--locked", "--bin", "McpHub", "--target", triple)
    output = target / triple / "notarized" / "McpHub"
    with tempfile.TemporaryDirectory(prefix="mcphub-notary-") as stage:
        binary = Path(stage) / "McpHub"
        # Cargo can hard-link its output to the incremental cache. Never sign it in place.
        shutil.copyfile(target / triple / "release" / "McpHub", binary)
        binary.chmod(0o700)
        run("codesign", "--force", "--sign", identity, "--identifier", IDENTIFIER,
            "--options", "runtime", "--timestamp", binary)
        expected = notarize(binary, auth)
        # Apple does not support stapling a ticket to a standalone Mach-O.
        publish(binary, output, expected)
        if install_dir is not None:
            publish(binary, install_dir / "McpHub", expected)
        print(f"Notarized executable: {output}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--install-dir", type=Path)
    try:
        build(parser.parse_args().install_dir)
    except (OSError, RuntimeError, subprocess.SubprocessError, ValueError, KeyError) as error:
        sys.exit(f"McpHub build failed: {error}")
