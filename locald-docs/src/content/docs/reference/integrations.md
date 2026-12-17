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

## Running Inside Containers (Unsupported)

`locald` is **host-first** and does not support running the daemon inside containers (`environment.container` in `locald doctor`). Running inside a container makes privilege acquisition, front-door port binding, and host trust fragile.

If you use containerized toolchains (Rust, Node, etc.), build inside the container and run `locald` on the host OS — or bind-mount/expose the host `locald` binary when you only need CLI access inside the container. For isolated microVM or OCI guest workloads, external composition with `guest-sandbox` over `locald-publisher-protocol` is the supported direction.
