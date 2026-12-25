---
title: "Architecture: Editor Integration & Availability"
description: "Demand-based availability, persistent Git worktree identity and domain slugs, and the locald-vscode extension protocol."
---

`locald` separates **what a checkout is** (durable identity and domain allocation), **whether it should be running** (demand-based availability, `Always On`, and `Pause`), and **how editors participate** (`locald-vscode`). Together, these three subsystems replace the earlier RFC 0147 attachment/template sketch with a restart-safe, worktree-aware lifecycle model.

## 1. Demand-Based Availability

Availability is daemon-owned desired state, keyed by stable `ProjectInstanceId` and stored atomically in `<data_dir>/instances/<project_instance_id>/availability.json` (`crates/locald-core/src/availability/`).

Each `ProjectAvailability` record tracks:

- **Monotonic `activity_generation: u64`:** Incremented by explicit semantic activity (`ensure_demand` crossing a pause or starting a fresh generation, or enabling `Always On`).
- **Renewable `DemandLease` entries (`DemandKey`):** Independent, wall-clock-bounded reasons for keeping a project running. Private editor or conversation owner strings are hashed with a domain-separated SHA-256 digest (`locald-demand-owner-v1\0`) before persisting, so status surfaces expose only privacy-safe `DemandKind` labels:

| `DemandKind` | Safe label | Owner identity | Lease TTL |
| :--- | :--- | :--- | :--- |
| `ManualCli` | `Manual CLI` | Optional (singleton for `locald up`; session-owned for `--follow`) | **4 hours** (`MANUAL_DEMAND_TTL`) |
| `VsCodeWindow` | `VS Code window` | Required (hashed VS Code `window_id`) | **2 minutes** (`VSCODE_DEMAND_TTL`, renewed every 30s) |
| `AgentConversation` | `Agent conversation` | Required (hashed conversation key) | **45 minutes** (`AGENT_DEMAND_TTL`: 15m active + 30m review grace) |
| `StoppedPageResume` | `Explicit resume` | None (singleton for dashboard / stopped-page Resume) | **4 hours** (`MANUAL_DEMAND_TTL`) |

- **`Always On` (`always_on: bool`):** Durable opt-in policy (`locald pin` / dashboard **Always On** switch) keeping a project desired-up even with zero live demands and across daemon restarts. Disabling `Always On` (`locald unpin`) arms the normal shutdown cooldown when no other live demand remains.
- **Explicit `Pause` barrier (`pause_through_generation: Option<u64>`):** `locald stop` or dashboard **Pause** records `pause_through_generation = Some(activity_generation)` and clears any pending cooldown. While `pause_through_generation >= activity_generation`, `desired_up_at()` is unconditionally `false`—even when `always_on` is true or a VS Code window is still open.
  - **Passive renewal never breaks Pause:** `renew_demand()` extends an existing lease's TTL without advancing `activity_generation`, so background heartbeats from an already-open window cannot resurrect a paused project.
  - **Explicit semantic activity crosses Pause:** `ensure_demand()` (for example `locald up`, explicit Resume, or focusing a VS Code window) and enabling `Always On` advance `activity_generation` past `pause_through_generation`, returning `EnsureDemandEffect::Resumed`.
- **Shutdown cooldown (`SHUTDOWN_COOLDOWN = 2 minutes`):** When the final effective demand expires or is released (and the project is neither `Always On` nor paused), the store arms a 2-minute deferral (`ConvergenceDecision::PreserveRuntimeUntil`). Cooldown only keeps an *already-running* instance alive briefly; it never authorizes starting or restoring a stopped instance after a daemon restart.
- **Browser traffic:** Ordinary browser requests to a project's `*.localhost` URL do **not** create or renew availability demands; the stopped-project page offers an explicit Resume action (`StoppedPageResume`) instead.

Observed runtime state combines with desired state into nine `ProjectLifecycleState` values (`verifying`, `starting`, `ready`, `degraded`, `failed`, `cooling_down`, `paused`, `stopped`, `missing`).

## 2. Git Worktree Identity & Persistent Domain Slugs

Paths, branches, and commits are mutable display metadata; durable identity lives in Git's administrative directories and `catalog.json` v6 (`crates/locald-core/src/identity.rs`, `worktree.rs`, `catalog/`):

- **Four-level identity:** For a Git checkout, `resolve_git_project_identity()` reads or creates UUID v1 marker files under `<common_git_dir>/locald/repository-id` (`RepositoryId`) and `<worktree_git_dir>/locald/worktree-id` (`WorktreeId`), then derives deterministic `ProjectId` (repository + relative project root) and `ProjectInstanceId` (worktree + project). Moving directories or switching branches preserves identity; non-Git projects receive random catalog-assigned IDs.
- **Persistent `<slug>.on.<project-domain>` allocation:** A repository's primary checkout (`common_git_dir == worktree_git_dir`) uses the project's base domain directly (`<project-domain>`). Linked Git worktrees automatically receive a persistent single-label `domain_slug` via `ProjectCatalog::ensure_worktree_domain_slug()`:
  1. Allocation tries hints in order: an optional trusted label, the final `/` segment of the current branch (`branch_last_segment()`), the worktree directory display name, and finally `wt-<8-hex-chars-of-instance-id>`. Each hint is sanitized to one lowercase DNS label (`sanitize_slug_hint()`, max 63 chars).
  2. Collisions against other instances of the same `ProjectId` are disambiguated deterministically (`allocate_unique_domain_slug()`).
  3. Once stored on `ProjectInstanceRecord.domain_slug`, the slug is **immutable** across branch renames and directory moves until the instance is explicitly forgotten.
- **Worktree DNS namespace:** `build_domain_claims()` (`crates/locald-server/src/manager/service_projection.rs`) prefixes linked worktrees with `<slug>.on.<project-domain>`—so `web` serves at `https://<slug>.on.<project-domain>` and `api` serves at `https://api.<slug>.on.<project-domain>`. The literal `.on.` separator prevents mutable service names from ever colliding with persistent worktree slugs.
- **Deprecation of `[worktrees].domain`:** `WorktreesConfig` (`locald-core/src/config/mod.rs`) remains parseable for backwards compatibility, is ignored during domain allocation, and is omitted from `locald config schema`.

## 3. `locald-vscode` Extension Architecture

`locald-vscode/` integrates VS Code windows and GitHub Copilot directly with the daemon's availability and status contracts:

- **Activation & project discovery (`project-discovery.ts`, `project-selection.ts`, `workspace-project.ts`):** Activates on `workspaceContains:locald.toml` and `onStartupFinished` (avoiding slow recursive `workspaceContains:**/` timeouts and unsolicited auto-start on bare Heroku/Foreman `Procfile`s). Discovery combines a fast upward walk from the focused file, observational `ProjectList` queries (catching registered checkouts and unsaved `locald try` drafts), and a `locald.toml`-only workspace scan excluding build/output directories (`.vercel`, `.output`, `.svelte-kit`, `.next`, `node_modules`, `target`, etc.). Workspace targeting produces a discriminated `WorkspaceTarget` (`none`, `single`, or quiet `multiple`) with sticky active-file tracking across Chat/terminal/root focus. On non-`locald` workspaces, the extension stays completely inert with zero status-bar items or timers.
- **Window lifecycle (`EditorAvailabilityController`):** Instantiated per window with `windowId: vscode.env.sessionId` and `hostPid: process.pid`.
  - Runs a serialized queue (`enqueue()`) across activation, window focus (`onDidChangeWindowState`), active editor changes, and workspace folder changes. Ambient window events send `EditorEnsureProject { respect_pause: true }`, starting stopped/cooled-down projects while preserving any explicit project `Pause` barrier until the user explicitly resumes (`locald.ensureProject`, `locald.openWebService`, or `locald_ensure`).
  - Schedules a passive heartbeat (`EditorRenewProject`) every **30 seconds** (`EDITOR_RENEWAL_INTERVAL_MS`) only while the window holds a live demand or uncertain cleanup path, keeping the 2-minute `VsCodeWindow` lease alive without blocking on redundant convergence.
  - On `StatusBar` daemon reconnect (polled every 5s only while a single project is active), `recoverAfterDaemonReconnect(paused)` preserves an explicit pause and otherwise re-syncs with `respect_pause: true`. On `deactivate()`, `releaseForShutdown()` releases tracked demands best-effort with a bounded timeout without wedging behind an in-flight ensure.
- **Direct UDS IPC with supervised bootstrap (`ipc-client.ts`, `daemon-client.ts`):** Sends all operations directly over `/tmp/locald.sock` (or `LOCALD_SOCKET`) — `EditorEnsureProject`, `EditorRenewProject`, `EditorReleaseProject`, `ProjectStatus`, `ProjectList`, `PauseProject`, `SetAlwaysOn`, `ProjectRestart`, `Restart`, and observational `Logs { mode: "Snapshot" }` — preserving `IpcError.code` and decoding `ProjectEnsureSuperseded` as a normal outcome. Passive and observational calls never start a stopped daemon; explicit lifecycle actions bootstrap a stopped daemon once via the CLI's shared supervised launcher (`locald status --all --json`) on `DaemonUnavailableError`.
- **Kernel-authenticated editor verification:** On the daemon side (`crates/locald-server/src/ipc/auth.rs`), `validate_editor_session()` verifies peer UID and inspects only the `[peer_pid, host_pid]` process pair inside `spawn_blocking` to confirm `host_pid` is a recognized VS Code / VS Code Insiders / VSCodium extension-host process before deriving `DemandKey::vs_code_window`. Generic `EnsureProject` IPC rejects caller-supplied owner keys.
- **Shared wire types (`cargo xtask wire-types`):** `crates/xtask/src/wire_types.rs` generates both `locald-dashboard/src/lib/generated/wire-types.ts` and `locald-vscode/src/generated/wire-types.ts` from `locald-core`'s `JsonSchema` definitions and checks freshness in CI (`cargo xtask wire-types --check`).
- **Truthful status bar, commands, instructions & 5 Language Model tools:** Renders `ProjectAvailabilityStatus.state` and `draft` cleanly (aligning `open_url` destination precedence and published-service labels with `locald-dashboard` and deep-linking the dashboard by canonical `project_path`), contributes commands (`locald.openDashboard`, `locald.openWebService`, `locald.ensureProject`, `locald.restartServices`, `locald.stopServices`, `locald.toggleAlwaysOn`, `locald.selectProject`), conditional `chatInstructions` (`locald-instructions.md` when `locald:projectDetected`), and five Copilot `languageModelTools` (`locald-vscode/src/tools.ts`, all accepting optional `project_path`):
  - `locald_ensure` — ensures readiness explicitly (crossing Pause) and returns ready or superseded outcome plus semantic URLs.
  - `locald_services` — observes project availability, draft state, and managed/externally published service identities passively.
  - `locald_restart` — restarts all managed services or one named service directly over UDS IPC (rejecting externally published services with owning-workflow guidance).
  - `locald_logs` — fetches a bounded snapshot of recent logs passively over UDS IPC (`Logs { mode: "Snapshot" }`, default 200 lines; rejects published services whose logs belong to their owning workflow).
  - `locald_open` — ensures readiness and opens a service's stable origin (honoring `open_url`) in VS Code's integrated browser.
