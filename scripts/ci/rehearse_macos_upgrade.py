"""Rehearse real installation changes only inside a fresh hosted Mac.

The unmodified old/candidate artifacts exercise normal setup and downgrade.
A separately identified constructor-stalled image exercises the candidate's
supervisor. Never copy real project state, CA keys, or PIDs into this fixture.
"""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time


INPUTS = {
    "old": ("495a1348a0687c5e49cb41eb18b93aedb66a6850",
            "15a9726a9433158625fc3fe43fdc7bf247c09b57",
            "e3476aa11147abe5c6c3be3163c6039aa0ce5beee0577ef0538ca8567267b0fa",
            "5262871481de81ba8b8976841ea1d3ca7842d073c969f15cd84d861cd71c6bfd"),
    "candidate": ("d23cde649c666f984fedaf89e02bd713db6a57f8",
                  "754769acdd6f6463cacffdfdc5327773b2e14680",
                  "6781b8e083198bac72abdb67766cb14e50a8de3f1ef2aa4262d3c68c535a4065",
                  "b172e38a856f953ea1f482e8f23db62a6b1186685a217164a23c61fbc7a0f730"),
}


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--old", required=True, type=Path)
    parser.add_argument("--candidate", required=True, type=Path)
    parser.add_argument("--report", required=True, type=Path)
    args = parser.parse_args()
    if not (platform.system() == "Darwin" and platform.machine() == "arm64"
            and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
            and os.environ.get("GITHUB_REPOSITORY") == "wycats/locald"
            and os.getuid() != 0 and Path("/dev/console").stat().st_uid == os.getuid()):
        raise SystemExit("Requires a fresh hosted arm64 Mac with its console owner")
    for variable in ("LOCALD_SOCKET", "LOCALD_SANDBOX_ACTIVE", "LOCALD_SANDBOX_NAME"):
        if variable in os.environ:
            raise SystemExit("Unexpected locald isolation override: " + variable)

    home = Path.home()
    data = home / "Library/Application Support/com.locald.locald"
    support = home / "Library/Application Support/locald"
    plist = home / "Library/LaunchAgents/com.locald.agent.plist"
    service = f"gui/{os.getuid()}/com.locald.agent"
    for path in (data, support, plist, Path("/Library/PrivilegedHelperTools/com.locald.helper")):
        if path.exists():
            raise SystemExit("Not a fresh locald environment: " + str(path))
    args.report.mkdir(parents=True, exist_ok=False)
    root = Path(tempfile.mkdtemp(prefix="locald-rehearsal-")).resolve()
    installed = root / "installed/locald"
    installed.parent.mkdir()
    report = {"status": "running", "system": platform.platform(),
              "run": os.environ["GITHUB_RUN_ID"], "root": str(root),
              "image": os.environ.get("ImageVersion"), "commands": [],
              "checks": [], "measurements": {}, "inputs": {}}
    deadline = None
    setup_attempted = False
    agent_loaded = False
    sentinel = None
    binaries = {}
    fixtures = {}
    saved_hashes = {}
    ca_hash = None
    paused = set()
    drafts = set()
    held_state = []
    held_control = None
    last_identity = None
    installed_kind = None

    def save():
        (args.report / "result.json").write_text(json.dumps(report, indent=2) + "\n")

    def check(label, **details):
        report["checks"].append({"check": label, **details})
        save()
        print(label, flush=True)

    def run(label, command, timeout=20, cwd=None, required=True):
        nonlocal deadline
        remaining = deadline - time.monotonic() if deadline else timeout
        if remaining <= 0:
            raise RuntimeError("Overall phase deadline expired before " + label)
        timeout = min(timeout, remaining)
        started = time.monotonic()
        entry = {"label": label, "command": list(map(str, command)),
                 "startedAt": time.time(), "timeoutSeconds": round(timeout, 3)}
        report["commands"].append(entry)
        save()
        stdout, stderr = "", ""
        process = None
        timer = None
        try:
            process = subprocess.Popen(command, cwd=cwd, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE, text=True)
            entry["pid"] = process.pid
            def sample_if_running():
                if process.poll() is None:
                    try:
                        subprocess.run(["/usr/bin/sample", str(process.pid), "1", "1", "-file",
                                        str(args.report / (label + ".sample.txt"))],
                                       capture_output=True, timeout=3)
                    except subprocess.SubprocessError:
                        pass
            timer = threading.Timer(5, sample_if_running)
            timer.daemon = True
            timer.start()
            stdout, stderr = process.communicate(timeout=timeout)
            result = subprocess.CompletedProcess(command, process.returncode, stdout, stderr)
            entry["exitCode"] = process.returncode
        except subprocess.TimeoutExpired as error:
            entry["timedOut"] = True
            stdout, stderr = error.stdout or b"", error.stderr or b""
            process.kill()
            process.wait(timeout=2)
            raise RuntimeError(label + " exceeded its external deadline") from None
        finally:
            if timer:
                timer.cancel()
            entry["elapsedSeconds"] = round(time.monotonic() - started, 3)
            for name, content in (("stdout", stdout), ("stderr", stderr)):
                if isinstance(content, bytes):
                    content = content.decode("utf-8", errors="replace")
                (args.report / f"{label}.{name}").write_text(content)
            save()
        if required and result.returncode:
            raise RuntimeError(f"{label} failed with exit {result.returncode}")
        return result

    def until(label, probe, timeout=20):
        end = min(time.monotonic() + timeout, deadline or float("inf"))
        last = None
        while time.monotonic() < end:
            try:
                found = probe()
                if found:
                    return found
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
                last = str(error)
            time.sleep(0.1)
        raise RuntimeError(f"{label} did not complete before deadline: {last}")

    def get(url):
        remaining = min(2, deadline - time.monotonic()) if deadline else 2
        if remaining <= 0:
            raise RuntimeError("Phase deadline expired before HTTPS probe")
        result = subprocess.run(["/usr/bin/curl", "--fail", "--silent", "--show-error",
                                 "--max-time", str(remaining), url], capture_output=True,
                                text=True, timeout=remaining + 0.5)
        if result.returncode:
            raise RuntimeError(result.stderr)
        return result.stdout

    def api(endpoint):
        return json.loads(get("https://locald.localhost/api/" + endpoint))

    def control():
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(1)
            client.connect(str(data / "daemon/control.sock"))
            client.sendall(b"status\n")
            chunks = []
            while chunk := client.recv(65536):
                chunks.append(chunk)
            return json.loads(b"".join(chunks))

    def released():
        for path in (data / "catalog.writer.lock", data / "daemon/owner.lock"):
            if path.exists():
                with path.open("rb") as handle:
                    try:
                        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    except BlockingIOError:
                        return False
        return True

    def unchanged():
        assert sentinel.poll() is None, "Unrelated sentinel was stopped"
        if ca_hash:
            assert sha(support / "certs/rootCA.pem") == ca_hash, "CA changed"
        for name, expected in saved_hashes.items():
            assert sha(fixtures[name] / "locald.toml") == expected, "Saved configuration changed"
        for name in drafts:
            assert not (fixtures[name] / "locald.toml").exists(), "Draft saved without asking"

    def bootout(label):
        nonlocal agent_loaded, held_state, held_control
        if agent_loaded:
            held_state = api("state")
            try:
                held_control = control()
            except OSError:
                held_control = None  # The old release has no lifecycle endpoint.
            run(label + "-hold-agent", ["/bin/launchctl", "bootout", service], 10)
            agent_loaded = False

    def stop(label, binary, lifecycle=True):
        nonlocal held_state, held_control, last_identity
        before = None
        if lifecycle:
            try:
                before = control()
            except OSError:
                assert released(), "Control unavailable while a daemon still owns state"
                before = held_control
        state = held_state
        if not state and (not before or before.get("ready")):
            try:
                state = api("state")
            except (RuntimeError, OSError):
                assert released(), "State unavailable while ownership remains"
        pids = [s["pid"] for s in state if s.get("pid")]
        daemon_pid = before["pid"] if before else (last_identity or {}).get("pid")
        already_exited = bool(before and not alive(before["pid"]))
        if released() and all(not alive(p) for p in pids) and (not daemon_pid or not alive(daemon_pid)):
            check(label + "-already-stopped-by-agent-hold", identity=before,
                  servicePids=pids, locksReleased=True, controllerStopMeasured=False)
            held_state, held_control = [], None
            last_identity = None
            unchanged()
            return 0
        started = time.monotonic()
        run(label + "-stop", [str(binary), "server", "shutdown"], 10)
        until(label + "-release", lambda: released() and all(not alive(p) for p in pids)
              and (not daemon_pid or not alive(daemon_pid)), 2)
        elapsed = time.monotonic() - started
        assert elapsed < 10, "Stop/reap exceeded ten seconds including controller startup"
        check(label + "-stopped", seconds=round(elapsed, 3), identity=before,
              servicePids=pids, daemonPid=daemon_pid, locksReleased=True,
              alreadyExitedAfterAgentHold=already_exited)
        held_state, held_control = [], None
        last_identity = None
        unchanged()
        return elapsed

    def install(label, kind):
        nonlocal setup_attempted, agent_loaded, installed_kind
        temporary = installed.with_suffix(".next")
        shutil.copy2(binaries[kind], temporary)
        temporary.replace(installed)
        setup_attempted = True
        run(label + "-setup", ["/usr/bin/sudo", "-n", str(installed), "admin", "setup"], 45)
        agent_loaded = True
        doctor = run(label + "-doctor", [str(installed), "doctor", "--json"], 15)
        diagnostics = json.loads(doctor.stdout)
        critical = [p for p in diagnostics["problems"] if p["severity"] == "critical"]
        assert diagnostics["mode"] == "enabled" and critical
        assert all(p["status"] == "pass" for p in critical), "Critical readiness check failed"
        assert sha(installed) == INPUTS[kind][2]
        installed_kind = kind
        unchanged()

    def app_states():
        return {s["path"]: s for s in api("state") if s.get("pid")}

    def verify(label, running, old=False):
        nonlocal last_identity
        def ready():
            states = app_states()
            for name in running:
                item = states.get(str(fixtures[name]))
                if not item or get(item["url"]) != "fixture:" + name + "\n":
                    return False
            return states
        states = until(label, ready, 30)
        identity = json.loads(run(label + "-identity", [str(installed), "debug", "identity", "--json"],
                                  5, cwd=root).stdout)
        assert identity.get("version_match") and identity.get("executable_match"), "Serving daemon identity mismatch"
        assert identity["daemon"]["executable"] == str(installed)
        assert sha(installed) == INPUTS[installed_kind][2]
        last_identity = identity["daemon"]
        projects = {p["project_path"]: p for p in api("projects")}
        for name in paused:
            assert str(fixtures[name]) not in states, "Paused app started: " + name
            assert projects[str(fixtures[name])]["availability"]["paused"]
        for name in drafts:
            assert projects[str(fixtures[name])]["availability"]["always_on"]
        if not old:
            for name in drafts:
                p = projects[str(fixtures[name])]
                assert p.get("draft"), "Draft identity lost"
                assert p["availability"]["always_on"], "Draft keep-available policy lost"
        unchanged()
        check(label, running=list(running), servicePids={n: states[str(fixtures[n])]["pid"] for n in running},
              paused=sorted(paused), oldRelease=old, daemon=last_identity,
              installedSha256=INPUTS[installed_kind][2])
        return states

    def fixture(name, saved=False, delay=0):
        directory = root / name
        directory.mkdir()
        fixtures[name] = directory
        (directory / "server.py").write_text(
            "import http.server,socketserver,os,time,faulthandler\n"
            "faulthandler.dump_traceback_later(10, repeat=False)\n"
            "print('fixture entered; pid='+str(os.getpid()),flush=True)\n"
            f"time.sleep({delay})\n"
            "class Handler(http.server.BaseHTTPRequestHandler):\n"
            " def do_GET(self):\n"
            "  self.send_response(200);self.end_headers();"
            f"self.wfile.write({('fixture:' + name + chr(10)).encode()!r})\n"
            # HTTPServer performs reverse DNS between bind and listen. The
            # preserved Python3.15 failure is separate from lifecycle timing.
            # This fixture needs only a literal loopback socket and HTTP body.
            "class FixtureServer(socketserver.TCPServer):\n allow_reuse_address=True\n"
            "print('constructing literal-loopback server',flush=True)\n"
            "server=FixtureServer(('127.0.0.1',int(os.environ['PORT'])),Handler)\n"
            "faulthandler.cancel_dump_traceback_later()\n"
            "print('server listening',flush=True)\nserver.serve_forever()\n")
        command = f"{sys.executable} server.py"
        if saved:
            (directory / "locald.toml").write_text(
                f'[project]\nname = "{name}"\n[services.web]\ncommand = {json.dumps(command)}\n')
            saved_hashes[name] = sha(directory / "locald.toml")
            run(name + "-up", [str(installed), "up", str(directory)], 30)
            run(name + "-pin", [str(installed), "pin", str(directory)], 10)
        else:
            drafts.add(name)
            run(name + "-try", [str(installed), "try", command], 30, cwd=directory)

    def retain(label):
        run(label + "-logs", [str(installed), "logs"], 10, cwd=root)
        snapshot(label)

    def snapshot(label):
        target = args.report / label
        target.mkdir()
        if Path("/tmp/locald.log").is_file():
            shutil.copy2("/tmp/locald.log", target / "legacy-daemon.log")
        for name in ("catalog.json", "state.json", "drafts", "instances", "daemon"):
            source = data / name
            if source.is_dir():
                # Preserve regular fixture records/logs only, never live sockets.
                for file in source.rglob("*"):
                    if file.is_file() and not file.is_symlink():
                        out = target / name / file.relative_to(source)
                        out.parent.mkdir(parents=True, exist_ok=True)
                        shutil.copy2(file, out)
            elif source.is_file():
                shutil.copy2(source, target / name)

    def draft_hashes():
        return {str(p.relative_to(data)): sha(p) for p in (data / "drafts").glob("*.json")}

    try:
        run("gui-domain", ["/bin/launchctl", "print", f"gui/{os.getuid()}"])
        run("privileged-ports", ["sudo", "-n", sys.executable, "-c",
            "import socket; a=socket.socket();b=socket.socket();"
            "a.bind(('0.0.0.0',80));b.bind(('0.0.0.0',443))"])
        for kind in ("old", "candidate"):
            source = getattr(args, kind)
            commit, tree, binary_sha, archive_sha = INPUTS[kind]
            m = json.loads((source / "artifact.json").read_text())
            archive = source / "locald-macos-aarch64.tar.gz"
            assert sha(archive) == archive_sha == m["archive"]["sha256"]
            assert m["checkout"] == {"commit": commit, "tree": tree}
            with tarfile.open(archive) as bundle:
                entry = bundle.getmember("locald")
                assert entry.isfile() and entry.mode & 0o111
                payload = bundle.extractfile(entry).read()
                inner = json.load(bundle.extractfile("manifest.json"))
                assert inner == {k: v for k, v in m.items() if k != "archive"}
            assert hashlib.sha256(payload).hexdigest() == binary_sha == m["binary"]["sha256"]
            assert struct.unpack("<II", payload[:8]) == (0xfeedfacf, 0x100000c)
            binary = root / ("immutable-" + kind)
            binary.write_bytes(payload)
            binary.chmod(0o555)
            binaries[kind] = binary
            report["inputs"][kind] = m
            run(kind + "-signature", ["/usr/bin/codesign", "--verify", "--strict", str(binary)])
        sentinel = subprocess.Popen(["/bin/sleep", "1800"])
        report["sentinelPid"] = sentinel.pid
        install("baseline-old", "old")
        ca_hash = sha(support / "certs/rootCA.pem")
        fixture("saved-fast", saved=True)
        fixture("saved-delayed", saved=True, delay=2)
        fixture("saved-paused", saved=True)
        run("saved-pause", [str(installed), "stop"], cwd=fixtures["saved-paused"])
        paused.add("saved-paused")
        saved_running = ["saved-fast", "saved-delayed"]
        verify("old-baseline", saved_running, old=True)
        retain("before-upgrade")
        started = time.monotonic()
        deadline = started + 60
        bootout("upgrade")
        stop("old", binaries["old"], lifecycle=False)
        snapshot("quiescent-old-before-upgrade")
        install("upgrade", "candidate")
        verify("upgraded-saved-apps", saved_running)
        report["measurements"]["upgradeSeconds"] = round(time.monotonic() - started, 3)
        assert time.monotonic() < deadline
        deadline = None
        fixture("draft-running")
        fixture("draft-paused")
        run("draft-pause", [str(installed), "stop"], cwd=fixtures["draft-paused"])
        paused.add("draft-paused")
        fixture("save-later")
        before_save = app_states()[str(fixtures["save-later"])]["pid"]
        run("save-without-restart", [str(installed), "save", "--yes"], cwd=fixtures["save-later"])
        assert app_states()[str(fixtures["save-later"])]["pid"] == before_save
        drafts.remove("save-later")
        saved_hashes["save-later"] = sha(fixtures["save-later"] / "locald.toml")
        saved_running.append("save-later")
        all_running = saved_running + ["draft-running"]
        verify("candidate-drafts-and-save", all_running)
        bootout("candidate-restart")
        stop("candidate-restart", binaries["candidate"])
        run("candidate-restart-up", [str(installed), "up"], cwd=root)
        verify("candidate-restart-recovers-unsaved", all_running)
        retain("before-rollback")
        original_drafts = draft_hashes()
        assert len(original_drafts) >= 2
        started = time.monotonic()
        deadline = started + 60
        stop("normal-rollback", binaries["candidate"])
        snapshot("quiescent-candidate-before-rollback")
        install("normal-rollback", "old")
        verify("rollback-old-apps", saved_running, old=True)
        report["measurements"]["normalRollbackSeconds"] = round(time.monotonic() - started, 3)
        assert time.monotonic() < deadline
        assert draft_hashes() == original_drafts, "Old release rewrote draft records"
        deadline = None
        bootout("return-to-candidate")
        stop("old-before-return", binaries["old"], lifecycle=False)
        install("return-to-candidate", "candidate")
        verify("returned-drafts-recover", all_running)
        # Hold the installed agent, then manually relaunch the exact candidate.
        # This lets the artifact's own persistent supervisor own the later exec.
        bootout("fault-preparation")
        stop("fault-preparation", binaries["candidate"])
        run("fault-baseline-up", [str(installed), "up"], cwd=root)
        before = control()
        states = verify("fault-baseline", all_running)
        owned_pids = [states[str(fixtures[n])]["pid"] for n in all_running]
        stalled_source = root / "stalled-entry.c"
        marker = root / "stalled-marker"
        stalled_source.write_text(
            '#include <signal.h>\n#include <unistd.h>\n#include <fcntl.h>\n'
            '__attribute__((constructor)) static void stall(void) {\n'
            'signal(SIGTERM,SIG_IGN);alarm(120);\n'
            f'int fd=open({json.dumps(str(marker))},O_CREAT|O_EXCL|O_WRONLY,0600);\n'
            'if(fd>=0){write(fd,"entered",7);close(fd);}\nfor(;;)pause();}\n'
            'int main(void){return 99;}\n')
        stalled_binary = root / "stalled-entry"
        run("compile-fault-fixture", ["/usr/bin/clang", str(stalled_source), "-o", str(stalled_binary)], 30)
        report["faultImage"] = {"sha256": sha(stalled_binary), "source": stalled_source.read_text(),
                                "notTheCandidate": True, "lifetimeBoundSeconds": 120}
        retain("before-stalled-replacement")
        shutil.copy2(stalled_binary, installed.with_suffix(".fault"))
        installed.with_suffix(".fault").replace(installed)
        stalled = until("stalled in-place image", lambda: control() if marker.exists() else None)
        assert stalled["instance"] == before["instance"] and stalled["pid"] == before["pid"]
        assert stalled.get("supervisor") and not stalled["ready"]
        until("apps stopped before fault image entry", lambda: all(not alive(p) for p in owned_pids))
        unchanged()
        original_drafts = draft_hashes()
        started = time.monotonic()
        deadline = started + 60
        stopped = stop("stalled-rollback", binaries["candidate"])
        log = Path(before["log"]).read_text()
        assert "operation=launch.stop event=sigkill" in log
        assert "operation=launch.candidate event=reaped" in log
        install("stalled-rollback", "old")
        verify("stalled-rollback-old-apps", saved_running, old=True)
        report["measurements"]["stalledStopAndReapSeconds"] = round(stopped, 3)
        report["measurements"]["stalledRollbackSeconds"] = round(time.monotonic() - started, 3)
        assert time.monotonic() < deadline
        assert draft_hashes() == original_drafts
        deadline = None
        bootout("final-return")
        stop("old-before-final-return", binaries["old"], lifecycle=False)
        install("final-return", "candidate")
        verify("final-drafts-and-pause", all_running)
        retain("final-candidate")
        report["status"] = "passed"
    except Exception as error:
        report["status"] = "failed"
        report["error"] = str(error)
        import traceback
        report["traceback"] = traceback.format_exc()
        deadline = None
        try:
            snapshot("failure-state")
            for endpoint in ("state", "projects"):
                (args.report / ("failure-" + endpoint + ".json")).write_text(json.dumps(api(endpoint), indent=2))
            for item in api("state"):
                if item.get("pid") and item.get("port"):
                    name = item["service_name"] + "-" + str(item["port"])
                    for family, host in (("ipv4", "127.0.0.1"), ("ipv6", "[::1]"), ("hostname", "localhost")):
                        run("failure-" + name + "-" + family,
                            ["/usr/bin/curl", "--noproxy", "*", "--verbose", "--max-time", "2",
                             f"http://{host}:{item['port']}/"], 3, required=False)
                    listeners = run("failure-" + name + "-listener", ["/usr/sbin/lsof", "-t", "-iTCP:" + str(item["port"]), "-sTCP:LISTEN"], 3, required=False)
                    for pid in set(listeners.stdout.split()):
                        if pid.isdigit():
                            run("failure-listener-sample-" + pid,
                                ["/usr/bin/sample", pid, "1", "1", "-file", str(args.report / ("listener-" + pid + ".sample.txt"))], 3, required=False)
            if installed.exists() and sha(installed) in (INPUTS["candidate"][2], INPUTS["old"][2]):
                run("failure-service-logs", [str(installed), "logs"], 5, cwd=root, required=False)
        except Exception as diagnostic_error:
            report["diagnosticError"] = str(diagnostic_error)
    finally:
        deadline = None
        if setup_attempted:
            try:
                # Setup may have bootstrapped the known trial agent before its
                # caller failed. Inspect the actual label, not our success flag.
                observed = run("cleanup-agent-observation",
                               ["/bin/launchctl", "print", service], 5, required=False)
                if observed.returncode == 0:
                    run("cleanup-hold-agent", ["/bin/launchctl", "bootout", service], 10)
                elif "Could not find service" not in observed.stderr:
                    raise RuntimeError("Cannot establish trial LaunchAgent absence")
                agent_loaded = False
                if not released():
                    run("cleanup-stop", [str(binaries["candidate"]), "server", "shutdown"], 15)
                until("cleanup locks released", released, 3)
                time.sleep(0.5)
                assert released(), "Daemon ownership reappeared after cleanup"
                seen_pids = {pid for c in report["checks"] for pid in
                             (c.get("servicePids", {}).values()
                              if isinstance(c.get("servicePids"), dict)
                              else c.get("servicePids", []))}
                assert all(not alive(pid) for pid in seen_pids), "Fixture process survived cleanup"
            except Exception as error:
                report["cleanupError"] = str(error)
                report["status"] = "failed"
        for location in (data / "daemon", support / "daemon"):
            if location.is_dir():
                logs = args.report / ("logs-" + location.parent.name)
                logs.mkdir(exist_ok=True)
                for log in location.glob("launch-*.log"):
                    shutil.copy2(log, logs / log.name)
        if sentinel:
            report["sentinelSurvived"] = sentinel.poll() is None
            if not report["sentinelSurvived"]:
                report["status"] = "failed"
            else:
                sentinel.terminate()
                sentinel.wait(timeout=3)
        report["finishedAt"] = time.time()
        save()
        print(json.dumps(report, indent=2))
    if report["status"] != "passed":
        raise SystemExit(1)


if __name__ == "__main__":
    main()
