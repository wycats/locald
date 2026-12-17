---
title: "Axiom 8: Secure Privilege Separation"
---


`locald` needs a small set of privileged operations (binding ports 80/443, syncing `/etc/hosts`, trusting the local Root CA), but running the daemon itself as root is an unacceptable security risk.

## Principles

1.  **Least Privilege**: The `locald` daemon always runs as the normal unprivileged user.
2.  **Narrow Platform Helper (Leaf Node Axiom)**: Privileged operations are delegated to a minimal, auditable platform helper that performs discrete operations and never spawns the main daemon:
    - **macOS**: a signed `launchd` Mach service (`com.locald.helper` / `locald-helper`) speaking `locald-helper-protocol` over XPC, authenticated by code-signing designated requirement (`helper-authority.json`) and `/dev/console` UID.
    - **Linux**: a small, setuid-root sibling binary (`locald-shim`, mode `4755`) invoked strictly as a leaf command (`bind`, `sync-hosts`, cleanup).
3.  **No Confused Deputy**: The privileged helper must **never** blindly execute arbitrary user-provided binaries or spawn `locald` itself while holding elevated privileges.
4.  **Unidirectional Control Flow**: `locald` calls the helper to acquire pre-bound listener sockets or perform atomic `/etc/hosts` updates; the helper returns descriptors or status and exits/waits. There is never a `locald-shim server start` or `setcap` on the main binary.
5.  **Fail-Closed Setup**: If `sudo locald admin setup` has not provisioned or verified the helper, `locald` fails closed with actionable remediation rather than silently degrading to unprivileged high ports. (Only explicit `--sandbox` mode bypasses privileged ports and trust.)
6.  **Strict Discovery & Integrity**: On Linux, `locald-shim` is discovered strictly next to the running `locald` executable and verified against the embedded `SHIM_BYTES`; environment overrides (`LOCALD_SHIM_PATH`) are forbidden. On macOS, `locald-helper` is verified against the embedded `HELPER_BYTES` and signed authority metadata.

