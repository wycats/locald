---
title: "macOS Distribution, Code Signing, locald-agent.app, and Trait-Based Self-Upgrade"
stage: 2
feature: macOS Distribution, Signing, and Self-Upgrade
---

# RFC 0157: macOS Distribution, Code Signing, `locald-agent.app`, and Trait-Based Self-Upgrade

## Summary

This RFC establishes a dependable distribution, signing, and upgrade model for `locald` on macOS (`aarch64` and `x86_64`). It preserves the single-binary architecture from [RFC 0025](../stage-3/0025-single-binary.md) by embedding pre-signed and Apple-notarized payloads for `locald-agent.app` and `locald-helper` inside release builds of `locald`, while leaving offline local `cargo build` workflows unchanged.

Rather than treating installation, code signing, bundle packaging, and `selfupgrade` as separate chores, the design organizes them around one macOS requirement: identity continuity across upgrades. Packaging the menu bar launcher as a signed user-owned application bundle (`~/Library/Application Support/locald/locald-agent.app`) and signing all three binaries under one Developer ID Application certificate gives Gatekeeper, macOS Transparency, Consent, and Control (TCC), and `com.locald.helper` a durable identity that survives new releases.

On top of that packaging foundation, this RFC extends `install.sh` to support macOS without invoking `sudo`, adds signed and notarized macOS release jobs to `.github/workflows/release.yml`, and refactors `crates/locald-cli/src/selfupgrade.rs` around an `UpgradePlatform` trait so macOS upgrades run transactionally with automatic rollback.

## Motivation

Today, a macOS user cannot install `locald` from a release or upgrade it in place. `.github/workflows/release.yml` builds only Linux targets, `install.sh` exits with an error on Darwin (and assumes GNU `sha256sum`), and `locald selfupgrade` rejects any operating system other than Linux. Distributing `locald` to a colleague currently requires handing over a CI artifact built by hand and walking through manual installation steps.

Solving that gap is not just a matter of adding a `macos-latest` matrix entry to the release workflow. On Linux, replacing `~/.local/bin/locald` is mostly a filesystem operation followed by an optional setuid shim check. On macOS, a background developer tool that binds privileged ports, runs a login LaunchAgent, and reads project workspaces under user-protected folders interacts with three separate operating-system trust boundaries: Gatekeeper when downloaded binaries first run, TCC when the daemon reads projects under `~/Documents`, `~/Desktop`, or `~/Downloads`, and `com.locald.helper` when the daemon requests privileged port bindings through `/Library/Application Support/locald/helper-authority.json`.

All three boundaries depend on cryptographic identity, and today `locald` has none. Local and CI builds produce ad-hoc-signed bare Mach-O binaries with no `TeamIdentifier` and no bound `Info.plist`. For an ad-hoc executable, macOS derives a designated requirement pinned to that exact build's `cdhash` (`cdhash H"..."`). Every rebuild produces a different `cdhash`, which causes macOS to treat every upgrade as an untrusted stranger.

We observed the consequences directly during everyday macOS switches on December 4–5, 2026. Replacing the ad-hoc `locald` and bare `locald-agent` binaries invalidated TCC consent for `~/Documents`, with `sandboxd` failing attribution (`kTCCErrorDomain Code=5`, "Failed to create Attribution Chain from message") and blocking file opens behind a fresh interactive dialog until the switch hit its recovery deadline. At the same time, every new build invalidated the `cdhash`-based designated requirement recorded in `helper-authority.json`, requiring privileged reconfiguration even when the helper protocol had not changed. Meanwhile, unnotarized archives downloaded by colleagues fail Gatekeeper quarantine before `locald` can even start.

Finally, `crates/locald-cli/src/selfupgrade.rs` assumes that upgrading means stopping a daemon, renaming one file, and asking the user to run `locald up`. On macOS, overwriting `~/.local/bin/locald` underneath a running `com.locald.agent` LaunchAgent leaves the installed binary out of sync with the running daemon, the menu bar agent, and the privileged helper. A macOS self-upgrade needs to authenticate upfront before interrupting running apps, quiesce both `com.locald.agent` and the daemon without allowing overlapping instances, run the new binary's `sudo locald admin setup`, verify that the upgraded daemon actually comes back healthy, and roll back automatically if anything fails.

This RFC covers the distribution, signing, notarization, bundle installation, installer, and self-upgrade machinery required to make that lifecycle dependable. A separate companion RFC covers restructuring `crates/locald-agent` into a shared cross-platform tray core, polishing macOS menu bar behavior (`https://locald.localhost`, monochrome template icon, honest `Quit` vs `KeepAlive`, and clean `SIGTERM` handling on `launchctl bootout`), and surfacing just-in-time macOS TCC recovery guidance in the CLI and dashboard. Until that companion work fixes `SIGTERM` handling in `locald-agent`, the upgrade and setup paths specified here defensively verify that the agent process has actually exited after `bootout`.

## Guide-level explanation

### Installing on a new Mac

A developer on Apple Silicon or Intel macOS installs `locald` with the same command used on Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/wycats/locald/main/install.sh | sh
```

The installer detects macOS and the CPU architecture (`aarch64` or `x86_64`), downloads `locald-macos-<arch>.tar.gz` and its `.sha256` file from GitHub Releases, verifies the archive checksum using `shasum -a 256` (or `sha256sum` where present), unpacks `locald`, and verifies the binary's macOS code signature with `codesign --verify --deep --strict`. Only after both checks pass does it place `locald` into `~/.local/bin/locald` (or `$LOCALD_INSTALL_DIR/locald`).

By design, `install.sh` never invokes `sudo`. Piped shell installers should not escalate privileges unexpectedly, and keeping `install.sh` unprivileged draws a clean line between fetching the binary and granting host permissions. Once `locald` is on disk, the installer prints the two remaining steps:

```text
Next steps:

  1. Complete privileged setup (required once):

       sudo /Users/<you>/.local/bin/locald admin setup

  2. Start using locald in any project:

       cd your-project
       locald try 'pnpm dev --port "$PORT"'
```

Running `sudo ~/.local/bin/locald admin setup` installs the trusted Root CA, writes the privileged helper (`com.locald.helper`) and its authority record, extracts the signed `locald-agent.app` bundle into `~/Library/Application Support/locald/locald-agent.app`, installs `~/Library/LaunchAgents/com.locald.agent.plist`, and starts the background agent and daemon. Because `locald-agent.app` is a signed, notarized `LSUIElement` bundle living inside `Application Support`, it appears cleanly in the menu bar without adding a Dock icon or cluttering `/Applications`.

If a user re-runs `install.sh` while a `locald` daemon is already running, the script refuses to overwrite the live executable in place. Overwriting the binary underneath a running daemon and LaunchAgent would leave the CLI, daemon, agent, and helper mismatched. Instead, `install.sh` directs the user to run `locald selfupgrade`, documenting `LOCALD_FORCE=1` only as an escape hatch for recovering a broken installation or migrating from a pre-RFC-0157 build whose `selfupgrade` did not yet support macOS.

### Protected folders and TCC continuity

When a project lives inside `~/Documents`, `~/Desktop`, or `~/Downloads`, macOS asks the user to confirm folder access the first time `locald` reads that directory. Because `launchd` starts `locald-agent.app` with `CFBundleName` set to `locald` and explicit `NS*FolderUsageDescription` strings in its `Info.plist`, the system dialog identifies `locald` by name and explains why access is requested. Because the bundle is signed with a Developer ID Application certificate rather than an ad-hoc signature, macOS binds that grant to `com.locald.agent` and its Team ID rather than a single build's hash, so future signed upgrades do not trigger repeat prompts.

### Upgrading with `locald selfupgrade`

Checking for or installing a newer release uses the same CLI across platforms:

```sh
locald selfupgrade --check
locald selfupgrade
locald selfupgrade --version 0.1.0-rc.2
```

On macOS, `locald selfupgrade` is structured so that running projects are interrupted for the shortest possible window and never left stranded on a broken binary. First, it downloads the release tarball and checksum, verifies SHA256, extracts the candidate binary to a temporary directory, checks `codesign --verify --deep --strict`, and runs `<candidate> --version` as a smoke test. None of those steps touch the running installation.

Next, it runs `sudo -v` so the user enters their password while every existing app is still serving traffic. Only once credentials are cached does the interruption begin: `selfupgrade` unloads `com.locald.agent`, stops the daemon cleanly and waits for its locks to clear, keeps a `.old` backup of the previous binary while atomically swapping in the new one, and runs `sudo ~/.local/bin/locald admin setup` from the new binary. It then waits within a bounded window for the new daemon to report the upgraded executable via `GetDaemonIdentity` and for `locald doctor --json` to pass all critical checks. Always On projects and unpaused Draft setups recover automatically under the new daemon.

If `admin setup` fails or the new daemon does not become healthy before the deadline, `selfupgrade` does not leave the user half-upgraded. It stops the failed candidate, atomically restores the `.old` backup over `~/.local/bin/locald`, runs `sudo ~/.local/bin/locald admin setup` from the restored binary to re-align the helper and `locald-agent.app`, confirms the previous version recovers, and reports the original failure.

### Removing `locald`

A colleague who wants to uninstall `locald` completely runs:

```sh
sudo ~/.local/bin/locald admin teardown
rm -f ~/.local/bin/locald
```

`admin teardown` quiesces the runtime, unloads and deletes `com.locald.agent.plist`, removes `~/Library/Application Support/locald/locald-agent.app` (as well as any leftover legacy bare `locald-agent` binary from older installs), removes the privileged helper, LaunchDaemon, and `helper-authority.json`, and cleans up the publisher installation record.

## Reference-level explanation

### Code-signing identity and helper authority

Every official macOS release signs all three binaries under the same Developer ID Application certificate with Hardened Runtime and a secure timestamp (`--options runtime --timestamp`):

| Component | Signing Identifier | Signing Flags |
| --- | --- | --- |
| `locald` CLI and daemon | `com.locald.locald` | `--options runtime --timestamp -i com.locald.locald` |
| `locald-agent.app` bundle | `com.locald.agent` | `--deep --options runtime --timestamp` (identifier from `Info.plist`) |
| `locald-helper` daemon | `com.locald.helper` | `--options runtime --timestamp -i com.locald.helper` |

Using distinct identifiers matching the existing `com.locald.*` labels lets macOS evaluate each component's role cleanly while sharing one Team ID. For a Developer ID-signed `locald`, `codesign` derives a designated requirement of the form:

```text
identifier "com.locald.locald" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.13] /* exists */ and certificate leaf[subject.OU] = "<TEAM_ID>"
```

`crates/locald-cli/src/macos_helper.rs` already computes this requirement dynamically via `code_signing::designated_requirement_for_path(&executable_path)` and stores it in `/Library/Application Support/locald/helper-authority.json`. `locald-helper` evaluates incoming XPC audit tokens against that stored requirement and checks `protocol_version`. As a result, moving from ad-hoc builds to Developer ID builds gives `helper-authority.json` a stable, cross-version designated requirement with no changes to `locald-helper` or `locald-helper-protocol`.

However, `crates/locald-cli/src/macos_setup.rs` currently enforces two stricter invariants in `locald doctor`: `macos.helper.binary` requires `/Library/PrivilegedHelperTools/com.locald.helper` to match `HELPER_BYTES` byte-for-byte (which changes whenever a new secure timestamp is stamped during signing), and `macos.helper.authority` checks that `authority.executable_version` equals `env!("LOCALD_BUILD_VERSION")`. This RFC intentionally preserves those fail-closed `doctor` invariants rather than loosening helper verification during the same change that introduces signing. Because of that, macOS `selfupgrade` runs `sudo <new> admin setup` on every release, keeping `locald`, `locald-agent.app`, `com.locald.helper`, and `helper-authority.json` in exact lockstep. Decoupling `doctor` from exact helper bytes so routine patch upgrades can skip `sudo` is left as a clean follow-up.

### Single-binary two-pass packaging (`crates/locald-cli/build.rs`)

[RFC 0025](../stage-3/0025-single-binary.md) and [RFC 0078](../stage-3/0078-embedded-shim.md) make `locald` a single self-contained executable by embedding its companion binaries at compile time. On macOS, `crates/locald-cli/build.rs` currently compiles `locald-agent` and `locald-helper`, runs ad-hoc `codesign -s - -f` on `locald-helper`, and exports `LOCALD_EMBEDDED_AGENT_PATH` and `LOCALD_EMBEDDED_HELPER_PATH` for `include_bytes!`.

Apple's notarization service creates a structural constraint on that flow: `xcrun notarytool` inspects archives, disk images, packages, and bundles, not opaque Mach-O bytes stored inside a Rust binary's `.rodata` section. If `locald` embedded unsigned or unnotarized copies of `locald-agent.app` and `locald-helper`, extracting them later during `locald admin setup` would place unnotarized executables onto the user's machine.

To preserve single-binary distribution while ensuring every extracted executable is signed and notarized, `crates/locald-cli/build.rs` introduces two optional environment variables for macOS release builds alongside the unsigned PR CI speedup overrides (`LOCALD_PREBUILT_AGENT_PATH` and `LOCALD_PREBUILT_HELPER_PATH`) introduced in #163:

- `LOCALD_PREBUILT_AGENT_BUNDLE`: path to a prebuilt, signed, and stapled `locald-agent.app.tar` archive embedded untouched.
- `LOCALD_PREBUILT_SIGNED_HELPER_PATH`: path to a prebuilt, signed, and notarized `locald-helper` Mach-O binary embedded untouched.

In release CI, the macOS workflow performs a two-pass build for each architecture. In the first pass, it compiles `locald-agent` and `locald-helper`, assembles `locald-agent.app`, signs both with the Developer ID Application certificate (`--options runtime --timestamp`), submits both to `xcrun notarytool submit --wait`, staples the notarization ticket onto `locald-agent.app` via `xcrun stapler staple`, and packs `locald-agent.app` into a deterministic uncompressed `.tar` archive. In the second pass, it exports `LOCALD_PREBUILT_AGENT_BUNDLE` and `LOCALD_PREBUILT_SIGNED_HELPER_PATH` and runs `cargo build --locked --release -p locald-cli --bin locald --features channel-stable --target <target>`. `build.rs` validates that both paths exist, emits `cargo:rerun-if-env-changed` and `cargo:rerun-if-changed` directives, and forwards them to `LOCALD_EMBEDDED_AGENT_BUNDLE_PATH` and `LOCALD_EMBEDDED_HELPER_PATH` without recompiling or re-signing them. CI then signs the final `locald` executable with `-i com.locald.locald`, packages `locald-macos-<arch>.tar.gz`, notarizes the archive, and computes its `.sha256` checksum.

When `LOCALD_PREBUILT_AGENT_BUNDLE` and `LOCALD_PREBUILT_SIGNED_HELPER_PATH` are unset — the normal case for local `cargo build` and PR CI (which may still supply `LOCALD_PREBUILT_AGENT_PATH` and `LOCALD_PREBUILT_HELPER_PATH` to skip redundant nested compiles) — `build.rs` falls back automatically: it compiles `locald-agent` and `locald-helper` if needed, assembles `locald-agent.app` in `OUT_DIR`, ad-hoc signs both `locald-agent.app` and `locald-helper`, and writes the deterministic `locald-agent.app.tar`. Contributors never need an Apple Developer certificate to build, test, or run `locald` locally.

The embedded `locald-agent.app.tar` archive is written deterministically with sorted paths relative to the bundle root (such as `Contents/Info.plist` and `Contents/MacOS/locald-agent`), normalized mtime (`0`) and ownership (`0:0`), and exact permission bits preserved (`0755` for directories and `Contents/MacOS/locald-agent`, `0644` for regular metadata and signature files). Keeping the archive uncompressed avoids double-compression inside the outer `.tar.gz` release artifact and allows `macos_setup.rs` to inspect archive entries directly without a decompression pass during `locald doctor`.

### The `locald-agent.app` bundle, atomic installation, `doctor`, and `teardown`

During `sudo locald admin setup`, `crates/locald-cli/src/macos_setup.rs` installs the embedded bundle at `~/Library/Application Support/locald/locald-agent.app`, owned by the setup console user (`owner.uid:owner.gid`). Keeping the bundle under `Application Support` rather than `/Applications` reflects its role as a background LaunchAgent accessory, avoids adding an inert icon to Applications and Spotlight, and keeps the bundle user-owned so future unprivileged upgrades remain possible.

The installed bundle has the standard macOS application layout:

```text
~/Library/Application Support/locald/locald-agent.app/
  Contents/
    Info.plist
    MacOS/
      locald-agent
    Resources/
    _CodeSignature/
      CodeResources
```

In notarized release builds, `Contents/` also includes the notarization ticket attached by `xcrun stapler staple locald-agent.app`. The generated `Contents/Info.plist` provides the bundle identity, version metadata, accessory flag, and protected-folder usage descriptions:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.locald.agent</string>
    <key>CFBundleExecutable</key>
    <string>locald-agent</string>
    <key>CFBundleName</key>
    <string>locald</string>
    <key>CFBundleDisplayName</key>
    <string>locald</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>0.1.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSDocumentsFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored in your Documents folder.</string>
    <key>NSDesktopFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored on your Desktop.</string>
    <key>NSDownloadsFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored in your Downloads folder.</string>
</dict>
</plist>
```

`CFBundleShortVersionString` tracks the workspace version (`CARGO_PKG_VERSION`) and `CFBundleVersion` tracks `LOCALD_BUILD_VERSION`. `~/Library/LaunchAgents/com.locald.agent.plist` updates `ProgramArguments` to target `~/Library/Application Support/locald/locald-agent.app/Contents/MacOS/locald-agent` while preserving `LOCALD_DAEMON_PATH`, `RunAtLoad`, `KeepAlive`, and `LimitLoadToSessionType = Aqua`.

Because POSIX `rename` cannot replace an existing non-empty directory, `macos_setup.rs` installs the bundle in three guarded steps inside the anchored `~/Library/Application Support/locald` directory. First, it unpacks `AGENT_BUNDLE_TAR_BYTES` into a fresh sibling staging directory (`locald-agent.app.next-<pid>-<seq>`), rejecting any archive entry with `..`, absolute paths, symlinks, hardlinks, or device/FIFO nodes, and setting exact owner UID/GID and file modes on every created directory and file. Second, it swaps the staging directory into place: if `locald-agent.app` does not yet exist, it uses `rename`; if `locald-agent.app` already exists, it calls macOS `libc::renamex_np(..., RENAME_SWAP)` to swap the two directories atomically and then removes the displaced previous bundle directory. Third, it removes any legacy bare `~/Library/Application Support/locald/locald-agent` file left behind by pre-RFC-0157 installations. Performing the bundle swap alongside runtime quiescence guarantees that `launchctl bootstrap` starts the newly signed bundle with no in-flight signature mismatch.

`locald doctor` keeps its existing 11 critical check IDs intact so scripts and rehearsals do not break. `macos.agent.binary` now verifies the entire installed `locald-agent.app` directory tree against the embedded tar entries — checking that the exact set of expected files and directories exists with matching types, owner UID/GID, modes, and bytes, and failing closed if unexpected extra files or symlinks appear inside the bundle. `macos.agent.launch_agent` verifies that the LaunchAgent plist points at `.../locald-agent.app/Contents/MacOS/locald-agent` and the current `locald` executable. In `MacOsTeardownTransaction`, `remove_agent_binary` removes both the `locald-agent.app` directory tree (bounded strictly within the anchored user support directory) and any legacy bare `locald-agent` file.

Downgrading or rolling back to a pre-RFC-0157 `locald` binary remains safe: running the older binary's `sudo <backup> admin setup` writes the bare `locald-agent` binary and updates `com.locald.agent.plist` back to it without interference from `locald-agent.app`.

### Trait-based `selfupgrade` (`crates/locald-cli/src/selfupgrade.rs`)

Currently, `selfupgrade.rs` hardcodes `locald-linux-{arch}`, rejects macOS in `detect_arch`, deletes its `.old` backup immediately after `rename`, and mixes download logic with Linux-only process management. We extract platform-specific behavior behind an `UpgradePlatform` trait while keeping version resolution, GitHub Releases queries, download, SHA256 verification, safe tarball extraction, and backup-retaining binary replacement in shared orchestrator code:

```rust
trait UpgradePlatform {
    fn artifact_name(&self, arch: &str) -> Result<String>;
    fn verify_extracted_binary(&self, new_exe: &Path) -> Result<()>;
    fn preflight(&self, current_exe: &Path) -> Result<UpgradePreflight>;
    fn quiesce_runtime(&self, preflight: &UpgradePreflight) -> Result<()>;
    fn activate_installed(
        &self,
        installed_exe: &Path,
        backup_exe: &Path,
        preflight: &UpgradePreflight,
    ) -> Result<()>;
    fn verify_ready(&self, installed_exe: &Path, preflight: &UpgradePreflight) -> Result<()>;
    fn rollback(
        &self,
        installed_exe: &Path,
        backup_exe: &Path,
        preflight: &UpgradePreflight,
    ) -> Result<()>;
    fn post_upgrade_note(&self);
}
```

The shared orchestrator executes these phases in strict order: resolve the target tag, download the archive and `.sha256` into a temporary directory, verify the digest, unpack the tarball while rejecting parent-directory traversal, call `verify_extracted_binary`, call `preflight`, call `quiesce_runtime`, replace `current_exe` atomically while preserving `backup_exe`, call `activate_installed`, and call `verify_ready`. Only after `verify_ready` succeeds does the orchestrator remove `backup_exe`. If either `activate_installed` or `verify_ready` returns an error, the orchestrator calls `rollback` and propagates the original failure (augmented with rollback diagnostics if rollback itself fails).

`LinuxUpgradePlatform` preserves the current Linux behavior: it selects `locald-linux-{x86_64,aarch64}`, stops the running daemon during `quiesce_runtime`, leaves `activate_installed` and `verify_ready` as lightweight no-ops, restores `backup_exe` on rollback, and prints the existing shim reminder and `locald up` hint.

`MacosUpgradePlatform` encodes the operational safeguards learned from our live macOS switches:

In `artifact_name`, it returns `locald-macos-{x86_64,aarch64}`. In `verify_extracted_binary`, it runs `/usr/bin/codesign --verify --deep --strict <new_exe>` and executes `<new_exe> --version` before any live state is touched. In `preflight`, it resolves the current user and inspects whether `locald` is already set up and running; it copies an immutable rollback controller binary into the temporary upgrade directory and runs `/usr/bin/sudo -v` so any password prompt finishes before existing services stop.

In `quiesce_runtime`, it unloads `gui/<uid>/com.locald.agent` via `/bin/launchctl bootout`. Because we observed on December 5, 2026 that the current `NSApplication`-based `locald-agent` can ignore `SIGTERM` during `bootout`, `quiesce_runtime` waits briefly for the agent process to exit and terminates only a lingering `locald-agent` instance belonging to this user's installation path if needed (never touching daemon or project processes). It then stops the daemon through `locald_utils::daemon::stop` and verified IPC shutdown, and confirms that both `catalog.writer.lock` and `daemon/owner.lock` are released before returning so two daemons can never overlap.

In `activate_installed`, after the orchestrator swaps the new binary into `current_exe` (keeping `backup_exe` intact), `MacosUpgradePlatform` executes `sudo -- <installed_exe> admin setup` under a bounded deadline (120 seconds, accommodating macOS trust verification). In `verify_ready`, it polls for up to 60 seconds until `GetDaemonIdentity` reports `executable == installed_exe` and `<installed_exe> doctor --json` reports `mode == "enabled"` with zero critical failures.

If either `activate_installed` or `verify_ready` fails, `rollback` stops any candidate agent and daemon launched by the new binary (using the pre-validated lifecycle control path), restores `backup_exe` over `installed_exe` atomically, runs `sudo -- <installed_exe> admin setup` so the LaunchAgent, `locald-agent.app`, `com.locald.helper`, and `helper-authority.json` return to the previous version, and verifies that the restored daemon recovers cleanly.

Because the orchestrator depends only on `UpgradePlatform` and injectable download/filesystem hooks, unit tests using a fake `UpgradePlatform` can exercise every failure edge deterministically on Linux and macOS CI: happy path, checksum mismatch, failed codesign or `--version` smoke check (asserting `preflight` and `quiesce_runtime` never ran), failed `sudo` preflight (asserting `quiesce_runtime` never ran), `admin setup` failure triggering rollback, readiness timeout triggering rollback, and rollback failure reporting both errors.

### Public installer, release pipeline, and versioning

`install.sh` extends `detect_os` so `Darwin` proceeds alongside `Linux`, mapping `arm64`/`aarch64` to `aarch64` and `x86_64`/`amd64` to `x86_64` to match the release artifact names `locald-macos-aarch64.tar.gz` and `locald-macos-x86_64.tar.gz`. Because stock macOS ships `shasum` rather than GNU `sha256sum`, the script introduces a small portable checksum helper that uses `sha256sum -c` when available and falls back to `shasum -a 256 -c`. On macOS, it runs `codesign --verify --deep --strict` on the unpacked `locald` binary before moving it into `$INSTALL_DIR/locald`. Before writing `$INSTALL_DIR/locald`, if that executable already exists and a daemon is actively running (checked via `"$INSTALL_DIR/locald" ping` or an active owner lock), the script aborts unless `LOCALD_FORCE=1` is set and instructs the user to run `locald selfupgrade`. After a clean install, the printed next steps point to `sudo $INSTALL_DIR/locald admin setup` followed by `locald try 'pnpm dev --port "$PORT"'`.

`.github/workflows/release.yml` adds a `build-macos` job running on `macos-latest` with a two-entry matrix: `aarch64-apple-darwin` (native) and `x86_64-apple-darwin` (cross-compiled using the macOS SDK on Apple Silicon, verified with `lipo -archs` to confirm the exact single target architecture). Both jobs build the dashboard frontend assets before compiling `locald-cli` (matching `.github/workflows/ci.yml`'s `macos-build` job so the embedded dashboard is always present) and assert that the pushed git tag (`vX.Y.Z` or `vX.Y.Z-rc.N`) matches `crates/locald-cli/Cargo.toml`'s package version so `locald --version` and `selfupgrade`'s SemVer comparisons can never drift.

Release signing uses five GitHub Actions repository secrets: `APPLE_DEVELOPER_ID_CERT_P12`, `APPLE_DEVELOPER_ID_CERT_PASSWORD`, `APPLE_NOTARY_KEY_P8`, `APPLE_NOTARY_KEY_ID`, and `APPLE_NOTARY_ISSUER_ID`. Each macOS release job imports the `.p12` certificate into a temporary ephemeral Keychain, performs the two-pass signing and notarization flow described above, and deletes the temporary Keychain and `.p8` key file in an `if: always()` cleanup step. Official tag builds fail closed if signing secrets are missing so an unsigned archive can never be published under a release tag by accident.

Versioning follows standard SemVer without introducing custom channel flags. Standard tags (`v0.1.0`, `v0.1.1`, `v0.2.0`) publish as normal GitHub Releases and advance `/releases/latest`, which `install.sh` and `locald selfupgrade` fetch by default. Hyphenated tags (`v0.1.0-rc.1`, `v0.1.0-rc.2`) automatically set `prerelease: true` in `softprops/action-gh-release` (`contains(github.ref_name, '-')`), keeping `/releases/latest` untouched while allowing end-to-end signed rehearsals via `LOCALD_VERSION=0.1.0-rc.1` and `locald selfupgrade --version 0.1.0-rc.2`.

## Drawbacks

Two-pass notarization adds latency to tagged macOS releases: waiting on Apple's notarization service twice per architecture typically adds several minutes to a release workflow run. Because notarization runs only on `release.yml` tag pushes, day-to-day PR CI speed is unaffected.

Signing releases with an Individual Apple Developer Program certificate introduces an ongoing personal maintenance commitment (\$99/year renewal and periodic certificate rotation before expiry) until `locald` moves under an organizational Apple Developer team.

Keeping `doctor`'s exact `HELPER_BYTES` and `executable_version` checks means `locald selfupgrade` on macOS still prompts for `sudo` on every release. While preflighting `sudo` prevents pausing halfway through downtime, it is still more friction than an unprivileged upgrade; we accept that cost in RFC 0157 to avoid modifying helper verification invariants in the same release that introduces code signing.

Embedding `locald-agent.app.tar` adds bundle metadata, code signature resources, and the stapled notarization ticket to the `locald` executable. In practice that overhead is small relative to the Rust binary and embedded dashboard, and `locald` remains a single file to distribute and verify.

Cross-compiling `x86_64-apple-darwin` on Apple Silicon `macos-latest` runners avoids GitHub's deprecated Intel runners, but depends on every native crate and build script honoring `--target x86_64-apple-darwin`. If any dependency breaks cross-compilation, the `x86_64` job will need an Intel runner or a targeted build fix.

## Rationale and alternatives

### Multi-file macOS release tarball

We considered shipping `locald`, `locald-agent.app`, and `locald-helper` as sibling files inside `locald-macos-<arch>.tar.gz`. That would allow single-pass signing and notarization in CI without embedding a tar archive inside `locald`. However, it breaks [RFC 0025](../stage-3/0025-single-binary.md) and forces `install.sh`, `selfupgrade`, `locald admin setup`, and `locald doctor` to coordinate three loosely coupled files on disk, reintroducing version-drift failures whenever a user copies or moves `locald`. The two-pass `LOCALD_PREBUILT_AGENT_BUNDLE` / `LOCALD_PREBUILT_SIGNED_HELPER_PATH` hook in `build.rs` keeps single-binary integrity intact at modest CI complexity.

### Native `.pkg` installer

A signed, notarized `.pkg` installer is familiar on macOS and can run privileged setup in one GUI flow. Maintaining a `.pkg` alongside release tarballs for `selfupgrade`, however, splits installation and upgrade into two packaging formats and diverges from Linux's `install.sh` workflow. For developer colleagues installing from a terminal and immediately running `locald try`, a signed single-binary tarball behind `install.sh` plus explicit `sudo locald admin setup` is simpler, transparent about privilege escalation, and easier to audit and rehearse.

### Universal fat Mach-O binary

Combining `arm64` and `x86_64` with `lipo` would reduce macOS to a single download asset, at the cost of roughly doubling binary size for every user and adding a merge/re-sign stage across both architectures. Separate `aarch64` and `x86_64` tarballs mirror Linux's artifact naming and keep downloads half the size.

### Installing `locald.app` in `/Applications` or `~/Applications`

Placing the bundle in `/Applications/locald.app` or `~/Applications/locald.app` would make it visible in Finder and Spotlight. Because `locald` is CLI- and menu-bar-driven and the agent has no standalone desktop window (`LSUIElement = true`), putting an app in `/Applications` creates misleading affordances ("what happens if I double-click it?"). Installing at `~/Library/Application Support/locald/locald-agent.app` with `CFBundleName = locald` gives TCC and System Settings the proper `locald` identity while keeping `/Applications` clean and keeping the bundle user-owned.

### Relaxing `doctor` immediately for unprivileged `selfupgrade`

With Developer ID signing, `com.locald.helper` already authenticates callers by Team ID and `com.locald.locald` rather than `cdhash`, so it would be technically possible to relax `macos_setup.rs`'s `HELPER_BYTES` and `executable_version` checks right now and skip `sudo` during routine `selfupgrade`. We deferred that relaxation deliberately: changing the helper security check at the same time as introducing code signing, `.app` packaging, and macOS `selfupgrade` widens the blast radius of the first signed release. Proving the full transactional `admin setup` upgrade path first gives us a safe baseline from which conditional unprivileged upgrades become a small, well-isolated follow-up.

### Prerelease-only colleague channel

We considered keeping early colleagues on GitHub prereleases (`v0.1.0-beta.1`) and adding `--pre` / channel flags to `install.sh` and `selfupgrade`. Standard SemVer tags (`v0.1.0`, `v0.1.1`) for `/releases/latest` keep the colleague install and upgrade commands clean while hyphenated `-rc.N` tags already serve our internal pre-invite signed rehearsals without extra CLI surface.

## Prior art and relationship to existing RFCs

This RFC preserves and extends [RFC 0025](../stage-3/0025-single-binary.md) and [RFC 0078](../stage-3/0078-embedded-shim.md) by carrying the embedded-companion model onto signed macOS bundles. It implements the macOS half of [RFC 0039](../stage-1/0039-installation-and-updates.md) (`install.sh`, GitHub Releases, and `locald selfupgrade`) using the lifecycle ownership and fail-closed verification primitives established after [RFC 0104](../stage-1/0104-macos-platform-support.md), [RFC 0109](../stage-3/0109-locald-doctor.md), and [RFC 0134](../stage-0/0134-macos-domain-cert-requirements.md). It does not alter RFC 0039's opt-in rule for background update checks.

## Unresolved questions

Three empirical questions cannot be settled by reading code alone and must be resolved during implementation and our signed macOS rehearsal before advancing past Stage 2.

First, we must confirm TCC responsibility persistence across `locald`'s double-forked daemon launch. `locald-agent.app` starts `locald server start` via `locald_utils::daemon::launch`, which calls `setsid()` and `execve()` from a forked supervisor. We need to observe on a signed Mac that when `locald` reads a project under `~/Documents`, macOS attributes the prompt cleanly to `locald-agent.app` (`com.locald.agent`) and retains that grant across a real `locald selfupgrade` from `v0.1.0-rc.1` to `v0.1.0-rc.2`.

Second, we must check whether the `locald` Mach-O executable itself also benefits from an embedded `__TEXT,__info_plist` section. When `locald` is launched from an interactive terminal rather than by `locald-agent.app`, macOS ordinarily attributes TCC requests to the hosting terminal application, and when launched by `locald-agent.app`, attribution should resolve to the `.app` bundle. If rehearsal testing reveals any path where macOS looks directly at `locald` for bundle metadata or usage descriptions, we can embed a minimal `Info.plist` section into `locald` via linker flags without changing the distribution model.

Third, we must verify in CI that every crate required by `locald-cli`, `locald-agent`, and `locald-helper` cross-compiles cleanly to `x86_64-apple-darwin` on `macos-latest` (Apple Silicon). If a native dependency fails cross-compilation, the `x86_64` matrix entry will either fix that build dependency or temporarily target an Intel macOS runner.

### Stage advancement criteria

Advancing from Stage 0 to Stage 1 requires review and approval of the design commitments in this RFC. Advancing from Stage 1 to Stage 2 requires Stages 1–3 of the implementation plan to land on `main` with full CI passing, including bundle integrity/swap/teardown tests and fake `UpgradePlatform` tests. Advancing to Stage 3 requires a passing signed macOS rehearsal (`v0.1.0-rc.1` -> `v0.1.0-rc.2`) proving fresh `install.sh`, TCC persistence across `selfupgrade`, automatic rollback recovery, and clean `admin teardown`, followed by tagging `v0.1.0`.

## Future possibilities

Once signed releases and transactional upgrades are proven in everyday use, the stable Team ID designated requirement in `helper-authority.json` opens the door to unprivileged routine upgrades on macOS: by shifting `doctor` from exact `HELPER_BYTES` comparison to verifying a valid Developer ID signature plus matching `protocol_version`, `locald selfupgrade` could update `~/.local/bin/locald` and user-owned `~/Library/Application Support/locald/locald-agent.app` without invoking `sudo` whenever the privileged helper has not changed.

Beyond that, the same notarized release tarballs can back a Homebrew tap or formula for colleagues who prefer package-manager installs, feed opt-in update indicators in the cross-platform tray once the companion RFC lands, and rotate smoothly to an organization-owned Apple Developer Team ID if `locald` moves out of a personal repository namespace.

## Implementation plan (Stage 2)

- [x] **Stage 1 (`locald-agent.app` bundle and `macos_setup`):** Add deterministic `locald-agent.app.tar` packaging and `LOCALD_PREBUILT_AGENT_BUNDLE` / `LOCALD_PREBUILT_SIGNED_HELPER_PATH` hooks to `crates/locald-cli/build.rs` (preserving `LOCALD_PREBUILT_AGENT_PATH` / `LOCALD_PREBUILT_HELPER_PATH` and offline ad-hoc dev builds). Update `crates/locald-cli/src/macos_setup.rs` for atomic `renameatx_np` bundle swaps, legacy bare `locald-agent` cleanup, updated `LaunchAgent` plist, bundle-aware `doctor` checks, and `admin teardown`, with full unit test coverage.
- [x] **Stage 2 (Trait-based `selfupgrade`):** Refactor `crates/locald-cli/src/selfupgrade.rs` around `UpgradePlatform`, implement `LinuxUpgradePlatform` and transactional `MacosUpgradePlatform` (preflight `sudo`, quiescence, backup-retaining swap, `admin setup`, readiness polling, automatic rollback), and add deterministic unit tests using a fake `UpgradePlatform`.
- [x] **Stage 3 (`install.sh` and `release.yml`):** Add non-privileged macOS support (`shasum`/`sha256sum`, `codesign --verify`, running-daemon guard, `locald try` onboarding) to `install.sh`, and add two-pass signed/notarized `aarch64-apple-darwin` and `x86_64-apple-darwin` builds, tag-version checks, and prerelease auto-detection to `.github/workflows/release.yml`.
- [ ] **Stage 4 (Credentials and signed rehearsal):** Provision Apple Developer ID `.p12` and App Store Connect `.p8` secrets into `wycats/locald`, publish signed/notarized macOS builds, execute the signed macOS rehearsal (fresh `install.sh`, TCC persistence across `selfupgrade`, rollback, `admin teardown`), and promote the release.
  - Done: Apple Developer ID `.p12` + App Store Connect API `.p8` provisioned in `wycats/locald`; `x86_64-apple-darwin` and `aarch64-apple-darwin` cross/native builds verified and published in `v0.1.1-rc.2` and `v0.1.1`; fresh `install.sh`, `codesign --verify --deep --strict`, `xcrun stapler validate`, and `spctl --assess` (`Notarized Developer ID`) verified locally on `v0.1.1-rc.2`.
  - Remaining before Stage 3 promotion: live TCC persistence across `locald selfupgrade`, automatic rollback rehearsal, and `admin teardown` verification on a signed upgrade, plus resolving the remaining open questions above.

## Context updates (Stage 3)

- [ ] Write a macOS colleague quickstart guide covering `install.sh`, `admin setup`, `locald try`, `selfupgrade`, and `admin teardown`.
- [ ] Update `docs/manual/` installation, `selfupgrade`, and macOS architecture documentation to reflect `locald-agent.app` and signed releases.
- [ ] Update `START-HERE.md` and `docs/PROJECT.md` to record RFC 0157 progress and released macOS support.
