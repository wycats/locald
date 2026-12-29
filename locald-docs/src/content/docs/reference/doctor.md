---
title: Doctor & Diagnostics
description: Readiness checks, stable problem IDs, and JSON output for locald doctor.
---

`locald doctor` checks whether this machine is ready to run `locald` with trusted HTTPS and privileged ports `80`/`443`, and prints actionable remediation when anything is out of sync.

## Usage

```bash
# Human-readable readiness report
locald doctor

# Machine-readable JSON output (for scripts and CI)
locald doctor --json

# Extra diagnostic evidence
locald doctor --verbose
```

Exit code is `0` when all critical checks pass, and non-zero when any critical check fails.

## macOS Checks

On macOS (`crates/locald-cli/src/macos/report.rs`), `locald doctor` verifies the full signed companion and trust chain:

| Check ID | What It Verifies |
| --- | --- |
| `macos.console_user` | Active console-user identity for LaunchAgent ownership |
| `macos.publisher.installation` | Atomic `InstallationRecord` v1 for `locald-publisher-protocol` |
| `macos.ca.material` | Local Root CA certificate and key files exist |
| `macos.ca.permissions` | Root CA key file permissions are locked down |
| `macos.ca.trust` | Root CA is trusted in the macOS System Keychain |
| `macos.agent.binary` | Installed `locald-agent.app` matches embedded payload |
| `macos.agent.launch_agent` | LaunchAgent plist targets the installed agent bundle |
| `macos.helper.binary` | Installed `locald-helper` matches embedded `HELPER_BYTES` |
| `macos.helper.plist` | `com.locald.helper` LaunchDaemon plist is installed |
| `macos.helper.authority` | `helper-authority.json` designated requirement matches |
| `macos.helper.probe` | Live XPC ping/version handshake succeeds |

Most failures consolidate into a single remediation: `sudo locald admin setup`.

## Linux Checks

On Linux (`crates/locald-utils/src/privileged.rs`), `locald doctor` verifies the sibling `locald-shim`, Root CA presence, and (when built with `experimental-containers`) cgroup v2 readiness:

| Check ID | Severity | Meaning |
| --- | --- | --- |
| `environment.container` | Critical | Running inside a container is unsupported; run `locald` on the host OS |
| `shim.present` | Critical | Sibling `locald-shim` next to `locald` is missing |
| `shim.permissions` | Critical | `locald-shim` is not root-owned `4755` |
| `shim.integrity` | Critical | Installed `locald-shim` bytes do not match embedded `SHIM_BYTES` |
| `shim.version` | Critical | Shim version does not match `locald` |
| `shim.usability` | Critical | Shim self-check failed (often SELinux/AppArmor or `nosuid` mount) |
| `linux.ca.material` | Critical | `~/.locald/certs/rootCA.pem` and `rootCA-key.pem` missing, malformed, or mismatched |
| `linux.ca.permissions` | Critical | `~/.locald/certs` (`0700`), `rootCA-key.pem` (`0600`), or `rootCA.pem` (`0644`) ownership/permissions mismatch |
| `linux.ca.trust` | Critical | Root CA not verified in the Linux system trust store (anchor + compiled bundle, or read-only compiled bundle on declarative distros) |
| `linux.ca.nss` | Warning | Existing user browser NSS database (`cert9.db`) missing trust or `certutil` not installed |
| `cgroup.v2` | Critical (`experimental-containers` only) | Host cgroup v2 filesystem availability |
| `cgroup.root_ready` | Critical (`experimental-containers` only) | `locald.slice` (systemd) or `/sys/fs/cgroup/locald` (direct) missing |

On nightly builds compiled with `experimental-cnb`, verbose output also checks optional buildpack prerequisites.

## JSON Output

`locald doctor --json` emits structured problem entries (`id`, `severity`, `status`, `summary`, optional `details`, `evidence`, `remediation`, and consolidated `fix` keys) so scripts can gate on readiness cleanly:

```bash
locald doctor --json
```
