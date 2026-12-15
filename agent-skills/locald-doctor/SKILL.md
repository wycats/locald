---
name: locald-doctor
description: >-
  Diagnose and repair the locald installation on this machine: privileged
  helper, Root CA certificate trust, LaunchAgent/shim health, daemon identity
  mismatch, and sandbox mode.
user-invocable: true
disable-model-invocation: true
---

# Diagnosing the `locald` host installation

Use this workflow when the user explicitly asks to diagnose or repair `locald`
itself on this machine.

## Steps

1. **Collect the structured report:** Run `locald doctor --json` (add
   `--verbose` only if evidence fields are needed). Note that `locald doctor`
   exits `1` when critical failures exist while still printing valid JSON.
2. **Check binary/daemon identity if needed:** Run `locald debug identity --json`
   to confirm whether the running daemon matches the CLI executable on `PATH`.
3. **Respect the privilege boundary:** Repairs such as `sudo locald admin setup`
   (or `pkexec locald admin setup` on Linux) require administrator privileges.
   Present the exact command from `doctor`'s `fixes` list and let the user run
   or approve it — never attempt to bypass helper authorization or trust checks.
4. **Re-verify:** After the user completes the repair, re-run `locald doctor`
   and confirm `Ready (N checks passed).`
5. **Sandbox mode:** `--sandbox <name>` is only for explicit isolated testing or
   CI environments, never as an automatic fallback for normal local development.
