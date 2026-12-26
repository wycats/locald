# RFC Index

Generated stage-grouped listing of all RFCs and Stage 0 ideas (`cargo xtask rfcs index`). See [`README.md`](README.md) for `Current Epic`, `Next Epic`, and the architecture map.

## Stage 2: Accepted (1)

- [RFC 0158: Linux Lifecycle Parity and Minimal Stable Shim](0158-linux-lifecycle-parity-and-minimal-stable-shim.md)

## Stage 3: Available (2)

- [RFC 38: Extensibility & Plugins](0038-extensibility.md) _(amended by 0129)_
- [RFC 129: WASM Plugins as Plan Transforms](0129-wasm-plugins-as-plan-transforms.md)

## Stage 1: Proposal (0)

_None._

## Stage 0: Ideas (7)

- [Root CA X.509 Name Constraints & Custom Domain TLS Policy](ideas/ca-name-constraints.md)
- [Guest-Sandbox Composition via Publisher Protocol](ideas/guest-sandbox-composition.md)
- [Host-Level Build Commands](ideas/host-level-builds.md)
- [Nightly Release Channel & Feature Graduation](ideas/nightly-release-channel.md)
- [Remote Host/IP Domain Mapping](ideas/remote-host-ip-domain-mapping.md)
- [Repository-Declared Toolchains and Explainable Runtime Resolution](ideas/repository-declared-toolchains.md)
- [Windows & WSL2 Support](ideas/windows-and-wsl-support.md)

## Stage 4: Recommended (Frozen) (74)

- [RFC 1: Project Name: locald](0001-project-name.md)
- [RFC 2: Language: Rust](0002-language-rust.md)
- [RFC 3: Configuration: In-Repo](0003-configuration-in-repo.md) _(amended by 0026)_
- [RFC 4: Architecture: Daemon + CLI](0004-architecture-daemon-cli.md) _(amended by 0025, 0155, 0157)_
- [RFC 5: IPC: Unix Domain Sockets](0005-ipc-unix-domain-sockets.md) _(amended by 0037, 0044, 0155)_
- [RFC 6: Port Assignment: Dynamic & Env Var](0006-port-assignment.md)
- [RFC 7: Daemonization: Self-Managed](0007-daemonization.md) _(amended by 0008, 0044, 0157)_
- [RFC 8: Daemon Detachment: setsid](0008-daemon-detachment.md)
- [RFC 9: Server Idempotency: Socket Check](0009-server-idempotency.md) _(amended by 0044)_
- [RFC 10: Privileged Ports: Capabilities over Root](0010-privileged-ports.md) _(amended by 0053, 0096, 0157)_
- [RFC 11: Hosts File: Section Management](0011-hosts-file-section.md) _(amended by 0053, 0155)_
- [RFC 12: State Persistence: JSON in XDG Data Dir](0012-state-persistence.md) _(amended by 0036, 0037, 0094)_
- [RFC 13: Process Recovery: Kill & Restart](0013-process-recovery.md)
- [RFC 14: Documentation: Persona-Based Structure](0014-documentation-personas.md) _(amended by 0071)_
- [RFC 15: CLI: Interactive Init](0015-cli-interactive-init.md)
- [RFC 16: CLI: TUI Monitor](0016-cli-tui-monitor.md)
- [RFC 17: Dependency Resolution: Topological Sort](0017-dependency-resolution.md)
- [RFC 18: Documentation: Sticky Language Tabs](0018-documentation-sticky-tabs.md)
- [RFC 19: Health Checks: Zero-Config Hierarchy](0019-health-checks-hierarchy.md) _(amended by 0142, 0155)_
- [RFC 20: Notify Protocol: Unix Datagram](0020-notify-protocol.md)
- [RFC 23: SSL Strategy: Pure Rust Stack](0023-ssl-strategy.md)
- [RFC 24: Default Domain: .localhost](0024-default-domain-localhost.md)
- [RFC 25: Single Binary Distribution](0025-single-binary.md) _(amended by 0078, 0157)_
- [RFC 26: Configuration Hierarchy & Workspaces](0026-configuration-hierarchy.md) _(amended by 0036)_
- [RFC 27: Managed Postgres: postgresql_embedded](0027-managed-postgres.md)
- [RFC 28: Service Configuration: Typed Enum](0028-service-config-enum.md) _(amended by 0027, 0074, 0090, 0155)_
- [RFC 29: Service Reset: Explicit Command](0029-service-reset.md)
- [RFC 31: Dashboard Stack: Svelte 5 & xterm.js](0031-dashboard-stack.md)
- [RFC 32: Ad-Hoc Execution & History](0032-adhoc-execution.md)
- [RFC 33: Ephemeral Runtime, Persistent Context](0033-ephemeral-runtime.md)
- [RFC 34: Dashboard as Workspace](0034-dashboard-workspace.md) _(amended by 0082, 0087, 0100)_
- [RFC 36: Project Registry: Centralized Tracking](0036-project-registry.md)
- [RFC 37: Sandbox Environments: Explicit Isolation](0037-sandbox-environments.md)
- [RFC 39: Installation & Updates](0039-installation-and-updates.md) _(amended by 0157)_
- [RFC 40: Engineering Excellence](0040-engineering-excellence.md) _(amended by 0145)_
- [RFC 44: Daemon Lifecycle: PID File & Socket Safety](0044-daemon-lifecycle-safety.md)
- [RFC 45: Shim Versioning & Upgrades](0045-shim-versioning.md) _(amended by 0078, 0157)_
- [RFC 50: Hot Reloading & Service Restart](0050-hot-reloading.md)
- [RFC 53: LocalD Shim Architecture](0053-shim-architecture.md) _(amended by 0078, 0091, 0096, 0097, 0098, 0099)_
- [RFC 54: Dashboard Log Interaction & Copying](0054-dashboard-log-interaction.md)
- [RFC 58: Documentation-Driven Design (DDD) Audit](0058-documentation-driven-design-audit.md)
- [RFC 63: E2E Testing Infrastructure](0063-e2e-testing.md)
- [RFC 66: Systematic Investigation Protocol](0066-systematic-investigation-protocol.md)
- [RFC 69: Host-First Execution Strategy](0069-host-first-execution.md) _(amended by 0138, 0142)_
- [RFC 70: Cliclack UI Adoption](0070-cliclack-ui.md) _(amended by 0125)_
- [RFC 71: Documentation Restructure](0071-documentation-restructure.md)
- [RFC 73: Dashboard Self-Representation & Real-time Health](0073-dashboard-self-representation.md) _(superseded by 0100)_
- [RFC 75: Runc Container Runtime & Unified Execution](0075-runc-container-runtime.md) _(superseded by 0098)_
- [RFC 77: Runc Setuid Rootless Detection Fix](0077-runc-setuid-fix.md) _(superseded by 0098)_
- [RFC 78: Embedded Shim Distribution](0078-embedded-shim.md) _(amended by 0097, 0157)_
- [RFC 79: Unified Service Trait](0079-unified-service-trait.md) _(amended by 0142, 0155)_
- [RFC 81: Premium Dashboard Experience](0081-dashboard-refinement.md) _(superseded by 0087)_
- [RFC 82: Rationale: The Dashboard is a Living Workspace](0082-dashboard-philosophy.md) _(amended by 0087)_
- [RFC 83: Dashboard E2E Strategy](0083-dashboard-e2e.md)
- [RFC 87: The Cybernetic Workspace: Rack, Stream, Deck](0087-cybernetic-dashboard.md) _(amended by 0100)_
- [RFC 89: Embedded Static Server](0089-embedded-static-server.md)
- [RFC 90: Managed Site Service & The Locald Watcher](0090-managed-site-service.md)
- [RFC 91: Privileged Cleanup via Shim](0091-privileged-cleanup.md)
- [RFC 93: Proxy Loading State](0093-proxy-loading-state.md)
- [RFC 94: Global State Directory](0094-global-state-directory.md)
- [RFC 96: Shim Architecture: The Leaf Node Axiom](0096-shim-execution-safety.md)
- [RFC 97: Strict Shim Discovery](0097-strict-shim-discovery.md)
- [RFC 99: Structured Cgroup Hierarchy ("Tree of Life")](0099-cgroup-hierarchy.md)
- [RFC 100: System Plane and Unified Pinning](0100-system-plane-and-unified-pinning.md)
- [RFC 109: locald doctor](0109-locald-doctor.md) _(amended by 0111, 0125, 0157)_
- [RFC 110: Privileged Capability Acquisition](0110-privileged-capability-acquisition.md)
- [RFC 111: Property Tests as Invariant Specs (Doctor/Fix Consolidation)](0111-property-tests-as-invariant-specs-doctor-fix-consolidation-.md) _(amended by 0125)_
- [RFC 125: Respectful Doctor Output](0125-respectful-doctor-output.md)
- [RFC 138: Remove Container Workflow Support](0138-remove-container-workflow-support.md)
- [RFC 142: Remove DockerRuntime](0142-remove-docker-runtime.md)
- [RFC 145: Miette Error Handling for CLI](0145-miette-error-handling.md)
- [RFC 149: Shared Utility Crate](0149-shared-utility-crate.md)
- [RFC 0155: Published Services and Renewable Endpoint Leases](0155-published-services-and-renewable-endpoint-leases.md)
- [RFC 0157: macOS Distribution, Code Signing, `locald-agent.app`, and Trait-Based Self-Upgrade](0157-macos-distribution-signing-and-selfupgrade.md)

## Withdrawn (53)

- [RFC 21: Docker Health: Polling](0021-docker-health-polling.md) _(superseded by 0142)_
- [RFC 30: Gitignore: Automated Management](0030-gitignore-automation.md)
- [RFC 35: Advanced Proxying Strategy](0035-advanced-proxying.md)
- [RFC 43: Cloud Native Buildpacks (CNB) Integration](0043-cnb-integration.md) _(amended by 0068, 0069, 0098)_
- [RFC 46: The Manifesto Structure](0046-manifesto-structure.md)
- [RFC 47: Cross-Platform Container Runtime Strategy](0047-cross-platform-runtime.md)
- [RFC 48: Rust-based OCI Registry (Strawman)](0048-rust-oci-registry.md)
- [RFC 49: Composable CNB Library (locald-pack)](0049-composable-cnb-library.md)
- [RFC 52: Runc Execution Strategy](0052-runc-execution-strategy.md) _(superseded by 0098)_
- [RFC 55: CNB Integration Polish](0055-cnb-integration-polish.md)
- [RFC 56: Extract Build Environment & DevContainers](0056-extract-build-environment.md)
- [RFC 57: North Star: The Zero-Friction Development Workflow](0057-north-star-development-workflow.md)
- [RFC 59: Live Bind Mounts for Development](0059-live-bind-mounts.md)
- [RFC 60: Standard Container Environment](0060-standard-container-environment.md)
- [RFC 61: Cross-Platform Host Architecture](0061-cross-platform-host-architecture.md)
- [RFC 64: Formalizing Container Engine Responsibilities](0064-container-engine-responsibilities.md)
- [RFC 65: Strawman: Standalone OCI Fetcher Crate](0065-strawman-oci-fetcher.md) _(superseded by 0068)_
- [RFC 67: CNB Output Parsing Strategy](0067-cnb-output-parsing.md)
- [RFC 68: CNB Library Extraction & OCI Layering](0068-cnb-library.md)
- [RFC 74: Explicit Container Service Type](0074-container-service-type.md) _(amended by 0142)_
- [RFC 76: Ephemeral Containers & The "Run" Workflow](0076-ephemeral-containers.md)
- [RFC 80: Unified CI/Hook Runner (Strawman)](0080-unified-ci-hook-runner.md)
- [RFC 84: Dashboard Redesign v2: The Immersive Workspace](0084-dashboard-redesign-v2.md) _(superseded by 0087)_
- [RFC 85: Workspace Support (Multi-Project Configuration)](0085-workspace-support.md)
- [RFC 86: CLI Surface Overhaul & Dashboard Integration](0086-cli-surface-overhaul.md)
- [RFC 92: Improved Hardlink Pattern](0092-improved-hardlink-pattern.md)
- [RFC 95: The Garbage Collector Protocol](0095-garbage-collector.md)
- [RFC 98: Libcontainer Execution Strategy](0098-libcontainer-execution-strategy.md)
- [RFC 101: Arc 2 - Runtime Isolation (The Driver Pattern)](0101-arc-2-runtime-isolation.md)
- [RFC 102: VMM Maturity and Networking](0102-vmm-maturity-and-networking.md)
- [RFC 103: Docs Site: Persona Routing + Jargon Budget](0103-docs-site-language-and-persona-routing.md)
- [RFC 104: macOS Platform Support Strategy](0104-macos-platform-support.md) _(superseded by 0157)_
- [RFC 105: Cross-Surface Workflow Contracts](0105-cross-surface-workflow-contracts.md)
- [RFC 107: locald-shim CLI Hardening (clap) + Safe Mount-Loop Contract](0107-locald-shim-cli-hardening-clap--safe-mount-loop-contract.md)
- [RFC 108: Firecracker Hardened Images via locald-init (Template + Inject)](0108-firecracker-hardened-images-locald-init.md)
- [RFC 112: User Programming Model Audit and Doc Plan](0112-user-programming-model-audit-and-doc-plan.md)
- [RFC 113: Privileged Linux E2E Runner Lane](0113-privileged-linux-e2e-runner-lane.md)
- [RFC 114: Surface Contract Program (Keep UX Coherent)](0114-surface-contract-program-keep-ux-coherent-.md)
- [RFC 116: Minimum AWESOME Product (MAP): scope, quarantine, and enforcement](0116-minimum-awesome-product-map--scope-quarantine-and-enforcement.md)
- [RFC 124: Post-MAP Release Themes: Front End Apps](0124-post-map-release-themes-front-end-apps.md)
- [RFC 130: Host Shim Daemon for Container Development Environments](0130-host-shim-daemon.md) _(superseded by 0138)_
- [RFC 132: CI Acceleration: Stop-the-Line for Main](0132-ci-acceleration-stop-the-line-for-main.md)
- [RFC 134: macOS Domain and Certificate Requirements](0134-macos-domain-cert-requirements.md) _(superseded by 0157)_
- [RFC 135: Dashboard Vocabulary and User Mental Model](0135-dashboard-vocabulary.md)
- [RFC 137: Superseded by RFC 0138](0137-superseded-by-rfc-0138.md) _(superseded by 0138)_
- [RFC 146: UX Polish: User-Visible Improvements](0146-ux-polish-user-visible-improvements.md)
- [RFC 147: Attachments, Worktrees, and Editor Integration](0147-attachments-worktrees-editor-integration.md)
- [RFC 148: VirtIO MMIO Constants and Sources](0148-virtio-mmio-constants.md)
- [RFC 150: Dependency Management Policy](0150-dependency-management.md)
- [RFC 151: Rust Implementation of CNB Launcher](0151-rust-cnb-launcher.md)
- [RFC 152: Testing Philosophy: No Mocks, Just Fakes](0152-testing-philosophy.md)
- [RFC 153: Codebase Cleanup](0153-codebase-cleanup.md)
- [RFC 154: Host-Spawn Crate (Guest-to-Host Execution)](0154-host-spawn-crate-guest-to-host-execution.md) _(superseded by 0138)_
