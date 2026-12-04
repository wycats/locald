"""Qualify a fresh hosted Mac; never run setup on a developer's machine.

This establishes an environment for a later upgrade/downgrade rehearsal. It
does not claim that replacing an older release or recovering a stuck launch
has been tested. Reports contain fixture output and public metadata, never CA
private keys, the runner environment, or copied everyday project state.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

EXPECTED_TREE = "754769acdd6f6463cacffdfdc5327773b2e14680"
EXPECTED_BINARY = "187129d053d9a943c66899e4a2772ca173502dc8f2d277a2dbfb96e3a1da952e"
EXPECTED_ARCHIVE = "6ded62c4eea846a9a328f7d962c5596c3b0fcfa6d8992e5ecba2130e0c61f710"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact", required=True, type=Path)
    parser.add_argument("--report", required=True, type=Path)
    parser.add_argument("--install", action="store_true")
    args = parser.parse_args()
    # Guard before creating files or invoking commands. A user-set HOME is not
    # isolation from the helper, Keychain, hosts file or privileged ports.
    if not (platform.system() == "Darwin"
            and platform.machine() == "arm64"
            and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
            and os.environ.get("GITHUB_REPOSITORY") == "wycats/locald"):
        raise SystemExit("Requires a fresh GitHub-hosted arm64 Mac; no action taken")

    args.report.mkdir(parents=True, exist_ok=False)
    report = {"status": "checking", "system": platform.platform(),
              "image": {key: os.environ.get(key) for key in
                        ("ImageOS", "ImageVersion", "RUNNER_ARCH")},
              "run": os.environ["GITHUB_RUN_ID"], "checks": [],
              "setupAttempted": False, "upgradeRehearsed": False,
              "rollbackRehearsed": False}

    def save():
        (args.report / "result.json").write_text(json.dumps(report, indent=2) + "\n")

    def run(label, command, timeout=15, required=True, retain=True, cwd=None):
        started = time.monotonic()
        entry = {"check": label, "command": list(map(str, command))}
        report["checks"].append(entry)
        save()
        try:
            result = subprocess.run(command, cwd=cwd, capture_output=True,
                                    text=True, timeout=timeout)
            entry.update(exitCode=result.returncode,
                         elapsedSeconds=round(time.monotonic() - started, 3))
            if retain:
                (args.report / (label + ".stdout")).write_text(result.stdout)
                (args.report / (label + ".stderr")).write_text(result.stderr)
            save()
            if required and result.returncode:
                raise RuntimeError(f"{label} failed ({result.returncode})")
            return result
        except subprocess.TimeoutExpired as error:
            entry.update(timedOut=True,
                         elapsedSeconds=round(time.monotonic() - started, 3))
            if retain:
                for stream in ("stdout", "stderr"):
                    data = getattr(error, stream) or b""
                    if isinstance(data, bytes):
                        data = data.decode("utf-8", errors="replace")
                    (args.report / (label + "." + stream)).write_text(data)
            save()
            raise RuntimeError(f"{label} exceeded its {timeout}s deadline") from None

    binary = None
    try:
        uid = os.getuid()
        console_uid = Path("/dev/console").stat().st_uid
        report.update(uid=uid, consoleUid=console_uid)
        save()
        if uid == 0 or uid != console_uid:
            raise RuntimeError("Runner is not the active non-root console owner")
        run("console-launch-domain", ["/bin/launchctl", "print", f"gui/{uid}"],
            retain=False)
        sudo = run("sudo", ["/usr/bin/sudo", "-n", "/usr/bin/id", "-u"])
        if sudo.stdout.strip() != "0":
            raise RuntimeError("Passwordless sudo did not establish root")
        if not Path("/Library/Keychains/System.keychain").is_file():
            raise RuntimeError("System Keychain is unavailable")
        for path in [Path("/Library/PrivilegedHelperTools/com.locald.helper"),
                     Path.home() / "Library/LaunchAgents/com.locald.agent.plist",
                     Path.home() / "Library/Application Support/locald",
                     Path.home() / "Library/Application Support/com.locald.locald"]:
            if path.exists():
                raise RuntimeError(f"Runner already has locald state: {path}")
        run("privileged-ports", ["/usr/bin/sudo", "-n", sys.executable, "-c",
            "import socket; handles=[]\n"
            "for port in (80,443):\n"
            " s=socket.socket(); s.bind(('0.0.0.0',port)); handles.append(s)\n"
            "print('Ports 80 and 443 can be bound; releasing both')"])

        manifest = json.loads((args.artifact / "artifact.json").read_text())
        archive = args.artifact / "locald-macos-aarch64.tar.gz"
        if hashlib.sha256(archive.read_bytes()).hexdigest() != EXPECTED_ARCHIVE:
            raise RuntimeError("Candidate archive differs from qualified bytes")
        if manifest["checkout"]["tree"] != EXPECTED_TREE:
            raise RuntimeError("Candidate source tree does not match merged #161")
        target = Path(tempfile.mkdtemp(prefix="locald-env-bin-"))
        binary = target / "locald"
        with tarfile.open(archive, "r:gz") as bundle:
            member = bundle.getmember("locald")
            if not member.isfile():
                raise RuntimeError("Candidate is not a regular executable")
            data = bundle.extractfile(member).read()
            if hashlib.sha256(data).hexdigest() != EXPECTED_BINARY:
                raise RuntimeError("Candidate executable differs from qualified bytes")
            binary.write_bytes(data)
            binary.chmod(0o755)
        report["candidate"] = {"tree": EXPECTED_TREE, "sha256": EXPECTED_BINARY,
                               "path": str(binary)}
        run("signature", ["/usr/bin/codesign", "--verify", "--strict", str(binary)])
        run("signature-description", ["/usr/bin/codesign", "-dvv", str(binary)])
        run("architecture", ["/usr/bin/lipo", "-archs", str(binary)])
        report["status"] = "preflight passed"
        save()
        if not args.install:
            return

        report["setupAttempted"] = True
        save()
        run("setup", ["/usr/bin/sudo", "-n", str(binary), "admin", "setup"], 180)
        run("doctor", [str(binary), "doctor", "--json"], 30)
        run("installed-launch-agent", ["/bin/launchctl", "print",
                                       f"gui/{uid}/com.locald.agent"], retain=False)
        fixture = Path(tempfile.mkdtemp(prefix="locald-env-app-"))
        (fixture / "index.html").write_text("locald-disposable-mac-qualified\n")
        command = f"{sys.executable} -m http.server $PORT --bind 127.0.0.1"
        config = ('[project]\nname = "mac-environment-check"\n\n'
                  '[services.web]\ncommand = ' + json.dumps(command) + '\n')
        (fixture / "locald.toml").write_text(config)
        run("fixture-up", [str(binary), "up", str(fixture)], 45)
        run("fixture-pin", [str(binary), "pin", str(fixture)], 10)
        response = run("trusted-https", ["/usr/bin/curl", "--fail", "--silent",
                       "--show-error", "--max-time", "10",
                       "https://mac-environment-check.localhost/"], 15)
        if response.stdout != "locald-disposable-mac-qualified\n":
            raise RuntimeError("Trusted HTTPS returned the wrong application")
        run("fixture-pause", [str(binary), "stop"], 15, cwd=fixture)
        report["status"] = "qualified for upgrade and rollback rehearsal"
    except Exception as error:
        report["status"] = "not qualified"
        report["reason"] = str(error)
    finally:
        if report["setupAttempted"] and binary:
            try:
                # The whole OS is disposable. Stop only the agent and daemon
                # installed by this run; leave helper/trust for VM disposal.
                run("cleanup-agent", ["/bin/launchctl", "bootout",
                                      f"gui/{os.getuid()}/com.locald.agent"],
                    required=False, retain=False)
                run("cleanup-daemon", [str(binary), "server", "shutdown"], 15)
            except Exception as error:
                report["cleanupError"] = str(error)
                report["status"] = "not qualified"
            logs = Path.home() / "Library/Application Support/locald/daemon"
            if logs.is_dir():
                destination = args.report / "daemon-logs"
                destination.mkdir()
                for source in logs.glob("launch-*.log"):
                    shutil.copy2(source, destination / source.name)
        save()
        print(json.dumps(report, indent=2))
    if report["status"] != "qualified for upgrade and rollback rehearsal":
        raise SystemExit(1)


if __name__ == "__main__":
    main()
