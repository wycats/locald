---
title: Integrations & Platform Support
description: Supported platforms, privileged boundaries, and optional capabilities.
---

This page documents what `locald` supports on each platform, what requires one-time privileged setup, and which capabilities are nightly-only.

## Platform Support

| Platform | Status | Notes |
| --- | --- | --- |
| **macOS** (`arm64`, `x86_64`) | **First-class** | Signed/notarized binaries, Mach/XPC privileged helper, menu bar `LaunchAgent`, `sudo locald admin setup` (auto-restarts running daemon), `sudo locald admin teardown`, transactional `locald selfupgrade`, and `locald doctor`. |
| **Linux** (`x86_64`, `arm64`) | **Supported (host services)** | Core daemon, HTTPS proxy, Root CA trust, cgroup v2 process supervision, `sudo locald admin setup`, and `locald doctor`. Menu bar agent, `admin teardown`, and transactional `selfupgrade` are not yet at macOS parity. |
| **Windows / WSL** | **Not yet supported** | Native Windows builds are not implemented yet. Running inside WSL2 with a WSLg browser is community/untested in CI. |

## Integration Matrix

| Integration | Stability | Used for | Remediation |
| --- | --- | --- | --- |
| Privileged helper (macOS) / shim + cgroup v2 (Linux) | Stable | Binding ports 80/443, Root CA trust, process cleanup, host safety | `sudo locald admin setup` |
| Published services (`locald-publisher-protocol`) | Stable | Routing external process/sandbox loopback ports behind `https://*.localhost` | Start via the service's owning workflow |
| Coding-agent skills & MCP (`locald ai`, `locald mcp`) | Stable | Everyday agent loop across Claude Code, Codex, Antigravity, VS Code Copilot, and Pi | `locald ai install` (add `--mcp` for sandboxed hosts) |
| CNB / Buildpacks | Experimental (nightly) | `locald build`, `[services.*.build]` (`--features experimental-cnb`) | Requires a nightly build |
| OCI container services | Experimental (nightly) | `type = "container"`, `locald container run` (`--features experimental-containers`) | Requires a nightly build |
| WASM plugins | Experimental (nightly) | `[plugins]`, `locald plugin` (`--features experimental-plugins`) | Requires a nightly build |
