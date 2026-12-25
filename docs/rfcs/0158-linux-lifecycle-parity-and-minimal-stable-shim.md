---
stage: proposal
---

# RFC 0158: Linux Lifecycle Parity and Minimal Stable Shim

## Summary

This RFC brings Linux installation, HTTPS trust, self-upgrade, teardown, and standard-mode published services (`RFC 0155`) up to full lifecycle parity with macOS (`RFC 0157`), while trimming the stable Linux privileged helper (`locald-shim`) down to a small, auditable setuid leaf that requires neither `libcontainer` nor cgroup v2.

```sh
# Before (Linux, channel-stable):
sudo ~/.local/bin/locald admin setup     # fails without cgroup v2 root; writes root-owned CA key; installs broken polkit file
locald selfupgrade                       # stops daemon, swaps locald, leaves locald-shim stale, does not restart
sudo ~/.local/bin/locald admin teardown  # Error: Admin teardown is only supported on macOS.

# After (Linux, channel-stable):
sudo ~/.local/bin/locald admin setup     # atomic setuid shim, user-owned CA + verified system trust, InstallationRecord v1, restarts daemon
locald selfupgrade                       # preflight sudo, quiesce, atomic swap, admin setup, readiness check, automatic rollback
sudo ~/.local/bin/locald admin teardown  # quiesce, remove shim + managed hosts + legacy polkit/cgroup + system trust + InstallationRecord v1
```

Two architectural choices make this clean. First, we separate stable host-service privilege (binding ports `80` and `443`, syncing `/etc/hosts`, and inspecting listening sockets) from experimental container containment (`libcontainer`, `bundle run`, and cgroup v2 roots), gating the container machinery behind an optional `experimental-containers` feature on `locald-shim` and retiring `locald-shim admin trust` in favor of `sudo locald admin setup`. Second, we bring macOS's transactional lifecycle primitives to Linux without introducing a persistent Linux root daemon or desktop launcher: descriptor-anchored atomic installs, exclusive `catalog.writer.lock` daemon quiescence (preventing concurrent daemon launches mid-update), exact Root CA ownership repair, `publisher-installation-v1.json` ordering (written first on setup and removed last on teardown so external publishers can distinguish installed from absent cleanly), and full `UpgradePlatform` rollback.

## Motivation

After [RFC 0157](0157-macos-distribution-signing-and-selfupgrade.md) landed, macOS gained a coherent, fail-closed installation lifecycle: `install.sh` drops one self-contained executable, `sudo locald admin setup` repairs Root CA material, system trust, helper authority, and `publisher-installation-v1.json` in a single transaction, `locald selfupgrade` verifies candidates and rolls back automatically on failure, and `sudo locald admin teardown` leaves the machine verifiably clean. On Linux, the platform `locald` originally targeted first, everyday host-service users still hit five distinct cracks.

### Mandatory cgroups and `libcontainer` on stable host builds

Today, `crates/locald-shim/Cargo.toml` unconditionally compiles `libcontainer 0.5.7`, `signal-hook`, `libc`, `locald-utils` (solely for `admin trust`), and four completely unused crates (`caps`, `serde`, `serde_json`, `thiserror`) into every stable Linux release binary. Worse, `run_linux_setup()` in `crates/locald-cli/src/handlers/admin.rs` unconditionally executes `locald-shim admin cgroup setup` to create `/etc/systemd/system/locald.slice` or `/sys/fs/cgroup/locald`, and `crates/locald-utils/src/privileged.rs` emits `cgroup.v2` and `cgroup.root_ready` as `Severity::Critical` failures.

When a developer installs `channel-stable` on a Linux host without cgroup v2 delegation (for example, an older LTS workstation, a minimal VM, or a WSL2 instance without systemd), `Privileged::acquire` rejects every privileged operation, including binding ports `80` and `443` via `locald-shim bind`. None of `locald`'s stable service types (`exec`, `worker`, `postgres`, `site`, or `published`) ever create a cgroup or spawn an OCI container. Meanwhile, `.github/workflows/release.yml` compiles `locald-shim` twice per architecture (once inside `locald-cli/build.rs` and once in a separate `Build locald-shim` step) and packs an unused loose `locald-shim` next to `locald` in `locald-linux-<arch>.tar.gz`, even though `install.sh` explicitly ignores it.

### Fragile Root CA ownership and `ca_injector` trust failures

On macOS, `locald_utils::cert::repair_root_ca_in_dir` opens the certificate directory with `O_NOFOLLOW`, validates that `rootCA.pem` and `rootCA-key.pem` match, and enforces user ownership (`0700` directory, `0600` key, `0644` certificate). On Linux, those functions are gated behind `#[cfg(target_os = "macos")]`. Both `crates/locald-cli/src/trust.rs` and `crates/locald-shim/src/main.rs` still call `ensure_root_ca_in_dir()`, which uses `std::fs::create_dir_all` and `std::fs::write` with the active process UID and default umask. When `sudo locald admin setup` generates a fresh Root CA on Linux, `~/.locald/certs/rootCA-key.pem` lands on disk owned by `root:root` with mode `0644` under a standard `0022` umask, leaving the private key world-readable and unmanageable by the user.

Installing that certificate into the OS trust store relies on `ca_injector 0.1.2`, which fails in several quiet ways on real Linux systems. On Debian and Ubuntu it writes into distro-managed `/usr/share/ca-certificates` ahead of `/usr/local/share/ca-certificates`, and stages files through `/tmp` before renaming, failing with `EXDEV` whenever `/tmp` is a `tmpfs` mount. Under `sudo`, it probes raw `$HOME` instead of the invoking user's home directory, either missing or root-owning `$HOME/.pki/nssdb`, and invokes `certutil` without the required `sql:` database prefix. When `certutil` is absent on a headless or minimal Linux box, `ca_injector` fails the entire install, triggering fallback code in `trust.rs` and `locald-shim` that copies a duplicate anchor file without cleaning up the partial attempt. On top of that, `run_linux_setup()` currently swallows any error returned by `install_root_ca_into_trust_store()`, and `locald doctor` checks only whether `rootCA.pem` and `rootCA-key.pem` exist (`https.root_ca`, `Severity::Warning`) without checking permissions, key-pair validity, or whether the OS actually trusts the certificate.

### Incomplete `selfupgrade`, missing `admin teardown`, and dead polkit files

`LinuxUpgradePlatform` in `crates/locald-cli/src/selfupgrade.rs` was kept as a minimal pass-through during RFC 0157. Running `locald selfupgrade` on Linux stops the daemon, renames `~/.local/bin/locald` into place, leaves `~/.local/bin/locald-shim` at the old binary, skips verification and restart, and prints a note telling the user to run `locald up`. The next `locald` command immediately fails `shim.integrity` because the embedded shim no longer matches the file on disk. There is no upfront `sudo -v`, no readiness check, and no real rollback if activation fails.

Removing `locald` is even rougher: `handle_teardown()` in `crates/locald-cli/src/handlers/admin.rs` returns `"Admin teardown is only supported on macOS. On Linux, use your package manager."`, even though `install.sh` is the primary Linux installer. Meanwhile, `run_linux_setup()` still shells out to `locald-shim admin install-polkit`, writing `assets/dev.locald.policy` (or `/etc/polkit-1/rules.d/50-dev.locald.rules` on read-only `/usr` distros). Both files hardcode `/usr/local/bin/locald-shim` from the withdrawn container host-shim proposals ([RFC 0130](0130-host-shim-daemon.md) and [RFC 0154](0154-host-spawn-crate-guest-to-host-execution.md)), which does not even match `pkexec <exe_path> admin setup`.

### Standard-mode `RFC 0155` publication blocked on Linux

The server and client halves of [RFC 0155](0155-published-services-and-renewable-endpoint-leases.md) already have complete Linux kernel-authenticated transport support: `SO_PEERCRED`, `SO_PEERPIDFD` for process-birth identity, `SO_COOKIE` and `SO_NETNS_COOKIE` for loopback listener and network-namespace validation, and `SystemWakeMonitor` over `logind` (`libsystemd.so.0`). Yet `publisher_transport_activation_allowed(false)` in `crates/locald-server/src/boot/policy.rs` returns `false` on Linux. Standard-mode activation was intentionally held back until Linux has an atomic `InstallationRecord` v1 lifecycle: `probe_installation()` treats `Ok(None)` as safe direct-fallback authority only when both `publisher-installation-v1.json` and every other installation surface are absent, so publishing the record first during `admin setup` and removing it strictly last during `admin teardown` is what prevents a false-absence race while setup or removal is in flight.

### Drift around `RFC 0110` privilege acquisition

[RFC 0110](0110-privileged-capability-acquisition.md) established `Privileged::acquire` as the single gate between host readiness (`locald doctor`) and privileged execution so call sites cannot drift from diagnostics. While `crates/locald-server/src/shim_client.rs` routes port binding through `tokio_command_privileged()` (which calls `Privileged::acquire`), seven direct shim-discovery sites remain across `locald-cli`, `locald-server`, and `cnb-client` (cataloged in the Appendix).

## Guide-Level Explanation

### The organizing mental model

The fix rests on two boundaries that stay crisp from install through teardown.

First, **stable host privilege is separate from experimental container containment**. On `channel-stable`, Linux `locald` manages host processes, PostgreSQL clusters, static sites, and published services. The only ongoing privileged work the daemon ever delegates to a setuid binary is binding TCP ports `80` and `443`, maintaining the managed block in `/etc/hosts`, verifying root usability, and inspecting listening sockets for `locald debug port`. One-time Root CA trust installation belongs in `sudo locald admin setup` (matching macOS `locald trust`), not inside a setuid leaf that would otherwise have to link TLS crates and spawn root distro shell scripts. Keeping `locald-shim` to those four narrow operations in stable builds makes it tiny, fast to compile, easy to audit, and usable on any Linux host regardless of init system or cgroup delegation. Builds that opt into `experimental-containers` or `experimental-cnb` (such as `channel-nightly`) compile the container and cgroup subcommands into `locald-shim` and re-enable the cgroup readiness checks automatically.

Second, **Linux adopts macOS's transactional installation contract without adopting macOS's daemon supervision**. macOS needs `locald-agent.app`, a `LaunchAgent`, and an XPC `LaunchDaemon` because of Apple code signing, Gatekeeper, TCC protected-folder attribution, and XPC audit tokens. Linux has none of those constraints: the daemon already runs as a regular user process under `locald_utils::daemon::launch`, and a minimal setuid `locald-shim` already authenticates the short-lived privileged operations it performs without keeping a root daemon alive. What Linux does need from macOS is transactional discipline: `sudo` as the single escalation mechanism, descriptor-anchored atomic installs, `catalog.writer.lock` daemon quiescence during setup, upgrade, and teardown, exact Root CA ownership and verified system trust, and the `InstallationRecord` v1 linearization order that makes `RFC 0155` publisher discovery honest.

### Walking through one developer's Linux lifecycle

Consider Maya, a developer on an Ubuntu 24.04 workstation (or Fedora Workstation) working on a monorepo `acme` checked out in a main worktree (`~/src/acme`) and a linked feature worktree (`~/src/acme-wt-billing`), with a web app, an API worker, and a declared `published` workbench service in `locald.toml`. Her machine is a fresh dev environment: `libnss3-tools` (`certutil`) is not installed, and she does not have Docker or custom cgroup delegation configured.

#### 1. Fresh install and first-time setup

Maya installs `locald` using the same unprivileged command as her macOS teammates:

```sh
curl -fsSL https://raw.githubusercontent.com/wycats/locald/main/install.sh | sh
```

`install.sh` downloads `locald-linux-x86_64.tar.gz`, verifies its SHA256 digest, and atomically places the single `locald` executable at `~/.local/bin/locald` without touching `sudo`. It then instructs her to run privileged setup once:

```sh
sudo ~/.local/bin/locald admin setup
```

`admin setup` resolves Maya's account from `SUDO_UID`, `SUDO_GID`, and `SUDO_USER` (working identically over SSH, on a Wayland desktop, or on a headless server with no `/dev/console` check). It then executes a single ordered transaction:

1. Secures her standard data directory (`~/.local/share/locald`, mode `0700`, owned by Maya) and atomically writes `publisher-installation-v1.json` (`0600`) first, establishing the installation record before any other installation artifact exists.
2. Repairs or generates `~/.locald/certs/rootCA.pem` (`0644`) and `~/.locald/certs/rootCA-key.pem` (`0600`) under Maya's UID/GID inside an `O_NOFOLLOW`-anchored `0700` directory (handling OS-level symlinks such as `/home -> var/home` on Fedora Silverblue and Bazzite cleanly).
3. Installs the Root CA into Ubuntu's system trust store at `/usr/local/share/ca-certificates/locald-rootCA.crt`, runs `update-ca-certificates`, and verifies that the compiled system CA bundle accepts the exact certificate. Because Maya has not yet opened Chromium or Firefox, no NSS database exists in her home directory, so the best-effort NSS step quietly skips without failing setup. (If Maya were on a declarative distro like NixOS where `/etc/ssl/certs/ca-certificates.crt` is managed via `security.pki.certificateFiles`, `locald` verifies her declared CA directly from the compiled bundle; if her `$HOME` were mounted `nosuid`, `locald-shim admin self-check` fails immediately with a clear host-policy diagnostic rather than leaving a broken setup.)
4. Quiesces any running `locald` daemon by holding `catalog.writer.lock` and confirming the command socket is quiet.
5. Atomically installs the embedded minimal `locald-shim` to `~/.local/bin/locald-shim` via a sibling temp file (`fchown(0, 0)`, `fchmod(0o4755)`, `renameat`), eliminating both `ETXTBSY` and symlink races. No cgroup slice is created and no polkit file is written.
6. Runs the canonical `doctor` postflight checks to confirm shim integrity, usability, Root CA material/permissions/trust, and the publisher installation record are all green.

Maya runs `locald doctor` and sees every check pass and the host reported ready. She starts `acme` in both worktrees (`https://web.acme.localhost` and `https://web.billing.on.acme.localhost`), and her external workbench publisher calls `probe_installation()`, authenticates the standard-mode daemon over `/tmp/locald.sock`, and publishes `https://workbench.billing.on.acme.localhost` with zero manual port juggling.

Later, Maya installs Chromium and opens `https://web.acme.localhost`. If Chromium's local `~/.pki/nssdb` does not pick up the system store and `certutil` is missing, `locald doctor` reports a non-blocking `Warning` (`linux.ca.nss`) explaining that `libnss3-tools` (or `nss-tools`) is needed for browser NSS trust, while keeping core host services green. Once she installs `libnss3-tools` and re-runs `sudo ~/.local/bin/locald admin setup` (or `locald trust`, which delegates to the same setup path), `locald` drops privileges to Maya's UID/GID, adds the certificate to `sql:$HOME/.pki/nssdb` without ever creating root-owned files in her home directory, and clears the warning.

#### 2. Upgrading in place and rolling back a bad build

A week later, a new `locald` release ships while both of Maya's `acme` worktrees and her published workbench are running. She runs:

```sh
locald selfupgrade
```

Before touching her running services, `selfupgrade` downloads the tarball and `.sha256`, verifies the checksum, extracts `locald` into a temporary directory, runs `<candidate> --version` as a smoke test, and calls `sudo -v` so Maya enters her password while `acme` is still serving traffic. (If Maya were a sandbox-only user who had never run `admin setup`, `selfupgrade` would skip `sudo` altogether and only swap `~/.local/bin/locald`.)

Only after `sudo -v` succeeds does the interruption begin. `selfupgrade` quiesces the running daemon cleanly (waiting for `catalog.writer.lock` and `daemon/owner.lock` to clear), saves `~/.local/bin/locald.old`, atomically swaps the new binary into `~/.local/bin/locald`, and runs `sudo -- ~/.local/bin/locald admin setup` to align `locald-shim` and host readiness. Once `admin setup` returns, the unprivileged `selfupgrade` process itself restarts the daemon directly in Maya's own user session (preserving her `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`, and `PATH`), polls `GetDaemonIdentity` (checking both executable path and target version) and `locald doctor --json` until all critical checks pass, deletes `.old`, and returns. Both `acme` worktrees recover automatically.

Now consider the failure case: suppose the candidate release has a regression that causes `admin setup` or post-upgrade `doctor --json` readiness to fail. Instead of leaving Maya with a mismatched `locald` and `locald-shim` and a stopped daemon, `selfupgrade` quiesces any half-started candidate daemon, atomically restores `~/.local/bin/locald.old` over `~/.local/bin/locald`, runs `sudo -- ~/.local/bin/locald admin setup` from the restored binary to re-align `locald-shim`, restarts her previous daemon in her user session, verifies the previous version reports healthy via `GetDaemonIdentity` and `doctor --json`, and exits non-zero with the original error.

#### 3. Clean teardown

When Maya finishes her project or moves to another machine, she removes `locald` cleanly:

```sh
sudo ~/.local/bin/locald admin teardown
rm -f ~/.local/bin/locald
```

`admin teardown` quiesces the running daemon while holding `catalog.writer.lock`, removes `~/.local/bin/locald-shim`, clears the `# BEGIN locald`..`# END locald` block from `/etc/hosts`, deletes any legacy polkit files (`/usr/share/polkit-1/actions/dev.locald.policy`, `/etc/polkit-1/rules.d/50-dev.locald.rules`) and any legacy cgroup root (`/etc/systemd/system/locald.slice` or `/sys/fs/cgroup/locald`), removes the system trust-store anchor (and any NSS entries) while preserving Maya's `~/.locald/certs/` and project catalog, cleans up stale command and publisher sockets, and deletes `publisher-installation-v1.json` as the final step before releasing the lock. Between `admin teardown` and `rm -f ~/.local/bin/locald`, `probe_installation()` intentionally reports a missing-record error because the `locald` executable is still on `PATH`; once Maya deletes `~/.local/bin/locald`, every evidence surface is gone and `probe_installation()` returns `Ok(None)` (positive absence).

## Reference-Level Explanation

### Minimal stable `locald-shim` and feature gating

`crates/locald-shim/Cargo.toml` defines one optional feature, `experimental-containers`, off by default:

```toml
[features]
default = []
experimental-containers = [
  "dep:libcontainer",
  "dep:signal-hook",
  "dep:libc",
]
```

The four unused dependencies (`caps`, `serde`, `serde_json`, and `thiserror`), `ca_injector`, and `locald-utils` are removed completely from `crates/locald-shim/Cargo.toml` (`locald-utils` was only ever imported for `admin trust`, which is retired from the shim below). `libcontainer`, `signal-hook`, and `libc` become optional dependencies enabled solely by `experimental-containers`. The `nix` feature list is narrowed to `user`, `socket`, and `uio` in stable mode, adding `process` and `signal` only when `experimental-containers` is enabled.

In `crates/locald-shim/src/main.rs`, the CLI surface splits cleanly along the feature boundary:

| Subcommand | Stable (`default`) | Nightly (`experimental-containers`) | Purpose |
| --- | --- | --- | --- |
| `--shim-version` | Yes | Yes | Print `CARGO_PKG_VERSION` |
| `bind <port> <socket>` | Yes | Yes | Bind TCP port `< 1024`, pass FD via `SCM_RIGHTS` |
| `admin sync-hosts [domains...]` | Yes | Yes | Atomically replace managed `/etc/hosts` block via `locald-hosts` |
| `admin self-check` | Yes | Yes | Non-destructive root-privilege usability probe |
| `debug port <port>` | Yes | Yes | Inspect listening processes via `listeners` |
| `bundle run --bundle --id` | No | Yes | Run OCI bundle via `libcontainer` |
| `admin cgroup setup \| kill` | No | Yes | Establish or prune locald cgroup v2 hierarchy |
| `admin cleanup <path>` | No | Yes | Remove container-owned `.locald` directory |
| `admin trust` | Removed | Removed | Retired from shim; `locald trust` delegates to `sudo locald admin setup` |
| `admin install-polkit` | Removed | Removed | Retired legacy polkit installation |

Retiring `admin trust` from `locald-shim` resolves two problems at once: it keeps the setuid leaf free of `locald-utils`, TLS parsing, and root shell invocations (`update-ca-certificates`, `update-ca-trust`, `certutil`), and it aligns Linux `locald trust` with macOS `crates/locald-cli/src/trust.rs`, where `locald trust` simply runs `admin setup` under `sudo` with a single `SUDO_*` invoking-user contract.

In `admin self-check`, verifying `Uid::effective().is_root()` proves that the filesystem did not ignore the setuid bit (`nosuid`, `PR_SET_NO_NEW_PRIVS`, or LSM policy). The cgroup controller read inside `admin self-check` is gated behind `#[cfg(feature = "experimental-containers")]` so stable self-checks never touch `/sys/fs/cgroup`.

#### Build and release feature propagation

`crates/locald-cli/build.rs` propagates `experimental-containers` into the nested `locald-shim` build whenever `locald-cli` is compiled with `experimental-containers` or `experimental-cnb`, isolating stable and container nested target directories so channel switches do not thrash build caches. Release builds prebuild the stable `locald-shim` once via `LOCALD_PREBUILT_SHIM_PATH` and package only the single `locald` binary into `locald-linux-<arch>.tar.gz`, matching macOS and `install.sh` (exact workflow steps are in the Appendix).

### Shared Unix Root CA repair and native `locald_utils::linux_trust`

#### Promoting descriptor-anchored Root CA management to `cfg(unix)`

In `crates/locald-utils/Cargo.toml`, `x509-parser = "0.18.0"` moves from `[target.'cfg(target_os = "macos")'.dependencies]` to `[target.'cfg(unix)'.dependencies]`. In `crates/locald-utils/src/cert.rs`, `repair_root_ca_in_dir`, `validate_root_ca_material_in_dir`, and `validate_root_ca_permissions_in_dir` (along with their descriptor-anchored directory and publication helpers) are promoted from `#[cfg(target_os = "macos")]` to `#[cfg(unix)]`.

One Linux-specific adjustment is required for `open_or_create_real_directory` and the shared anchored filesystem helpers. On OSTree and Atomic Linux desktops (Fedora Silverblue, Kinoite, Bazzite), `/home` is a root-owned OS symlink to `var/home`, and tools such as Stow or Home Manager may symlink ancestor directories above `locald`'s own state. Walking every component from `/` with `O_NOFOLLOW` fails with `ELOOP` on those systems. Shared Unix anchored helpers therefore canonicalize trusted OS-level root-owned mount prefixes (or anchor at the canonicalized `owner.home` returned from `/etc/passwd`) and enforce strict `O_NOFOLLOW` on `locald`-owned subdirectories and leaf files (`certs/`, `rootCA.pem`, `rootCA-key.pem`, `locald/`, `publisher-installation-v1.json`, `locald-shim`).

On Linux, `admin setup` (and `locald trust`, which delegates to `admin setup`) calls `repair_root_ca_in_dir(&certs_dir, owner.uid, owner.gid)` instead of `ensure_root_ca_in_dir()`. This guarantees that `~/.locald/certs` is always a real `0700` directory owned by the invoking user, `rootCA-key.pem` is `0600` owned by the invoking user, `rootCA.pem` is `0644` owned by the invoking user, and existing partial or mismatched CA material is never silently overwritten. Existing Linux installs that previously ended up with `root:root` CA files are repaired cleanly in place on the next `sudo locald admin setup`.

#### Replacing `ca_injector` with `locald_utils::linux_trust`

`ca_injector` is removed from both `crates/locald-cli/Cargo.toml` and `crates/locald-shim/Cargo.toml`. A new Linux-only module `crates/locald-utils/src/linux_trust.rs` provides four explicit operations: `detect_store()`, `probe_system_trust(cert_path)`, `install_system_trust(cert_path)`, and `uninstall_system_trust()`, plus best-effort user NSS helpers `probe_user_nss(cert_path, owner)`, `sync_user_nss(cert_path, owner)`, and `uninstall_user_nss(owner)`.

System trust-store detection inspects canonical distro anchor directories in deterministic order:

| Distro family | Anchor path | Refresh command | Compiled system bundle (probe) |
| --- | --- | --- | --- |
| Debian / Ubuntu | `/usr/local/share/ca-certificates/locald-rootCA.crt` | `update-ca-certificates` | `/etc/ssl/certs/ca-certificates.crt` |
| Fedora / RHEL / CentOS / Rocky | `/etc/pki/ca-trust/source/anchors/locald-rootCA.pem` | `update-ca-trust extract` | `/etc/pki/tls/certs/ca-bundle.crt` |
| Arch / Manjaro | `/etc/ca-certificates/trust-source/anchors/locald-rootCA.crt` | `trust extract-compat` | `/etc/ca-certificates/extracted/tls-ca-bundle.pem` |
| openSUSE / SLES | `/usr/share/pki/trust/anchors/locald-rootCA.pem` | `update-ca-certificates` | `/var/lib/ca-certificates/ca-bundle.pem` |

Anchor writes never stage through `/tmp` (avoiding `EXDEV` across mounts). Instead, `install_system_trust` uses descriptor-anchored (`O_NOFOLLOW`) temp-file creation inside the canonicalized target anchor directory itself, writes exact PEM bytes with mode `0644` owned by `0:0`, `fsync`s, atomically renames into place via `renameat`, and runs the distro's refresh tool with a bounded timeout (60 seconds) and `ProcessSpawnBarrier` coordination. If a legacy duplicate file exists from `ca_injector` at `/usr/share/ca-certificates/locald-rootCA.crt` (or `/usr/local/share/ca-certificates/` under an older filename) with the exact `locald Development CA` subject, `install_system_trust` and `uninstall_system_trust` remove it cleanly so duplicate anchors do not linger.

`probe_system_trust(cert_path)` returns a typed `LinuxTrustReadiness` enum (mirroring `macos_trust::TrustReadiness`):

- `Ready`: either a known mutable store has an exact DER match in both its anchor file and its compiled system CA bundle, or (on declarative/read-only distros where no mutable anchor directory exists) a standard compiled system CA bundle (`SSL_CERT_FILE` if set and absolute, `/etc/ssl/certs/ca-certificates.crt`, or `/etc/ssl/cert.pem`) contains an exact DER match for `cert_path`.
- `MissingAnchor`: a known mutable store exists, but the anchor file is absent.
- `MismatchedAnchor`: the anchor file exists but holds a different certificate (for example, after CA regeneration).
- `BundleNotUpdated`: the anchor file matches, but the compiled system bundle does not yet include the certificate (for example, `update-ca-certificates` failed or was skipped).
- `UnsupportedStore`: no known mutable anchor directory exists and the certificate is not present in any standard compiled system bundle.

Supporting read-only bundle fallback means users on declarative distributions such as NixOS (via `security.pki.certificateFiles`) or Alpine reach `Ready` cleanly in `admin setup`, `doctor`, `selfupgrade`, and daemon startup instead of being permanently blocked by `UnsupportedStore`. When `admin setup` encounters an unsupported mutable store whose certificate is not yet in the compiled bundle, it fails closed with an actionable message pointing directly to `~/.locald/certs/rootCA.pem`. Checking exact DER membership in the compiled system bundle keeps `locald doctor` read-only, fast (single file parse, no subprocess spawn), and immune to false positives where an anchor file was copied without running the distro refresh command.

#### Best-effort per-user browser NSS trust

Chromium, Chrome, Brave, Vivaldi, and Firefox on Linux may consult per-user NSS databases rather than (or in addition to) the OS CA bundle:

- Chromium-family shared NSS DB: `$USER_HOME/.pki/nssdb` (and snap/flatpak profile paths only if present and user-owned).
- Firefox profiles: `$USER_HOME/.mozilla/firefox/*/cert9.db` (plus Snap/Flatpak Firefox paths when present).

When `sync_user_nss` runs during `sudo locald admin setup`, it discovers existing user-owned `cert9.db` directories (never creating new browser profile directories that do not exist). For each discovered database, if `certutil` is available in a trusted system path (`/usr/bin/certutil`, `/usr/local/bin/certutil`), `locald` spawns `certutil` **with privileges dropped to `(owner.uid, owner.gid)`** (via `uid`/`gid` pre-exec drop or equivalent) using the explicit `sql:<dir>` database prefix and nickname `locald Development CA`, replacing any stale entry for that nickname with the exact current `rootCA.pem`. Dropping privileges guarantees setup can never leave root-owned `cert9.db` or `key4.db` files inside the user's home directory.

If `certutil` is not installed:

- When no user NSS databases exist (headless servers, CI runners, curl/Node/Go-only boxes), `sync_user_nss` succeeds silently and `doctor` reports `linux.ca.nss` as `Status::Pass` or `Status::Skip` (`Severity::Info`).
- When one or more user NSS databases exist, `sync_user_nss` logs an actionable hint and does **not** fail `admin setup`; `doctor` reports `linux.ca.nss` as `Status::Fail` with `Severity::Warning` and distro-appropriate package advice (`libnss3-tools` / `nss-tools` / `nss`).

### Uniform `sudo` and transactional Linux `admin setup` / `admin teardown`

#### Retiring polkit and `pkexec`

`locald` retires polkit/`pkexec` across the codebase:

- `crates/locald-cli/src/handlers/admin.rs`: remove `prefer_polkit` branching in `exec_current_exe_as_root`; interactive non-root `locald admin setup` and `locald admin teardown` re-exec via `sudo -- <exe_path> <args>`.
- `crates/locald-cli/src/utils.rs`: remove `pkexec` prompts and branches in `offer_first_run_setup()`.
- `crates/locald-utils/src/shim.rs`: remove `is_polkit_available`, `install_polkit_policy`, `is_polkit_policy_installed`, and polkit constants.
- `crates/locald-shim/src/main.rs`: remove `AdminCommand::InstallPolkit` and `include_bytes!("../../../assets/dev.locald.policy")`.
- Remove `assets/dev.locald.policy` from the repository.

Linux `admin setup` and `admin teardown` both opportunistically remove any legacy `/usr/share/polkit-1/actions/dev.locald.policy` and `/etc/polkit-1/rules.d/50-dev.locald.rules` files (via anchored unlink, ignoring `ENOENT` and `EROFS` on read-only `/usr` during cleanup) so upgrading users do not carry dead policy files forward.

#### Invoking-user resolution without `/dev/console`

Unlike macOS (`crates/locald-cli/src/macos/setup.rs::resolve_setup_owner`), Linux setups routinely run over SSH, inside `tmux`, under Wayland sessions, or on headless servers where `/dev/console` is owned by `root` rather than the invoking user. Linux `resolve_setup_owner()` cross-checks `SUDO_UID`, `SUDO_GID`, and `SUDO_USER` against `nix::unistd::User::from_name` and `User::from_uid`:

- Rejects missing `SUDO_UID`, `SUDO_GID`, or `SUDO_USER` with a clear message instructing the user to invoke the command via `sudo` from their non-root user session. Standard `sudo` is the sole supported privilege elevator; alternative elevators such as `doas` or `run0` are intentionally out of scope for now rather than failing with opaque environment errors.
- Rejects `uid == 0`, `gid == 0`, or `name == "root"` (standard-mode locald always belongs to a non-root user account).
- Verifies that `by_name.uid == uid`, `by_name.gid == gid`, `by_uid.name == name`, and `by_uid.gid == gid`.
- Resolves `owner.home = by_name.dir` (guaranteed absolute from `/etc/passwd`, canonicalized when anchoring `locald`-owned subtrees).

Whenever `locald` itself invokes `sudo` (re-execing `admin setup` / `admin teardown`, preflighting `sudo -v`, or activating upgrades), it resolves `sudo` across trusted system paths (`/usr/bin/sudo`, `/run/wrappers/bin/sudo` for NixOS/Guix, `/usr/local/bin/sudo`, `/bin/sudo`) instead of hardcoding `/usr/bin/sudo`. Any lingering `PKEXEC_UID` lookups in `crates/locald-utils/src/cert.rs` and `crates/locald-shim/src/main.rs` are removed so invoking-user identity has a single coherent contract.

#### Descriptor-anchored atomic `locald-shim` installation

`locald_utils::shim::install()` currently calls `std::fs::write(path, bytes)` followed by `chown(path)` and `set_permissions(path, 0o4755)`. Writing directly to a live executable fails with `ETXTBSY` if any shim invocation is in flight, exposes a brief window where the file is root-owned or truncated, and follows symlinks at `path`.

This RFC replaces `shim::install()` with a descriptor-anchored atomic install (reusing the same `atomic_install_file_at` pattern already proven in `crates/locald-cli/src/macos/fs.rs`, extracted into a shared Unix helper module):

1. Open the canonical parent directory of `shim_path` (resolving OS-level mount symlinks such as `/home -> var/home` once at the directory anchor, then holding an `O_DIRECTORY | O_CLOEXEC` file descriptor so subsequent leaf operations never re-traverse paths).
2. Inspect any existing `locald-shim` entry with `fstatat(..., AT_SYMLINK_NOFOLLOW)` and refuse non-regular files (such as symlinks or directories).
3. Create a unique sibling temporary file `.locald-shim.tmp.<pid>.<seq>` with `O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC` and initial mode `0o600`.
4. Write all embedded `SHIM_BYTES`, call `fchown(&file, Some(0), Some(0))`, call `fchmod(&file, 0o4755)` (in that order, because Linux clears the setuid bit on `fchown`), and `fsync(&file)`.
5. Atomically publish with `renameat(&dir, tmp_name, &dir, "locald-shim")` and `fsync(&dir)`.
6. On any error before `renameat`, unlink the temporary file.

#### Linux transactional `admin setup` sequence

A new `crates/locald-cli/src/linux/` module (mirroring `crates/locald-cli/src/macos/{paths,fs,quiesce,setup,report}.rs`) structures Linux setup as an explicit, testable transaction with a `LinuxSetupPlatform` trait:

1. **Resolve owner and paths:** Validate `SetupOwner` (`uid`, `gid`, `home`), canonicalize the current `locald` executable, compute `shim_path = <exe_dir>/locald-shim`, `certs_dir = <home>/.locald/certs`, and `data_dir` (see Unresolved Question #1 on `XDG_DATA_HOME`).
2. **Publish `publisher-installation-v1.json` first:** Ensure `data_dir` exists (`0700`, `owner.uid:owner.gid`) and atomically install `publisher-installation-v1.json` (`0600`, `owner.uid:owner.gid`) with `InstallationRecord::v1()`. Publishing this record before any other artifact satisfies `locald-publisher-client`'s linearization invariant.
3. **Repair Root CA and configure trust:** Call `locald_utils::cert::repair_root_ca_in_dir(&paths.certs, owner.uid, owner.gid)`. Call `linux_trust::install_system_trust(&ca.paths.cert_path)` (fail-closed: failure aborts setup with an actionable error instead of silently printing a warning; declarative distros whose compiled bundle already trusts the exact CA pass cleanly). Run best-effort `linux_trust::sync_user_nss(&ca.paths.cert_path, &owner)`.
4. **Quiesce running daemon:** Acquire `DaemonQuiescence` by stopping any running daemon via `locald_utils::daemon::stop` + verified IPC `Shutdown`, acquiring an exclusive non-blocking `flock` on `<data_dir>/catalog.writer.lock` (mode `0600`, owned by `owner.uid:owner.gid`), and confirming the command socket stays absent across the 500ms stability window. Record `daemon_was_running`.
5. **Install minimal `locald-shim` and clean legacy artifacts:** While `DaemonQuiescence` fences daemon restarts, atomically install `SHIM_BYTES` to `<exe_dir>/locald-shim` (`0:0`, `0o4755`) and remove any legacy polkit policy/rules files. Only when compiled with `experimental-containers` (or `experimental-cnb`), run `<shim_path> admin cgroup setup`.
6. **Release quiescence and start daemon if standalone setup stopped one:** Drop `DaemonQuiescence`. When standalone `sudo locald admin setup` observed `daemon_was_running == true` before quiescence, start the daemon back up as the invoking user via `<sudo> -u <user> -H -- <daemon_exe> server start`, setting `HOME=<owner.home>` and forwarding `XDG_RUNTIME_DIR` only if it is an existing `0700` directory owned by `owner.uid`. (During `locald selfupgrade`, the daemon is already stopped before `admin setup` runs, so `daemon_was_running` is false here and the unprivileged `selfupgrade` parent starts the daemon directly in the user's real session.)
7. **Postflight verification:** Collect the canonical Linux doctor report in setup-postflight mode (`ReportCaller::SetupRoot`, which validates paths against the resolved `SetupOwner` rather than ambient `geteuid() == 0`) and fail closed if any `Severity::Critical` check fails.

#### Linux transactional `admin teardown` sequence

`sudo locald admin teardown` on Linux implements `LinuxTeardownTransaction`, mirroring `MacOsTeardownTransaction` in `crates/locald-cli/src/macos/quiesce.rs`:

1. **Quiesce and fence:** Resolve `SetupOwner` and acquire `DaemonQuiescence` (stopping the daemon and holding exclusive `flock` on `<data_dir>/catalog.writer.lock` for the entire teardown so no concurrent CLI command can respawn the daemon mid-removal).
2. **Remove privileged binary and host mutations:**
   - Remove `<exe_dir>/locald-shim` (anchored, verifying regular file before unlink).
   - Clear the managed `# BEGIN locald`..`# END locald` section from `/etc/hosts` via `locald_hosts::replace_hosts_file(Path::new("/etc/hosts"), &HostSet::default())`.
   - Remove any legacy polkit files (`/usr/share/polkit-1/actions/dev.locald.policy`, `/etc/polkit-1/rules.d/50-dev.locald.rules`).
   - Remove any legacy cgroup root if present: if `/etc/systemd/system/locald.slice` exists, stop `locald.slice`, unlink the unit file, and run `systemctl daemon-reload`; if `/sys/fs/cgroup/locald` exists and is empty, remove it.
   - Uninstall the system trust-store anchor via `linux_trust::uninstall_system_trust()` and best-effort remove NSS entries via `linux_trust::uninstall_user_nss(&owner)` (see Unresolved Question #4).
3. **Remove stale sockets:** Descriptor-anchored removal of stale `<data_dir>/run/publisher-v1.sock` (owner-controlled parent) and stale `/tmp/locald.sock` (verifying `/tmp` is root-owned sticky `01777`, entry is a socket owned by `owner.uid`, and no listener responds).
4. **Remove `publisher-installation-v1.json` strictly last:** Unlink `<data_dir>/publisher-installation-v1.json` only after every step above succeeds, then release `catalog.writer.lock`.

What teardown **preserves** is deliberate and matches macOS's non-destructive uninstall boundary: user project configurations (`locald.toml`), the user's catalog and global config under `~/.config/locald` and `~/.local/share/locald`, the user-owned Root CA keypair under `~/.locald/certs/` (so re-running `admin setup` does not unnecessarily churn CA identity), and the `locald` binary itself (the user runs `rm -f ~/.local/bin/locald` as the final unprivileged command).

### Transactional `LinuxUpgradePlatform`

`LinuxUpgradePlatform` in `crates/locald-cli/src/selfupgrade.rs` is brought to full parity with `MacosUpgradePlatform`, reusing the existing `UpgradePlatform` trait and shared orchestrator in `upgrade_with()`:

- **`artifact_name(arch)`:** Returns `locald-linux-{arch}` (`x86_64` or `aarch64`).
- **`verify_extracted_binary(new_exe)`:** Verifies `new_exe` is a regular file and runs `<new_exe> --version` with a 15-second timeout, asserting exit status 0 and non-empty stdout before any live state is touched.
- **`preflight(current_exe, _work_dir)`:** Captures `uid = geteuid()`, `home`, `was_running = is_daemon_running()?`, and `had_setup` (true when `<exe_dir>/locald-shim` or `<standard_data_dir>/publisher-installation-v1.json` exists). Only when `had_setup || was_running` is true does `preflight` run `<sudo> -v` upfront so password authentication finishes while existing services remain online; sandbox-only users who never ran `admin setup` are never forced through `sudo`.
- **`quiesce_runtime(preflight)`:** Stops the running daemon via `locald_utils::daemon::stop` (with verified IPC `Shutdown` fallback for legacy daemons), waits for `daemon::wait_for_release` and `Ping` absence within `DAEMON_STOP_TIMEOUT` (15 seconds).
- **`activate_installed(installed_exe, _backup_exe, preflight)`:** When `preflight.had_setup || preflight.was_running` is true, executes `<sudo> -- <installed_exe> admin setup` with `ADMIN_SETUP_TIMEOUT` (120 seconds) and inherited stdio. Because `quiesce_runtime` already stopped the daemon before `admin setup` ran (and Linux has no LaunchAgent to restart it automatically), `activate_installed` itself launches `<installed_exe> server start` as the unprivileged invoking user whenever `preflight.was_running` is true, preserving the user's real session environment (`XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`, `PATH`).
- **`verify_ready(installed_exe, expected_version, preflight)`:** When `preflight.had_setup || preflight.was_running` is true, polls up to `VERIFY_READY_TIMEOUT` (60 seconds), running `<installed_exe> doctor --json` and validating `evaluate_doctor_json()` (`mode == CleanupMode::Enabled` and zero `Severity::Critical` failures). When `preflight.was_running` is true, also verifies `GetDaemonIdentity` reports `executable == installed_exe` and `version == expected_version`.
- **`rollback(installed_exe, backup_exe, preflight)`:** Quiesces any candidate daemon, atomically restores `backup_exe` over `installed_exe`, and if `preflight.had_setup || preflight.was_running`, runs `<sudo> -- <installed_exe> admin setup`, restarts the restored daemon in the user's session if `preflight.was_running`, and runs `verify_ready` against `env!("LOCALD_BUILD_VERSION")`.
- **`post_upgrade_note()`:** Prints a concise confirmation that `locald`, `locald-shim`, and the daemon (if previously running) are up to date, removing the obsolete `check_shim_version()` warning.

#### Fixing `CleanupMode` for stable Linux builds

Currently, `crates/locald-utils/src/privileged.rs` computes `mode` exclusively from cgroup readiness:

```rust
let mode = if cgroup_v2_available && root_ready {
    CleanupMode::Enabled
} else {
    CleanupMode::Degraded
};
```

Meanwhile, `evaluate_doctor_json()` in `crates/locald-cli/src/selfupgrade.rs` requires `report.mode == CleanupMode::Enabled`. Under this RFC, when `locald` is built without `experimental-containers`, `mode` is `CleanupMode::Enabled` whenever `!report.has_critical_failures()` (matching macOS `macos/report.rs`). When `experimental-containers` is enabled, cgroup v2 readiness remains part of the critical check set and `CleanupMode::Enabled` continues to require a ready cgroup root.

### Standard-mode `RFC 0155` activation, Linux doctor checks, and `InstallationRecord` v1 evidence

#### Enabling standard-mode publisher transport on Linux

Once transactional Linux `admin setup`, `admin teardown`, `doctor`, and Linux evidence probing are in place, `publisher_transport_activation_allowed()` in `crates/locald-server/src/boot/policy.rs` changes on Linux from `sandbox` to `true`, matching macOS. Standard-mode Linux daemons also perform the same startup CA trust preflight as macOS (`validate_linux_standard_preflight` checking `linux_trust::probe_system_trust`), failing closed if the Root CA is missing or untrusted.

#### Linux `collect_evidence()` in `locald-publisher-client`

In `crates/locald-publisher-client/src/installation.rs`, `select_standard_home` requires an absolute `HOME` on both macOS and Linux (`cfg!(any(target_os = "macos", target_os = "linux"))`). Under `#[cfg(target_os = "linux")]`, `collect_evidence()` inspects the exact durable Linux installation surfaces that `admin teardown` guarantees removing before unlinking `publisher-installation-v1.json`:

- `<dir>/locald-shim` in every directory listed in `trusted_path`, plus `$HOME/.local/bin/locald-shim` when `home` is present (catching an orphaned setuid shim even if a user deleted `locald` without running `admin teardown`).
- Legacy polkit artifacts (`/usr/share/polkit-1/actions/dev.locald.policy`, `/etc/polkit-1/rules.d/50-dev.locald.rules`) when `include_system_evidence` is true.
- Legacy systemd cgroup slice unit (`/etc/systemd/system/locald.slice`) when `include_system_evidence` is true.
- Canonical system CA anchor paths managed by `linux_trust` (`/usr/local/share/ca-certificates/locald-rootCA.crt`, `/etc/pki/ca-trust/source/anchors/locald-rootCA.pem`, `/etc/ca-certificates/trust-source/anchors/locald-rootCA.crt`, `/usr/share/pki/trust/anchors/locald-rootCA.pem`) when `include_system_evidence` is true.
- Shared surfaces already checked: `command_socket_evidence` (`/tmp/locald.sock`), `<data_dir>/run/publisher-v1.sock`, and `locald` on `trusted_path`.

Ephemeral kernel state and best-effort historical cleanup (`/sys/fs/cgroup/locald`, legacy `ca_injector` duplicates in `/usr/share/ca-certificates/`) are cleaned up opportunistically by `admin teardown` and `install_system_trust`, rather than included in `collect_evidence()`, keeping the positive-absence evidence list strictly aligned with the artifacts `admin teardown` deterministically removes. Because `admin setup` publishes `publisher-installation-v1.json` first and `admin teardown` removes every listed evidence surface before deleting `publisher-installation-v1.json` last (under `catalog.writer.lock`), `probe_installation()`'s double-check linearization point holds on Linux exactly as it does on macOS.

#### Canonical Linux `doctor` check set

The Linux `DoctorReport` preserves existing shim and environment check IDs, gates `cgroup.v2` and `cgroup.root_ready` behind `#[cfg(feature = "experimental-containers")]`, and adds the missing parity checks:

| Check ID | Severity | Active when | Verifies |
| --- | --- | --- | --- |
| `environment.container` | `Critical` | Running inside container | Fails closed with host-only guidance when container environment is detected |
| `linux.publisher.installation` | `Critical` | Always (standard mode) | `<data_dir>` is `0700` user-owned; `publisher-installation-v1.json` is `0600` user-owned and validates as `InstallationRecord` v1 |
| `linux.ca.material` | `Critical` | Always (standard mode) | `~/.locald/certs/rootCA.pem` and `rootCA-key.pem` are valid, matched `locald Development CA` material |
| `linux.ca.permissions` | `Critical` | Always (standard mode) | `~/.locald/certs` is `0700`, key is `0600`, cert is `0644`, all owned by invoking user |
| `linux.ca.trust` | `Critical` | Always (standard mode) | `linux_trust::probe_system_trust` returns `Ready` (exact DER match in anchor + compiled bundle, or read-only compiled bundle on declarative distros) |
| `linux.ca.nss` | `Warning` | User NSS DB detected | Existing user `cert9.db` contains exact `rootCA.pem` (or `Info`/`Skip` when no user NSS DB exists) |
| `shim.present`, `shim.permissions`, `shim.integrity`, `shim.version`, `shim.usability` | `Critical` | Always (standard mode) | Sibling `locald-shim` is `root:root`, `0o4755`, matches embedded `SHIM_BYTES` (or `expected_shim_version` when bytes are omitted), and passes `admin self-check` |
| `cgroup.v2`, `cgroup.root_ready` | `Critical` | `experimental-containers` only | Cgroup v2 mount and `/sys/fs/cgroup/locald.slice` or `/sys/fs/cgroup/locald` established |

The old warning-only `https.root_ca` check is replaced by the three precise `linux.ca.*` checks, mirroring macOS's `macos.ca.material`, `macos.ca.permissions`, and `macos.ca.trust`. In explicit sandbox mode, `doctor` returns a clean sandbox report (matching macOS `sandbox_report()`).

### Sealing `RFC 0110` `Privileged::acquire` and CLI preflight

Every remaining direct shim lookup (`find_privileged()`, `get_configured_shim()`, and duplicate `shim::find()` / `is_privileged()` probes) is routed through `Privileged::acquire` or the canonical Linux preflight report, and `find_privileged()` / `get_configured_shim()` are removed or restricted to `pub(crate)` inside `locald-utils` so future code cannot reintroduce bypasses. For everyday CLI preflight (`check_installation()`), Linux mirrors macOS's steady-state optimization: when the daemon is already running (having passed full startup preflight), CLI invocations still verify local shim integrity, `linux.publisher.installation`, and Root CA material/permissions/bundle membership in a few milliseconds, skipping only the subprocess spawn for `locald-shim admin self-check`. First-run interactive setup remains offered when `shim.present` fails on a TTY. The per-file migration inventory is listed in the Appendix.

### Privileged Linux CI E2E coverage

`.github/workflows/ci.yml` currently runs privileged `sudo locald admin setup` only in the `--all-features` (nightly) lane, leaving `channel-stable` untested under real root privileges. This RFC adds a privileged `channel-stable` Linux lifecycle E2E job on `ubuntu-latest` that exercises the full user journey against the real Debian/Ubuntu trust store and standard-mode daemon: verifying a container-free `locald-shim`, `admin setup`, `doctor --json`, standard-mode HTTPS + `RFC 0155` published-service leases, transactional `LinuxUpgradePlatform` (both happy-path and rollback), and `admin teardown` followed by `probe_installation() == Ok(None)`. The exact E2E sequence is detailed in the Appendix.

## Drawbacks

Maintaining `locald_utils::linux_trust` in-house means `locald` owns the table of mutable Linux distribution trust-store paths and refresh commands (Debian/Ubuntu, Fedora/RHEL, Arch, openSUSE). Declarative or non-standard distributions (such as NixOS or bespoke Alpine configurations) require the user to declare `~/.locald/certs/rootCA.pem` in their system configuration once, after which read-only bundle verification in `probe_system_trust()` keeps `doctor`, `selfupgrade`, and daemon startup green.

Running `<sudo> -- <installed_exe> admin setup` on every `locald selfupgrade` for standard installations means Linux upgrades still prompt for an administrator password (unless the user's `sudo` timestamp is cached or passwordless). Because `locald doctor` enforces exact `SHIM_BYTES` integrity against the embedded shim, any release that rebuilds `locald-shim` requires root to atomically replace the setuid binary. Preflighting `sudo -v` before quiescing running services keeps the prompt out of the downtime window, sandbox-only installs skip `sudo` completely, and decoupling `locald-shim` version compatibility from exact bytes for patch releases remains a straightforward follow-up once the transactional baseline is proven.

Retiring `pkexec` removes graphical desktop authentication prompts during `locald admin setup` on Linux desktop environments, and standardizing on `sudo` leaves alternative elevators (`doas`, `run0`) unsupported for now. Given that the existing polkit policy was already broken (hardcoding `/usr/local/bin/locald-shim`) and `locald` is installed and driven from a terminal, uniform `sudo` is simpler, predictable over SSH and Wayland, and matches macOS.

Adding `x509-parser` to Linux `locald-utils` adds one small pure-Rust crate to Linux builds, more than offset by removing `ca_injector` from `locald-cli` and `locald-shim` and removing `locald-utils`, `libcontainer`, `caps`, `serde`, `serde_json`, `thiserror`, `signal-hook`, and `libc` from stable `locald-shim`.

## Rationale and Alternatives

### Replacing `locald-shim` with a systemd root helper daemon or `cap_net_bind_service`

A skeptical maintainer could reasonably ask why Linux keeps a setuid binary at all when macOS moved to a root `LaunchDaemon` (`com.locald.helper`) over XPC. On Linux, the equivalent would be a root systemd socket-activated helper service (`locald-helper.socket` / `locald-helper.service`) communicating over a Unix domain socket with `SO_PEERCRED`, or alternatively setting `cap_net_bind_service` directly on the `locald` binary.

The systemd helper daemon has genuine appeal: there is no setuid executable inside `~/.local/bin`, privilege authorization can inspect peer credentials and executable paths in one long-lived service, and the architecture mirrors macOS's `com.locald.helper` more closely. However, it carries steep operational costs on Linux that macOS does not face. Linux users run on non-systemd distributions, WSL2 without systemd enabled, and minimal VMs where systemd unit supervision is absent or restricted. Supervising a persistent root daemon also introduces boot-order, socket-activation, upgrade-restart, and crash-recovery failure modes across systemd versions.

`cap_net_bind_service` on `~/.local/bin/locald` avoids a second binary for ports `80`/`443`, but file capabilities cannot write `/etc/hosts` or manage `/usr/local/share/ca-certificates`, and Linux strips file capabilities across ordinary binary replacements anyway, so `sudo locald admin setup` is still required on upgrade.

By contrast, once `libcontainer`, cgroups, and `admin trust` are removed from stable builds, `locald-shim` shrinks to a tiny binary with only five direct crates (`anyhow`, `clap`, `locald-hosts`, `listeners`, `nix`) performing four narrow, short-lived operations (`bind`, `admin sync-hosts`, `admin self-check`, and `debug port`) with `FD_CLOEXEC`, `LD_LIBRARY_PATH` sanitization, and exact-byte integrity checks enforced by `doctor`. It works identically on systemd, OpenRC, runit, and WSL2 with zero persistent root processes. If Linux ever needs richer policy enforcement (such as multi-user or org-managed authority), a socket-activated helper remains an additive future option.

### Keeping `ca_injector` or shelling out to `mkcert`

Keeping `ca_injector` (or adopting `mkcert` as an external dependency) avoids maintaining Linux trust-store paths inside `locald`. That convenience breaks down against `locald`'s actual requirements. `ca_injector 0.1.2` has concrete, unfixed defects under `sudo` and across filesystems (`/usr/share/ca-certificates` precedence, `/tmp` `EXDEV` rename, raw `$HOME` NSS probing, missing `sql:` prefix, and aborting the whole install when `certutil` is absent), and provides neither read-only trust verification for `locald doctor` nor uninstall support for `locald admin teardown`. Shelling out to `mkcert` breaks [RFC 0025](0025-single-binary.md)'s single-binary promise and forces every Linux user to install an external tool before `locald` can serve HTTPS. A small, well-tested `locald_utils::linux_trust` module covering the four major distro families plus read-only bundle fallback is roughly 300 lines of straightforward Rust with full probe, install, and uninstall symmetry.

### Keeping `pkexec` / polkit alongside `sudo`

Maintaining polkit support alongside `sudo` would let desktop Linux users authenticate through a GNOME or KDE dialog instead of typing a password in the terminal. In practice, `pkexec` conflicts directly with our lifecycle invariants: `pkexec` strips `HOME` and `XDG_DATA_HOME` by default, does not support `sudo -v`-style credential caching before stopping running services in `locald selfupgrade`, and requires writing root-owned XML policy files whose `org.freedesktop.policykit.exec.path` must match the exact user-specific install path (such as `/home/maya/.local/bin/locald`), which cannot be expressed cleanly in a static system-wide policy file without opening a wildcard escalation hole. Standardizing on `sudo` matches macOS, works across every terminal, SSH session, and CI runner, and removes an entire class of stale `/usr/share/polkit-1` state.

## Prior Art and Relationship to Existing RFCs

This RFC is the Linux counterpart to [RFC 0157](0157-macos-distribution-signing-and-selfupgrade.md). It preserves [RFC 0025](0025-single-binary.md) and [RFC 0078](0078-embedded-shim.md) by continuing to embed `locald-shim` inside the single `locald` release binary (and removes the redundant loose `locald-shim` from Linux release tarballs). It completes the Linux side of [RFC 0039](0039-installation-and-updates.md) (`selfupgrade`), enforces the leaf-node safety boundaries of [RFC 0096](0096-shim-execution-safety.md), aligns Linux `doctor` with [RFC 0109](0109-locald-doctor.md), seals the remaining bypasses around [RFC 0110](0110-privileged-capability-acquisition.md) (`Privileged::acquire`), and unlocks standard-mode Linux support for [RFC 0155](0155-published-services-and-renewable-endpoint-leases.md).

Polkit retirement cleans up artifacts originally introduced for the withdrawn container host-shim designs ([RFC 0130](0130-host-shim-daemon.md) and [RFC 0154](0154-host-spawn-crate-guest-to-host-execution.md)). Tightening the Root CA certificate profile with X.509 Name Constraints (`.localhost`) is tracked separately in [`ideas/ca-name-constraints.md`](ideas/ca-name-constraints.md) because it spans macOS, Linux, and custom non-`.localhost` domain policy equally.

## Unresolved Questions

Four concrete design questions should be settled during `1→2` Design Steering before promoting this RFC to `stage: accepted`.

### Custom `XDG_DATA_HOME` under `sudo`

On Linux, `locald_core::storage::standard_data_dir()` delegates to `directories::ProjectDirs::from("com", "locald", "locald")`, which honors `XDG_DATA_HOME` when set and otherwise falls back to `$HOME/.local/share/locald`. However, most Linux distributions configure `sudo` with `env_reset`, stripping `XDG_DATA_HOME` before `sudo locald admin setup` or `sudo locald admin teardown` runs. If a user sets a custom `XDG_DATA_HOME` (such as `~/.xdg/data`) in their shell, `admin setup` running under `sudo` would write `publisher-installation-v1.json` and lock `catalog.writer.lock` under `~/.local/share/locald`, while the unprivileged daemon and `probe_installation()` would look under `~/.xdg/data/locald` and disagree.

There are three viable ways to make setup, daemon, teardown, and `probe_installation()` agree unconditionally:

1. **Pin standard-mode Linux `standard_data_dir()` to `passwd.pw_dir/.local/share/locald`** (ignoring ambient `XDG_DATA_HOME` outside explicit sandbox mode, just as macOS ignores `XDG_DATA_HOME` in standard mode). This eliminates every `sudo` environment mismatch, but carries a migration hazard: any existing Linux user who already ran `locald` with a custom `XDG_DATA_HOME` would have their existing catalog and state silently orphaned unless migrated or warned.
2. **Reject non-default `XDG_DATA_HOME` in standard mode** with a clear error pointing users to explicit sandbox mode (`--sandbox`) or unsetting `XDG_DATA_HOME` (failing loudly instead of silently orphaning existing catalogs).
3. **Accept an explicit validated path** (for example, `sudo -E` or a CLI flag checked to lie strictly inside `owner.home` with no symlinks) and record it consistently.

We need to decide which of these three gives the best balance of Linux XDG conventions, migration safety, and fail-closed `InstallationRecord` determinism.

### Location of `locald-shim`: sibling `~/.local/bin` vs. root-owned `/usr/local/libexec/locald`

Today `locald_utils::shim::find()` requires `locald-shim` to live right next to `locald` (`~/.local/bin/locald-shim`). With descriptor-anchored `O_NOFOLLOW` atomic installation, setup-time symlink TOCTOU and `ETXTBSY` are eliminated, and `locald-shim` remains a strict leaf node ([RFC 0096](0096-shim-execution-safety.md)). Still, keeping a `root:root` `0o4755` executable inside a user-writable directory (`~/.local/bin`) means an unprivileged process owned by the same user can unlink or rename the sibling file (though it cannot modify the root-owned inode contents or create a new setuid binary), and `install.sh` can be run into arbitrary `$LOCALD_INSTALL_DIR` paths that may sit on a `nosuid` home mount (such as encrypted or NFS `$HOME`).

Moving the installed setuid shim to a root-owned directory such as `/usr/local/libexec/locald/locald-shim` avoids `nosuid` home partitions and matches macOS's `/Library/PrivilegedHelperTools/com.locald.helper`. However, it interacts sharply with `locald doctor`'s exact-byte `shim.integrity` check: a single system-wide `/usr/local/libexec/locald/locald-shim` cannot simultaneously byte-match an installed `~/.local/bin/locald` and a contributor's `target/debug/locald` checkout without an explicit override or per-install path, and it fails on immutable distros where `/usr/local` is restricted. We should decide whether to keep the sibling path as the default or move to `/usr/local/libexec/locald/locald-shim`.

### Standard-mode `RFC 0155` on kernels older than Linux 6.5 or hosts without `logind`

`locald-server`'s Linux publisher transport requires `SO_PEERPIDFD` (introduced in Linux 6.5) for process-birth identity verification and `SystemWakeMonitor` over `logind` (`libsystemd.so.0`) for host-suspend safety. On modern Ubuntu 24.04+, Fedora, and Arch desktops, both are present out of the box. On older LTS kernels (such as Ubuntu 22.04's GA 5.15 kernel, Debian 12's 6.1 kernel) or non-systemd distros without `logind`, `activate_publisher_transport()` already fails closed for the publisher socket while allowing the rest of the daemon to serve normal host services (`exec`, `worker`, `postgres`, `site`).

We need to confirm how `locald doctor` should surface that condition on Linux: should an unavailable `SO_PEERPIDFD` or missing `logind` report a dedicated `linux.publisher.runtime` check at `Severity::Info` or `Severity::Warning` (keeping core host services and `selfupgrade` readiness green), while `locald-publisher-client` continues to fail closed whenever a consumer actually requests a `published` service?

### System CA anchor removal during `admin teardown`

While grounding against `crates/locald-cli/src/macos/`, we verified that macOS `admin teardown` currently removes `com.locald.agent.plist`, `locald-agent.app`, `com.locald.helper`, `helper-authority.json`, stale sockets, and `publisher-installation-v1.json`, while leaving both `~/Library/Application Support/locald/certs/` and the System Keychain trust entry in place.

On Linux, removing the system trust-store anchor (`/usr/local/share/ca-certificates/locald-rootCA.crt` + `update-ca-certificates`, etc.) is clean, deterministic, and completely non-interactive, whereas leaving a system trust-store anchor behind after `admin teardown` would either linger in the OS trust store or block `probe_installation()` positive absence if the anchor path is treated as installation evidence. The proposal above therefore removes the system trust-store anchor and best-effort NSS entries during Linux `admin teardown` while preserving `~/.locald/certs/` (with an optional future `--purge-ca` flag if users want to delete the keypair too). Before `stage: accepted`, we should confirm whether Linux should uninstall system trust in `admin teardown` as proposed (and optionally align macOS teardown in a follow-up) or leave system trust untouched and exclude anchor files from `collect_evidence()`.

## Appendix: Implementation and Verification Plan

This appendix collects the concrete build steps, call-site inventory, and CI verification sequence that back the architectural contracts in `Reference-Level Explanation`.

### Build and release pipeline details

- **`crates/locald-cli/build.rs`:** When `CARGO_FEATURE_EXPERIMENTAL_CONTAINERS` or `CARGO_FEATURE_EXPERIMENTAL_CNB` is set, pass `--features experimental-containers` to the nested `locald-shim` build and select `shim-target-containers` (versus `shim-target-stable` for default builds). Remove `../locald-utils/src` and `../locald-utils/Cargo.toml` from `locald-shim`'s `fallback_rerun_paths` once `locald-utils` is dropped from `crates/locald-shim/Cargo.toml`.
- **`.github/workflows/ci.yml`:** Build `LOCALD_PREBUILT_SHIM_PATH` with matching feature sets per lane (`cargo build --locked --release -p locald-shim` for stable lanes; `cargo build --locked --release -p locald-shim --features experimental-containers` for nightly/all-features lanes).
- **`.github/workflows/release.yml` (`build-linux`):**
  1. Run `cargo build --locked --release -p locald-shim --bin locald-shim --target ${{ matrix.target }}` (stable default features, no `libcontainer`).
  2. Export `LOCALD_PREBUILT_SHIM_PATH=$PWD/target/${{ matrix.target }}/release/locald-shim`.
  3. Run `cargo build --locked --release -p locald-cli --bin locald --features channel-stable --target ${{ matrix.target }}`.
  4. Package only `locald` into `locald-linux-<arch>.tar.gz` and update the stale loose-shim comment in `install.sh`.

### `RFC 0110` `Privileged::acquire` migration inventory

1. `crates/locald-server/src/host_capabilities.rs` (`PlatformHostSetWriter::replace_complete`): replace `locald_utils::shim::find_privileged()` with `locald_utils::shim::tokio_command_privileged()`, matching `shim_client.rs::bind_privileged_port()`.
2. `crates/locald-server/src/service/exec.rs` (`cleanup_containment`): replace `locald_utils::shim::find_privileged()` with `Privileged::acquire(AcquireConfig::daemon_default())` (gated on `experimental-containers` where cgroup cleanup applies).
3. `crates/cnb-client/src/runtime.rs` (`find_shim`): route through `Privileged::acquire(AcquireConfig::daemon_default())`.
4. `crates/locald-cli/src/trust.rs` (`run`): remove `find_privileged()` and `locald-shim admin trust` delegation; delegate Linux `locald trust` directly to `sudo -- <exe> admin setup` (or `run_linux_setup()` when already root), matching macOS.
5. `crates/locald-cli/src/debug.rs` (`check_port`): replace `locald_utils::shim::get_configured_shim()` with `Privileged::acquire(AcquireConfig::daemon_default())`, falling back gracefully to unprivileged `listeners::get_all()` with a clear note if the shim is unavailable.
6. `crates/locald-cli/src/utils.rs` (`check_installation`): replace direct `find_privileged()` with the canonical Linux preflight report (skipping only `admin self-check` when `daemon_running` is true).
7. `crates/locald-cli/src/doctor.rs` (`probe_optional_integrations`): reuse shim readiness from the already-collected `DoctorReport` instead of re-probing `shim::find()` / `is_privileged()`.

### Privileged `channel-stable` Linux CI E2E sequence (`ubuntu-latest`)

1. Build `channel-stable` `locald` and assert the embedded `locald-shim` was compiled without `libcontainer` (no `bundle` or `admin cgroup` subcommands).
2. Run `sudo <locald> admin setup` and assert:
   - `locald doctor --json` exits 0 with `mode == "enabled"` and zero critical failures.
   - `~/.locald/certs/rootCA-key.pem` is owned by the runner user (not `root`) with mode `0600`.
   - `/usr/local/share/ca-certificates/locald-rootCA.crt` exists and matches `rootCA.pem`, and `/etc/ssl/certs/ca-certificates.crt` contains the exact DER bytes.
   - `<standard_data_dir>/publisher-installation-v1.json` exists with mode `0600` and user ownership.
   - Neither `/etc/systemd/system/locald.slice` nor any polkit file was created.
3. Start the standard-mode daemon, confirm HTTPS on port `443` against the system trust store, and exercise `locald-publisher-client::probe_installation()` plus an end-to-end `RFC 0155` published-service lease acquisition and HTTPS route.
4. Exercise transactional `LinuxUpgradePlatform` against a local release fixture: happy-path upgrade verifying `GetDaemonIdentity` version transition and `doctor --json`, plus an injected activation/readiness failure verifying automatic rollback back to the working version.
5. Run `sudo <locald> admin teardown`, remove the temporary `locald` from `PATH`, and assert:
   - `<exe_dir>/locald-shim`, system CA anchor, managed `/etc/hosts` block, and `publisher-installation-v1.json` are all absent.
   - `~/.locald/certs/rootCA.pem` and `rootCA-key.pem` remain intact and user-owned.
   - `locald-publisher-client::probe_installation()` returns `Ok(None)`.
