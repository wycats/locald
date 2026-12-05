"""Rehearse real installation changes, project isolation, and teardown inside a fresh hosted Mac.

The unmodified old/candidate artifacts exercise normal setup, upgrade, Node `locald try`,
ordinary rollback, scale with >8 catalogued checkouts (including earlier-sorting Missing
checkouts), FIFO-held checkout verification (saved & unsaved), uncertain previous-process
ownership (saved & unsaved), unresolved shared publication journals, and clean teardown.
A separately identified constructor-stalled image exercises the candidate's supervisor.
Never copy real project state, CA keys, or PIDs into this fixture.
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
    "candidate": ("4399867b407c662acc4032becb1aa2939fcbf159",
                  "4ada0d1b56b45002bd6383d846d58936df1e2eb7",
                  "bc3af4a2ab1e4147e7d3d5a6f9567f2e2b7a69504fae98625740d57a31fc7870",
                  "fd0dfe17e0e076245cb6d11ed7ff844a412901b08247809b2640fb72b1e875c1"),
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
    unowned_children = []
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

    def projects_by_path():
        return {p["project_path"]: p for p in api("projects")}

    def verify(label, running, old=False, timeout=30):
        nonlocal last_identity
        def ready():
            states = app_states()
            projects = None if old else projects_by_path()
            for name in running:
                path = str(fixtures[name])
                item = states.get(path)
                if not item or get(item["url"]) != "fixture:" + name + "\n":
                    return False
                if not old:
                    avail = (projects.get(path) or {}).get("availability") or {}
                    if avail.get("state") != "ready" or avail.get("last_error") is not None:
                        return False
            if not old:
                for name in paused:
                    p_path = str(fixtures[name])
                    if p_path in states:
                        return False
                    p_entry = projects.get(p_path) or {}
                    p_avail = p_entry.get("availability") or {}
                    if "project_verification_pending" in reason_codes(p_entry) or not p_avail.get("paused"):
                        return False
            return states
        states = until(label, ready, timeout)
        identity = json.loads(run(label + "-identity", [str(installed), "debug", "identity", "--json"],
                                  5, cwd=root).stdout)
        assert identity.get("version_match") and identity.get("executable_match"), "Serving daemon identity mismatch"
        assert identity["daemon"]["executable"] == str(installed)
        assert sha(installed) == INPUTS[installed_kind][2]
        last_identity = identity["daemon"]
        projects = projects_by_path()
        for name in paused:
            assert str(fixtures[name]) not in states, "Paused app started: " + name
            assert projects[str(fixtures[name])]["availability"]["paused"], "Paused policy lost: " + name
        for name in drafts:
            assert projects[str(fixtures[name])]["availability"]["always_on"], "Draft always_on lost: " + name
        if not old:
            for name in drafts:
                p = projects[str(fixtures[name])]
                assert p.get("draft"), "Draft identity lost: " + name
                assert p["availability"]["always_on"], "Draft keep-available policy lost: " + name
        unchanged()
        check(label, running=list(running), servicePids={n: states[str(fixtures[n])]["pid"] for n in running},
              paused=sorted(paused), oldRelease=old, daemon=last_identity,
              installedSha256=INPUTS[installed_kind][2])
        return states

    def fixture(name, saved=False, delay=0, git_repo=False, pin=True, track_draft=True):
        directory = root / name
        directory.mkdir()
        fixtures[name] = directory
        if git_repo:
            run(name + "-git-init", ["/usr/bin/git", "init", "--quiet"], 10, cwd=directory)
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
            if pin:
                run(name + "-pin", [str(installed), "pin", str(directory)], 10)
        else:
            if track_draft:
                drafts.add(name)
            run(name + "-try", [str(installed), "try", command], 30, cwd=directory)

    def node_try_fixture(name):
        directory = root / name
        directory.mkdir()
        fixtures[name] = directory
        (directory / "server.mjs").write_text(
            'import http from "node:http";\n'
            'const port = Number(process.env.PORT);\n'
            'const server = http.createServer((_req, res) => {\n'
            '  res.writeHead(200, { "content-type": "text/plain" });\n'
            f'  res.end({json.dumps("fixture:" + name + chr(10))});\n'
            '});\n'
            'server.listen(port, "127.0.0.1", () => {\n'
            '  console.log("node fixture listening on", port);\n'
            '});\n')
        drafts.add(name)
        # Bare `node` intentionally exercises trusted_launch_path across LaunchAgent restarts.
        run(name + "-try", [str(installed), "try", "node", "server.mjs"], 30, cwd=directory)

    def retain(label):
        run(label + "-logs", [str(installed), "logs"], 10, cwd=root)
        snapshot(label)

    def snapshot(label):
        target = args.report / label
        target.mkdir()
        if Path("/tmp/locald.log").is_file():
            shutil.copy2("/tmp/locald.log", target / "legacy-daemon.log")
        for name in ("catalog.json", "state.json", "catalog-publication.json",
                     "lifecycle-transaction.json", "drafts", "instances", "daemon"):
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

    def reason_codes(project_entry):
        availability = project_entry.get("availability") or {}
        return [r.get("code") for r in availability.get("reasons", [])]

    try:
        run("gui-domain", ["/bin/launchctl", "print", f"gui/{os.getuid()}"])
        run("privileged-ports", ["sudo", "-n", sys.executable, "-c",
            "import socket; a=socket.socket();b=socket.socket();"
            "a.bind(('0.0.0.0',80));b.bind(('0.0.0.0',443))"])
        node_bin = shutil.which("node")
        assert node_bin, "Node.js must be installed on PATH for Case E real Node locald try"
        node_ver = run("node-version", [node_bin, "--version"], 10)
        report["node"] = {"path": node_bin, "version": node_ver.stdout.strip()}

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

        # ── Baseline old release & upgrade within 60s ─────────────────────────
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

        # ── Case E: Drafts, save-without-restart, and real Node `locald try` ──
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

        node_try_fixture("try-node")
        node_try_fixture("try-node-paused")
        run("try-node-pause", [str(installed), "stop"], cwd=fixtures["try-node-paused"])
        paused.add("try-node-paused")
        node_logs = run("try-node-logs", [str(installed), "logs"], 10, cwd=fixtures["try-node"])
        assert "node fixture listening" in (node_logs.stdout + node_logs.stderr), \
            "Node try-node output missing from locald logs"

        all_running = saved_running + ["draft-running", "try-node"]
        verify("candidate-drafts-save-and-node-try", all_running)
        bootout("candidate-restart")
        stop("candidate-restart", binaries["candidate"])
        run("candidate-restart-up", [str(installed), "up"], cwd=root)
        verify("candidate-restart-recovers-unsaved-and-node", all_running)

        # ── Case F: Ordinary rollback & stuck-launch rollback against old ─────
        retain("before-rollback")
        original_drafts = draft_hashes()
        assert len(original_drafts) >= 4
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
        # Downgrading to pre-draft 495a134 writes last_convergence_error for unsaved
        # drafts, causing the candidate to schedule its 30s bounded availability retry
        # upon return before bringing those drafts back online.
        verify("returned-drafts-and-node-recover", all_running, timeout=50)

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

        bootout("return-for-isolation-cases")
        stop("old-before-isolation-cases", binaries["old"], lifecycle=False)
        install("return-for-isolation-cases", "candidate")
        # Same post-downgrade 30s bounded retry window for pre-draft convergence errors.
        verify("baseline-for-isolation-cases", all_running, timeout=50)

        # ── Case A: Scale (> 8 instances) with historical Missing checkouts ───
        # Register 10 additional checkouts (mix of saved/unsaved, paused/always-on,
        # Git/non-Git), bringing total catalogued projects to 18 (> 2x INSPECTION_LIMIT=8).
        scale_specs = [
            ("scale-missing-00", True,  True,  True,  False),  # saved, pinned, paused
            ("scale-missing-01", True,  True,  True,  False),  # saved, pinned, paused
            ("scale-missing-02", True,  True,  False, False),  # saved, pinned, always-on
            ("scale-missing-03", True,  False, True,  False),  # saved, unpinned, paused
            ("scale-missing-04", True,  True,  False, False),  # saved, pinned, always-on
            ("scale-missing-05", False, True,  True,  False),  # draft, paused
            ("scale-missing-06", False, True,  True,  False),  # draft, paused
            ("scale-missing-07", False, True,  False, False),  # draft, always-on
            ("scale-missing-08", True,  True,  True,  True),   # git saved, paused
            ("scale-missing-09", False, True,  False, True),   # git draft, always-on
        ]
        scale_expected_policy = {}
        for s_name, is_saved, is_pinned, is_paused, is_git in scale_specs:
            fixture(s_name, saved=is_saved, git_repo=is_git, pin=is_pinned, track_draft=False)
            if is_paused:
                run(s_name + "-pause", [str(installed), "stop"], cwd=fixtures[s_name])
        projects_before_scale = projects_by_path()
        for s_name, is_saved, _, _, _ in scale_specs:
            avail = projects_before_scale[str(fixtures[s_name])]["availability"]
            scale_expected_policy[s_name] = {
                "always_on": bool(avail["always_on"]),
                "paused": bool(avail["paused"]),
            }
            saved_hashes.pop(s_name, None)

        bootout("case-a-prepare-missing")
        stop("case-a-prepare-missing", binaries["candidate"])
        catalog_path = data / "catalog.json"
        catalog = json.loads(catalog_path.read_text())
        scale_paths = {str(fixtures[s_name]) for s_name, *_ in scale_specs}
        missing_instance_ids = []
        active_instance_ids = []
        for iid, rec in catalog["instances"].items():
            path = rec.get("current_path") or rec.get("last_known_path")
            if path in scale_paths:
                rec["current_path"] = None
                rec["presence"] = "missing"
                missing_instance_ids.append(iid)
                origin = rec.get("origin") or {}
                if origin.get("kind") == "git":
                    wid = origin.get("worktree_id")
                    if wid and wid in catalog.get("worktrees", {}):
                        wt = catalog["worktrees"][wid]
                        wt["current_path"] = None
                        wt["presence"] = "missing"
                        rid = wt.get("repository_id")
                        if rid and rid in catalog.get("repositories", {}):
                            catalog["repositories"][rid]["current_git_dir"] = None
                            catalog["repositories"][rid]["presence"] = "missing"
            elif rec.get("presence") == "active":
                active_instance_ids.append(iid)
        assert len(missing_instance_ids) == len(scale_specs), \
            f"Expected {len(scale_specs)} scale instances, found {len(missing_instance_ids)}"
        assert len(catalog["instances"]) >= 18, \
            f"Expected >= 18 catalog instances, found {len(catalog['instances'])}"
        catalog_path.write_text(json.dumps(catalog, indent=2) + "\n")
        for s_name, *_ in scale_specs:
            shutil.rmtree(fixtures[s_name])

        earliest_active_uuid = min(active_instance_ids)
        missing_before_earliest_active = sum(1 for m in missing_instance_ids if m < earliest_active_uuid)
        sorted_uuids = sorted(catalog["instances"].keys())
        active_positions_in_uuid_order = {
            catalog["instances"][iid]["display_name"]: sorted_uuids.index(iid)
            for iid in active_instance_ids
        }

        started = time.monotonic()
        deadline = started + 60
        run("case-a-scale-up", [str(installed), "up"], cwd=root)
        verify("case-a-scale-active-recover", all_running)
        scale_elapsed = round(time.monotonic() - started, 3)
        deadline = None

        # Every Missing checkout must settle to state == "missing" without pending/error.
        def all_scale_missing_verified():
            projs = projects_by_path()
            for s_name, *_ in scale_specs:
                entry = projs.get(str(fixtures[s_name]))
                if not entry:
                    return None
                avail = entry.get("availability") or {}
                if avail.get("state") != "missing":
                    return None
                if "project_verification_pending" in reason_codes(entry):
                    return None
            return projs

        projs_after_scale = until("case-a-missing-settled", all_scale_missing_verified, 15)
        for s_name, *_ in scale_specs:
            entry = projs_after_scale[str(fixtures[s_name])]
            avail = entry["availability"]
            assert avail["state"] == "missing", f"{s_name}: expected missing, got {avail}"
            assert "project_verification_pending" not in reason_codes(entry)
            exp = scale_expected_policy[s_name]
            assert bool(avail["always_on"]) == exp["always_on"], f"{s_name}: always_on mismatch"
            assert bool(avail["paused"]) == exp["paused"], f"{s_name}: paused mismatch"
            if exp["always_on"] and not exp["paused"]:
                err = avail.get("last_error")
                assert err is None or "is missing from the filesystem" in err, \
                    f"{s_name}: unexpected Always On missing error {err!r}"
            else:
                assert avail.get("last_error") is None, f"{s_name}: unexpected error {avail.get('last_error')}"

        daemon_logs_text = "\n".join(p.read_text(errors="replace") for p in (data / "daemon").glob("launch-*.log"))
        assert "checkout verification is busy" not in daemon_logs_text, \
            "Found 'checkout verification is busy' in daemon logs during scale startup"
        report["measurements"]["caseAScaleRecoverySeconds"] = scale_elapsed
        check("case-a-scale-missing-verified",
              totalCatalogInstances=len(catalog["instances"]),
              missingCount=len(missing_instance_ids),
              activeCount=len(active_instance_ids),
              missingSortingBeforeEarliestActive=missing_before_earliest_active,
              activeUuidPositions=active_positions_in_uuid_order,
              recoverySeconds=scale_elapsed)

        # ── Case B: FIFO-held checkout verification (saved & unsaved parity) ──
        fixture("fifo-saved", saved=True, git_repo=True)
        fixture("fifo-unsaved", saved=False, git_repo=True, track_draft=False)
        verify("case-b-fixtures-ready", all_running + ["fifo-saved", "fifo-unsaved"])
        for fifo_mode, fifo_name in (("saved", "fifo-saved"), ("unsaved", "fifo-unsaved")):
            fifo_dir = fixtures[fifo_name]
            marker_file = fifo_dir / ".git/locald/repository-id"
            assert marker_file.is_file(), f"{fifo_name}: expected Git identity marker at {marker_file}"
            saved_marker_bytes = marker_file.read_bytes()

            bootout(f"case-b-{fifo_mode}-prepare")
            stop(f"case-b-{fifo_mode}-prepare", binaries["candidate"])
            marker_file.unlink()
            os.mkfifo(marker_file)

            unrelated_fast = ["saved-fast", "draft-running", "try-node"]
            t0 = time.monotonic()
            run(f"case-b-{fifo_mode}-up", [str(installed), "up"], cwd=root)

            # Qualify FIFO actually blocks __verify-project AND unrelated apps recover BEFORE the 5s timeout.
            def unrelated_ready_while_fifo_held():
                states = app_states()
                for uname in unrelated_fast:
                    item = states.get(str(fixtures[uname]))
                    if not item or get(item["url"]) != "fixture:" + uname + "\n":
                        return None
                projs = projects_by_path()
                f_entry = projs.get(str(fifo_dir))
                if not f_entry:
                    return None
                f_avail = f_entry.get("availability") or {}
                if "project_verification_pending" not in reason_codes(f_entry):
                    return None
                if f_avail.get("last_error") is not None:
                    raise RuntimeError(
                        f"{fifo_name} failed early instead of blocking on FIFO: {f_avail.get('last_error')}"
                    )
                if str(fifo_dir) in states:
                    raise RuntimeError(f"{fifo_name} started while FIFO held verification")
                return states

            until(f"case-b-{fifo_mode}-unrelated-before-timeout", unrelated_ready_while_fifo_held, 4.5)
            unrelated_elapsed = round(time.monotonic() - t0, 3)

            # Pause must succeed promptly while checkout verification is still held.
            pause_start = time.monotonic()
            run(f"case-b-{fifo_mode}-pause-while-pending", [str(installed), "stop"], 3, cwd=fifo_dir)
            pause_elapsed = round(time.monotonic() - pause_start, 3)

            # Wait for the 5s subprocess timeout to fire cleanly and reap __verify-project.
            def fifo_timed_out():
                projs = projects_by_path()
                f_entry = projs.get(str(fifo_dir)) or {}
                err = (f_entry.get("availability") or {}).get("last_error") or ""
                if "timed out" in err.lower():
                    return err
                return None

            timeout_error = until(f"case-b-{fifo_mode}-subprocess-timeout", fifo_timed_out, 10)
            def no_leaked_verifier():
                res = subprocess.run(["/usr/bin/pgrep", "-f", "__verify-project"], capture_output=True, text=True, timeout=5)
                return res.returncode == 1
            until(f"case-b-{fifo_mode}-no-leaked-verifier", no_leaked_verifier, 5)
            pgrep = run(f"case-b-{fifo_mode}-no-leaked-verifier",
                        ["/usr/bin/pgrep", "-f", "__verify-project"], 5, required=False)
            assert pgrep.returncode == 1, f"Leaked __verify-project process remained: {pgrep.stdout}"

            # Replacement Git repo at the same path must NOT be adopted or clear Pause.
            bootout(f"case-b-{fifo_mode}-replacement")
            stop(f"case-b-{fifo_mode}-replacement", binaries["candidate"])
            saved_hashes.pop(fifo_name, None)
            backup_dir = root / (fifo_name + ".orig")
            fifo_dir.rename(backup_dir)
            fifo_dir.mkdir()
            run(f"case-b-{fifo_mode}-replacement-git-init", ["/usr/bin/git", "init", "--quiet"], 10, cwd=fifo_dir)
            run(f"case-b-{fifo_mode}-replacement-up", [str(installed), "up"], cwd=root)
            verify(f"case-b-{fifo_mode}-replacement-unrelated-recover", all_running)
            def replacement_rejected():
                rep_entry = projects_by_path().get(str(fifo_dir))
                if not rep_entry:
                    return None
                if "project_verification_pending" not in reason_codes(rep_entry):
                    return None
                err = (rep_entry.get("availability") or {}).get("last_error") or ""
                if "no longer matches" not in err.lower():
                    return None
                return rep_entry
            until(f"case-b-{fifo_mode}-replacement-rejected", replacement_rejected, 10)
            assert str(fifo_dir) not in app_states(), f"{fifo_name}: replacement Git repo started"
            assert not (fifo_dir / ".git/locald").exists(), \
                f"{fifo_name}: locald wrote markers into unrelated replacement Git repo"

            # Restore original checkout & regular marker; verify durable Pause held.
            bootout(f"case-b-{fifo_mode}-restore")
            stop(f"case-b-{fifo_mode}-restore", binaries["candidate"])
            shutil.rmtree(fifo_dir)
            backup_dir.rename(fifo_dir)
            marker_file.unlink()
            marker_file.write_bytes(saved_marker_bytes)
            if fifo_mode == "saved":
                saved_hashes[fifo_name] = sha(fifo_dir / "locald.toml")
            run(f"case-b-{fifo_mode}-restore-up", [str(installed), "up"], cwd=root)
            paused.add(fifo_name)
            verify(f"case-b-{fifo_mode}-pause-survived", all_running)
            restored_entry = projects_by_path()[str(fifo_dir)]
            assert "project_verification_pending" not in reason_codes(restored_entry)
            assert restored_entry["availability"]["state"] == "paused"
            assert restored_entry["availability"]["paused"] is True

            check(f"case-b-fifo-{fifo_mode}-verified",
                  unrelatedRecoveredSeconds=unrelated_elapsed,
                  pauseWhilePendingSeconds=pause_elapsed,
                  timeoutError=timeout_error)

        # ── Case C: Uncertain previous-process ownership (saved & unsaved) ────
        fixture("uncertain-saved", saved=True)
        fixture("uncertain-unsaved", saved=False, track_draft=False)
        verify("case-c-fixtures-ready", all_running + ["uncertain-saved", "uncertain-unsaved"])
        def live_state_entries_for_uncertain():
            doc = json.loads((data / "state.json").read_text())
            found = {}
            for uname in ("uncertain-saved", "uncertain-unsaved"):
                target_path = str(fixtures[uname])
                matches = [s for s in doc.get("services", []) if s.get("path") == target_path]
                if not matches:
                    return None
                found[uname] = matches[0]
            return found

        captured_entries = until("case-c-live-state-json", live_state_entries_for_uncertain, 5)

        unowned_saved = subprocess.Popen(["/bin/sleep", "1800"], start_new_session=True)
        unowned_unsaved = subprocess.Popen(["/bin/sleep", "1800"], start_new_session=True)
        unowned_children.extend([unowned_saved, unowned_unsaved])

        bootout("case-c-inject")
        stop("case-c-inject", binaries["candidate"])
        injected_services = []
        for uname, proc in (("uncertain-saved", unowned_saved), ("uncertain-unsaved", unowned_unsaved)):
            entry = dict(captured_entries[uname])
            entry["pid"] = proc.pid
            entry.pop("process_identity", None)
            entry["status"] = "running"
            injected_services.append(entry)
        (data / "state.json").write_text(json.dumps({"services": injected_services}, indent=2) + "\n")

        run("case-c-up", [str(installed), "up"], cwd=root)
        verify("case-c-unrelated-recover", all_running)
        def uncertain_settled():
            projs_c = projects_by_path()
            states_c = app_states()
            for uname, proc in (("uncertain-saved", unowned_saved), ("uncertain-unsaved", unowned_unsaved)):
                upath = str(fixtures[uname])
                assert upath not in states_c, f"{uname} started despite uncertain previous process"
                assert proc.poll() is None, f"Unowned child for {uname} (pid={proc.pid}) was signalled"
                uentry = projs_c.get(upath)
                if not uentry or "project_verification_pending" not in reason_codes(uentry):
                    return None
                uerr = (uentry.get("availability") or {}).get("last_error") or ""
                if not uerr:
                    return None
            return projs_c

        until("case-c-uncertain-settled", uncertain_settled, 10)

        # Retained state.json must still keep both unowned PIDs even after unrelated apps persisted.
        persisted_after_c = json.loads((data / "state.json").read_text())
        persisted_pids = {s.get("pid") for s in persisted_after_c.get("services", [])}
        assert unowned_saved.pid in persisted_pids and unowned_unsaved.pid in persisted_pids, \
            f"Retained uncertain PIDs lost from state.json: {persisted_pids}"

        # Pause must report uncertainty (non-zero), preserve unowned children, and record durable Pause.
        for uname, proc in (("uncertain-saved", unowned_saved), ("uncertain-unsaved", unowned_unsaved)):
            res = run(f"case-c-pause-{uname}", [str(installed), "stop"], 10,
                      cwd=fixtures[uname], required=False)
            assert res.returncode != 0, f"Pause on uncertain {uname} unexpectedly succeeded"
            assert proc.poll() is None, f"Pause signalled unowned child for {uname}"

        # Clear injected uncertain ownership & verify durable Pause took effect cleanly.
        bootout("case-c-recover")
        stop("case-c-recover", binaries["candidate"])
        (data / "state.json").write_text(json.dumps({"services": []}, indent=2) + "\n")
        for proc in (unowned_saved, unowned_unsaved):
            proc.terminate()
            proc.wait(timeout=3)
        unowned_children.clear()
        run("case-c-clean-up", [str(installed), "up"], cwd=root)
        paused.add("uncertain-saved")
        paused.add("uncertain-unsaved")
        verify("case-c-durable-pause-after-clear", all_running)
        check("case-c-uncertain-ownership-verified",
              savedUnownedPid=unowned_saved.pid,
              unsavedUnownedPid=unowned_unsaved.pid)

        # ── Case D: Unresolved shared publication journal ─────────────────────
        active_urls_before_d = {n: app_states()[str(fixtures[n])]["url"] for n in all_running}
        bootout("case-d-journal")
        stop("case-d-journal", binaries["candidate"])
        catalog_sha_before = sha(data / "catalog.json")
        pub_journal = data / "catalog-publication.json"
        pub_journal.write_text('{"version": 1, "phase": "prepared", "rehearsal_unresolved": true}\n')
        pub_journal_sha = sha(pub_journal)

        blocked_up = run("case-d-blocked-up", [str(installed), "up"], 20, cwd=root, required=False)
        assert blocked_up.returncode != 0, "Daemon unexpectedly started with unresolved publication journal"
        assert sha(pub_journal) == pub_journal_sha, "Unresolved publication journal was modified"
        assert sha(data / "catalog.json") == catalog_sha_before, "Catalog changed while journal unresolved"
        for aname, aurl in active_urls_before_d.items():
            try:
                get(aurl)
                raise AssertionError(f"App {aname} ({aurl}) was reachable despite unresolved publication journal")
            except (RuntimeError, subprocess.SubprocessError):
                pass
        # Shutdown remains clean and releases locks while journal is unresolved.
        run("case-d-shutdown-while-blocked", [str(installed), "server", "shutdown"], 10, required=False)
        until("case-d-locks-released", released, 5)
        pub_journal.unlink()
        run("case-d-recover-up", [str(installed), "up"], cwd=root)
        verify("case-d-recovered-after-journal-cleared", all_running)
        check("case-d-publication-journal-verified", blockedExitCode=blocked_up.returncode)

        # ── Final LaunchAgent state + Case G: Clean removal (`admin teardown`) ─
        # Reload LaunchAgent + helper cleanly before testing full `admin teardown`.
        bootout("before-teardown")
        stop("before-teardown", binaries["candidate"])
        install("before-teardown", "candidate")
        verify("final-candidate-under-launch-agent", all_running)
        retain("final-candidate")
        # Collect active PIDs before teardown so we verify teardown stopped all of them.
        pre_teardown_pids = [s["pid"] for s in api("state") if s.get("pid")]
        run("case-g-admin-teardown", ["/usr/bin/sudo", "-n", str(installed), "admin", "teardown"], 30)
        agent_loaded = False
        assert not plist.exists(), "LaunchAgent plist survived admin teardown"
        assert not Path("/Library/PrivilegedHelperTools/com.locald.helper").exists(), \
            "Privileged helper survived admin teardown"
        assert not (data / "publisher-installation-v1.json").exists(), \
            "Publisher installation record survived admin teardown"
        assert not (data / "run/publisher-v1.sock").exists(), \
            "Publisher socket survived admin teardown"
        assert not Path("/tmp/locald.sock").exists(), \
            "Command socket survived admin teardown"
        td_obs = run("case-g-launchctl-check", ["/bin/launchctl", "print", service], 5, required=False)
        assert td_obs.returncode != 0 and "Could not find service" in td_obs.stderr, \
            f"LaunchAgent still loaded after teardown: {td_obs.stdout} {td_obs.stderr}"
        until("case-g-teardown-quiesced",
              lambda: released() and all(not alive(p) for p in pre_teardown_pids), 5)
        assert sentinel.poll() is None, "Unrelated sentinel was killed by admin teardown"
        check("case-g-admin-teardown-clean",
              stoppedServicePids=pre_teardown_pids,
              sentinelSurvived=True)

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
        for proc in unowned_children:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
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
