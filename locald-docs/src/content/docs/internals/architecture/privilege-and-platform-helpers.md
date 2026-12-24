---
title: "Architecture: Privilege and Platform Helpers"
description: Single-binary companion embedding, macOS helper/agent setup and transactional self-upgrade, and Linux setuid shim management and doctor reporting.
---

`locald` ships as a single `locald` binary that embeds its OS-specific companion payloads at compile time and installs or repairs them explicitly through `locald admin setup`. The boundary is split cleanly behind `crates/locald-server/src/host_capabilities.rs`, `crates/locald-cli/src/macos/`, `crates/locald-cli/src/selfupgrade.rs`, `crates/locald-cli/src/handlers/admin.rs`, and `crates/locald-utils/src/{shim,privileged}.rs`.

## 1. Single-Binary Companion Embedding (`build.rs`)

`crates/locald-cli/build.rs` selects companion payloads using `CARGO_CFG_TARGET_OS` and embeds them into `locald` via `include_bytes!`:

- **Linux**: Builds `crates/locald-shim` in release mode (or uses `LOCALD_PREBUILT_SHIM_PATH` in CI) and exports `LOCALD_EMBEDDED_SHIM_PATH` and `LOCALD_EXPECTED_SHIM_VERSION`.
- **macOS**: Embeds two companion artifacts:
  - `locald-agent.app.tar` (`LOCALD_EMBEDDED_AGENT_BUNDLE_PATH`): Either a prebuilt, signed, notarized archive passed via `LOCALD_PREBUILT_AGENT_BUNDLE` (two-pass release builds) or a locally assembled, ad-hoc signed deterministic tar archive built from `crates/locald-agent` (`LSUIElement` bundle with `Info.plist`).
  - `locald-helper` (`LOCALD_EMBEDDED_HELPER_PATH`): Either a pre-signed binary passed via `LOCALD_PREBUILT_SIGNED_HELPER_PATH` or an ad-hoc signed binary built from `crates/locald-helper`.

## 2. macOS Platform Stack (`locald-helper` + `locald-agent.app`)

On macOS, `locald` does not use a setuid shim. Instead, it combines a root `LaunchDaemon` (`com.locald.helper`) for privileged host operations with a per-user `LaunchAgent` (`com.locald.agent`) for menu bar visibility and daemon supervision.

### `sudo locald admin setup` (Transactional Repair)

`crates/locald-cli/src/macos/setup.rs` verifies `SUDO_USER`/`SUDO_UID`/`SUDO_GID` coherence and requires that the invoking user currently owns `/dev/console`, then executes an idempotent repair transaction:

1. Atomically writes `<user-data-dir>/publisher-installation-v1.json` (`0600`, user-owned).
2. Validates or generates Root CA material (`~/Library/Application Support/locald/certs/`, dir `0700`, key `0600`, cert `0644`) and installs/verifies System Keychain trust (`macos_trust::ensure_system_trust`).
3. Strips redundant `localhost` / `*.localhost` entries from `/etc/hosts` via `replace_hosts_file_if_unchanged` (leaving custom non-`.localhost` entries for daemon convergence).
4. Atomically installs or swaps `~/Library/Application Support/locald/locald-agent.app` (using `renamex_np` `RENAME_SWAP` on replacement), removes any legacy bare `locald-agent` binary, and writes `~/Library/LaunchAgents/com.locald.agent.plist` with `LOCALD_DAEMON_PATH` pinned to the canonical `locald` executable.
5. Quiesces the running runtime transactionally (`launchctl bootout` of `com.locald.agent`, daemon shutdown, and holding an exclusive `flock` on `catalog.writer.lock` for a 500 ms stability window).
6. Atomically installs `/Library/PrivilegedHelperTools/com.locald.helper` (`0755`), `/Library/Application Support/locald/helper-authority.json` (`0600`, recording the current `locald` executable's designated requirement and `console_user_uid`), and `/Library/LaunchDaemons/com.locald.helper.plist` (`0644`), bootstraps `system/com.locald.helper`, and runs an authenticated `helper::probe()` postflight.
7. Re-bootstraps `com.locald.agent`, restarts the user daemon if it was running before setup, and validates all 11 `macos.*` readiness checks.

### `sudo locald admin teardown`

`crates/locald-cli/src/macos/quiesce.rs` and `handlers/admin.rs` run a fail-closed `MacOsTeardownTransaction`: it boots out `com.locald.agent`, stops the daemon, holds `catalog.writer.lock` for the entire teardown, removes the `LaunchAgent` plist and `locald-agent.app`, boots out and removes `com.locald.helper` + plist + `helper-authority.json`, cleans stale sockets, and removes `publisher-installation-v1.json` **last** so discovery never reports "absent" while artifacts remain.

### Menu Bar Agent (`locald-agent.app`)

`crates/locald-agent/src/main.rs` runs as a macOS accessory (`NSApplicationActivationPolicy::Accessory`, no Dock icon). It polls the daemon (`GetDaemonIdentity` + `Status`), helper reachability, port 80, and CA trust every 3 seconds on a background thread, launches the pinned `LOCALD_DAEMON_PATH` when needed, and exposes status, dashboard access, managed-service restart, and a **Run Setup...** action when health checks fail. To avoid spawning `/usr/bin/security` and writing temporary PEM files on every 3-second tick, the poll loop caches `is_ca_trusted()` results for **5 minutes** when trusted and **15 seconds** when untrusted, invalidating immediately whenever `rootCA.pem` or `rootCA-key.pem` changes length/mtime (via `symlink_metadata`) or the running daemon PID changes (cold start or restart).

### Transactional `locald selfupgrade` (`UpgradePlatform`)

`crates/locald-cli/src/selfupgrade.rs` abstracts platform upgrade lifecycles behind the `UpgradePlatform` trait. `MacosUpgradePlatform`:

1. Verifies the downloaded release binary with `/usr/bin/codesign --verify --deep --strict` and `<new-exe> --version`.
2. Preflights `/usr/bin/sudo -v` before stopping any running services.
3. Quiesces `com.locald.agent` and the running daemon.
4. Atomically swaps the `locald` executable while preserving a `.old` backup.
5. Runs `sudo <new-exe> admin setup` to refresh the embedded `locald-agent.app`, `com.locald.helper`, and `helper-authority.json`.
6. Polls `GetDaemonIdentity` (confirming the running daemon executable matches the installed path and its normalized version matches the target release version) and `locald doctor --json` until healthy.
7. On any failure during activation or verification, quiesces the candidate runtime, atomically restores the `.old` backup, re-runs `sudo <old-exe> admin setup`, and verifies recovery against the restored executable path, the current build version (`LOCALD_BUILD_VERSION`), and `locald doctor --json`.

### macOS Doctor Checks (`crates/locald-cli/src/macos/report.rs`)

In standard mode, `locald doctor` runs 11 critical checks (`macos.console_user`, `macos.publisher.installation`, `macos.ca.material`, `macos.ca.permissions`, `macos.ca.trust`, `macos.agent.binary`, `macos.agent.launch_agent`, `macos.helper.binary`, `macos.helper.plist`, `macos.helper.authority`, `macos.helper.probe`). All 11 are skipped in explicit sandbox mode.

## 3. Linux Platform Stack (`locald-shim`)

On Linux, `locald admin setup` (self-elevating via `pkexec` when polkit is available, or `sudo`) extracts the embedded `SHIM_BYTES` to `<exe_dir>/locald-shim`, sets `chown root:root` and `chmod 4755`, optionally installs the polkit policy (`/usr/share/polkit-1/actions/dev.locald.policy`, falling back to `/etc/polkit-1/rules.d/50-dev.locald.rules` on read-only immutable distros), configures Root CA trust, establishes the cgroup v2 root, and validates readiness.

### Discovery, Integrity, and `FD_CLOEXEC`

- **Strict sibling discovery (`crates/locald-utils/src/shim.rs`)**: `shim::find()` and `shim::find_privileged()` look exclusively for `locald-shim` next to `std::env::current_exe()` (or in its parent directory for `cargo test` binaries under `deps/`). Daemon call sites never trigger interactive `sudo` prompts.
- **Exact byte integrity**: `locald doctor` and `admin setup` compare the installed shim byte-for-byte against embedded `SHIM_BYTES` (`shim::verify_integrity`); `--shim-version` (`LOCALD_EXPECTED_SHIM_VERSION`) remains supported when raw bytes are absent.
- **`FD_CLOEXEC` on received descriptors**: When `locald-shim bind <port> <socket_path>` transfers a listening descriptor via `SCM_RIGHTS`, `crates/locald-server/src/shim_client.rs` immediately sets `FD_CLOEXEC` (`F_SETFD`) on the received descriptor before wrapping it in `TcpListener` so child processes spawned by `locald` can never inherit ports `80`/`443` and pin them open across restarts.

### Subcommand Surface

- **Stable core**: `bind <port> <socket_path>`, `admin sync-hosts <domains...>`, `admin self-check`, `admin trust`, `admin install-polkit`, `admin cgroup setup|kill`, `debug port <port>`.
- **Nightly-only container surface**: `bundle run --bundle <path> --id <id>` (embedded `libcontainer`) and `admin cleanup <abs-path>` (restricted to paths containing `.locald`).

### `Privileged::acquire`, `DoctorReport`, and `FixKey`

`crates/locald-utils/src/privileged.rs` provides the shared Linux readiness engine used by `locald doctor` and `shim::tokio_command_privileged()`:

- `Privileged::acquire(AcquireConfig)` refuses to run inside containers (`environment.container`), runs `collect_report`, and returns `Ok(Privileged)` only when zero critical checks fail (`cgroup.v2`, `cgroup.root_ready`, `shim.present`, `shim.permissions`, `shim.integrity` / `shim.version`, `shim.usability`). Root CA absence is reported as a warning (`https.root_ca`).
- Failed checks map onto a small enum of canonical `FixKey` values (`RunAdminSetup`, `HostPolicyBlocksPrivilegedHelper`, `UnsupportedEnvironment`), consolidated and deduplicated by `consolidate_fixes` under property-test invariants (`proptest` verifying soundness, completeness, monotonicity, priority ordering, and `RunAdminSetup` dominance).

### Linux Parity Roadmap

Four Linux parity items are tracked for upcoming work:

1. **Minimal non-container stable `locald-shim`**: Today `crates/locald-shim` still compiles `libcontainer` unconditionally on Linux and `doctor` treats cgroup v2 root readiness as critical even though host `exec`/`worker` services use process groups rather than cgroups. Stable Linux builds are moving toward a minimal non-container shim that omits container/cgroup requirements when nightly container features are off.
2. **Linux `admin teardown`**: Currently `locald admin teardown` is implemented only on macOS (`handlers/admin.rs` returns an unsupported error on Linux).
3. **Transactional `LinuxUpgradePlatform`**: `LinuxUpgradePlatform` in `selfupgrade.rs` currently stops the daemon and swaps the binary without re-running `admin setup` or rolling back automatically.
4. **Atomic Linux `InstallationRecord` lifecycle**: Adding atomic `publisher-installation-v1.json` management to Linux `admin setup` and `admin teardown` will unlock `locald-publisher-protocol` in standard mode on Linux (currently active in Linux sandbox mode only).
